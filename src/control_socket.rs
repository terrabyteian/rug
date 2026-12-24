//! The Unix socket between `rug ctl` and a running TUI: where it lives, the
//! listener in the TUI, and the client's side of finding and calling a rug.
//!
//! Every TUI listens on `/tmp/rug-<uid>/<pid>.sock`. The path is fixed rather
//! than taken from `$TMPDIR` or `$XDG_RUNTIME_DIR` because the two sides must
//! agree on it, and an agent's shell often has other values than the terminal
//! rug runs in. It also has to be short: macOS allows about 104 bytes.
//!
//! `/tmp` is shared, so both sides check that the directory really is the
//! user's own. Otherwise another user could put one there first, and either
//! read a rug's answers or pretend to be one.

use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::control::{Answer, Command, Envelope, Incoming, Refusal, Reply, PROTOCOL};

/// Longest request accepted, in bytes. Requests are ids and module names.
const MAX_REQUEST: u64 = 256 * 1024;

/// How long a client may take to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How long an exiting rug waits for answers it is still writing.
const FLUSH_GRACE: Duration = Duration::from_millis(250);

/// How long `find` waits for one rug to say who it is. The listener answers by
/// itself, so only a stopped process takes this long.
const HELLO_TIMEOUT: Duration = Duration::from_secs(2);

fn current_uid() -> u32 {
    // SAFETY: geteuid is a plain syscall that cannot fail.
    unsafe { libc::geteuid() }
}

pub fn socket_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/rug-{}", current_uid()))
}

/// Fail unless `dir` is a real directory that only `uid` can get into.
fn check_dir(dir: &Path, uid: u32) -> Result<()> {
    // Not `metadata`: a symlink could be pointed elsewhere after the check.
    let meta = std::fs::symlink_metadata(dir).with_context(|| dir.display().to_string())?;
    if !meta.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    if meta.uid() != uid {
        bail!("{} belongs to another user", dir.display());
    }
    if meta.permissions().mode() & 0o077 != 0 {
        bail!("{} is open to other users", dir.display());
    }
    Ok(())
}

// ── Listener ─────────────────────────────────────────────────────────────────

/// The listening side, alive for as long as the TUI is. Dropping it removes
/// the socket file, which covers an error or a panic on the way out.
pub struct Server {
    path: PathBuf,
    accept: JoinHandle<()>,
    /// Requests received and not yet answered in full.
    in_flight: Arc<AtomicUsize>,
}

/// Holds one count in `Server::in_flight`.
struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count.clone())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Server {
    /// Listen for `rug ctl` on behalf of the TUI running in `root`. Requests
    /// come out of the returned channel.
    pub fn start(root: &Path) -> Result<(Self, mpsc::UnboundedReceiver<Incoming>)> {
        Self::start_in(&socket_dir(), root)
    }

    /// Testable core of `start`: takes the socket directory as a parameter.
    fn start_in(dir: &Path, root: &Path) -> Result<(Self, mpsc::UnboundedReceiver<Incoming>)> {
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
                return Err(e).with_context(|| dir.display().to_string());
            }
            _ => {}
        }
        check_dir(dir, current_uid())?;

        let path = dir.join(format!("{}.sock", std::process::id()));
        // Left by a killed rug that had this pid before us.
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).with_context(|| path.display().to_string())?;

        let (tx, rx) = mpsc::unbounded_channel();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let root = root.to_string_lossy().into_owned();
        let accept = tokio::spawn(accept_loop(listener, root, tx, in_flight.clone()));
        let server = Self {
            path,
            accept,
            in_flight,
        };
        Ok((server, rx))
    }

    /// Stop listening and give answers being written a moment to get out.
    /// Blocks: the event loop is over and the runtime is about to go.
    pub fn close(self) {
        self.accept.abort();
        let _ = std::fs::remove_file(&self.path);
        let give_up = Instant::now() + FLUSH_GRACE;
        while self.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < give_up {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.accept.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn accept_loop(
    listener: UnixListener,
    root: String,
    tx: mpsc::UnboundedSender<Incoming>,
    in_flight: Arc<AtomicUsize>,
) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(serve(stream, root.clone(), tx.clone(), in_flight.clone()));
            }
            // Out of fds, most likely. It passes; spinning on it would not
            // help it to.
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// One connection: one request, one answer.
async fn serve(
    stream: UnixStream,
    root: String,
    tx: mpsc::UnboundedSender<Incoming>,
    in_flight: Arc<AtomicUsize>,
) {
    if !stream.peer_cred().is_ok_and(|c| c.uid() == current_uid()) {
        return;
    }
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);

    let mut line = Vec::new();
    let mut limited = (&mut read).take(MAX_REQUEST);
    let received = tokio::time::timeout(REQUEST_TIMEOUT, limited.read_until(b'\n', &mut line));
    if !matches!(received.await, Ok(Ok(n)) if n > 0) {
        return;
    }

    let _counted = InFlight::new(&in_flight);
    let answer = match parse_request(&line) {
        Ok(Command::Hello) => Ok(Value::Null),
        Ok(command) => {
            let (answer, mut answered) = oneshot::channel();
            let _ = tx.send(Incoming { command, answer });
            let mut rest = [0u8; 1];
            tokio::select! {
                answer = &mut answered => answer.unwrap_or_else(|_| Err(rug_exited())),
                // The client sends nothing more, so this is it hanging up.
                // Dropping `answered` tells the event loop.
                _ = read.read(&mut rest) => return,
            }
        }
        Err(refusal) => Err(refusal),
    };

    let (ok, error) = match answer {
        Ok(value) => (Some(value), None),
        Err(refusal) => (None, Some(refusal)),
    };
    let reply = Reply {
        protocol: PROTOCOL,
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        root,
        ok,
        error,
    };
    if let Ok(mut bytes) = serde_json::to_vec(&reply) {
        bytes.push(b'\n');
        let _ = write.write_all(&bytes).await;
    }
}

pub fn rug_exited() -> Refusal {
    Refusal::new("rug_exited", "rug exited before it could answer")
}

fn parse_request(line: &[u8]) -> Result<Command, Refusal> {
    let bad = |e: serde_json::Error| Refusal::new("bad_request", e.to_string());
    let value: Value = serde_json::from_slice(line).map_err(bad)?;
    // Looked at before the rest: another version's commands need not parse.
    if value["protocol"] != PROTOCOL {
        return Err(Refusal::new(
            "version_mismatch",
            format!(
                "the open rug ({}) and this `rug ctl` are different versions; \
                 restart rug to use the one installed now",
                env!("CARGO_PKG_VERSION")
            ),
        ));
    }
    serde_json::from_value::<Envelope>(value)
        .map(|envelope| envelope.command)
        .map_err(bad)
}

// ── Client ───────────────────────────────────────────────────────────────────

/// A running TUI, as it introduced itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    pub pid: u32,
    pub root: String,
    pub version: String,
    pub socket: PathBuf,
}

/// Every rug of this user that answers.
pub fn find() -> Result<Vec<Instance>> {
    find_in(&socket_dir())
}

/// Testable core of `find`.
fn find_in(dir: &Path) -> Result<Vec<Instance>> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries.with_context(|| dir.display().to_string())?,
    };
    check_dir(dir, current_uid())?;

    let mut found = Vec::new();
    for entry in entries.flatten() {
        let socket = entry.path();
        let Some(pid) = socket_pid(&socket) else {
            continue;
        };
        match request(&socket, Command::Hello, Some(HELLO_TIMEOUT)) {
            Ok(reply) => found.push(Instance {
                pid: reply.pid,
                root: reply.root,
                version: reply.version,
                socket,
            }),
            // Nobody listens: a rug that was killed. One that is only just
            // starting can refuse too, but its process is there.
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                if !process_exists(pid) {
                    let _ = std::fs::remove_file(&socket);
                }
            }
            // Not "no rug is open": one is, and this process may not talk to
            // it, which is what a sandboxed shell looks like.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                return Err(e).with_context(|| {
                    format!(
                        "not allowed to connect to {} (is this shell sandboxed?)",
                        socket.display()
                    )
                });
            }
            // Gone since the listing, or not answering.
            Err(_) => {}
        }
    }
    found.sort_by_key(|i| i.pid);
    Ok(found)
}

/// The pid in `<pid>.sock`; `None` for any other file.
fn socket_pid(path: &Path) -> Option<u32> {
    path.file_name()?
        .to_str()?
        .strip_suffix(".sock")?
        .parse()
        .ok()
}

fn process_exists(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process is there.
    let sent = unsafe { libc::kill(pid, 0) } == 0;
    sent || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Ask `instance` to do something and wait for the answer, for ever if
/// `timeout` is `None`.
pub fn call(instance: &Instance, command: Command, timeout: Option<Duration>) -> Answer {
    let reply = request(&instance.socket, command, timeout).map_err(|e| match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            Refusal::new("no_answer", "rug is open but not answering")
        }
        _ => rug_exited(),
    })?;
    match reply.error {
        Some(refusal) => Err(refusal),
        None => Ok(reply.ok.unwrap_or(Value::Null)),
    }
}

fn request(socket: &Path, command: Command, timeout: Option<Duration>) -> io::Result<Reply> {
    let mut stream = std::os::unix::net::UnixStream::connect(socket)?;
    stream.set_read_timeout(timeout)?;
    let mut line = serde_json::to_vec(&Envelope {
        protocol: PROTOCOL,
        command,
    })?;
    line.push(b'\n');
    stream.write_all(&line)?;

    let mut answer = Vec::new();
    io::BufReader::new(&stream).read_until(b'\n', &mut answer)?;
    if answer.is_empty() {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(serde_json::from_slice(&answer)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tempdirs under macOS's `$TMPDIR` are long; the limit is 104 bytes.
    fn dir() -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .prefix("rug-test-")
            .tempdir_in("/tmp")
            .unwrap();
        let private = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(dir.path(), private).unwrap();
        dir
    }

    /// Run blocking client code off the runtime's threads, under a timeout.
    async fn client<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        tokio::time::timeout(Duration::from_secs(10), tokio::task::spawn_blocking(f))
            .await
            .expect("client hung")
            .unwrap()
    }

    #[tokio::test]
    async fn a_listening_rug_is_found_and_answers() {
        let tmp = dir();
        let sock_dir = tmp.path().join("s");
        let (server, mut rx) = Server::start_in(&sock_dir, Path::new("/repo")).unwrap();

        let d = sock_dir.clone();
        let found = client(move || find_in(&d).unwrap()).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].pid, std::process::id());
        assert_eq!(found[0].root, "/repo");

        let instance = found[0].clone();
        let asked = tokio::spawn(client(move || {
            call(&instance, Command::Status, Some(Duration::from_secs(5)))
        }));
        let incoming = rx.recv().await.unwrap();
        assert!(matches!(incoming.command, Command::Status));
        incoming.answer.send(Ok(Value::from("hi"))).unwrap();
        assert_eq!(asked.await.unwrap(), Ok(Value::from("hi")));

        // Closing takes the socket away, so nobody finds this rug again.
        server.close();
        assert!(client(move || find_in(&sock_dir).unwrap()).await.is_empty());
    }

    /// A rug that leaves with a question open says so.
    #[tokio::test]
    async fn an_unanswered_request_ends_with_rug() {
        let tmp = dir();
        let (_server, mut rx) = Server::start_in(tmp.path(), Path::new("/repo")).unwrap();
        let d = tmp.path().to_path_buf();
        let asked = tokio::spawn(client(move || {
            let instance = find_in(&d).unwrap().remove(0);
            call(&instance, Command::Status, None)
        }));
        drop(rx.recv().await.unwrap());
        assert_eq!(asked.await.unwrap(), Err(rug_exited()));
    }

    /// A client that hangs up frees its request at once, rather than leaving a
    /// wait behind for as long as rug runs.
    #[tokio::test]
    async fn hanging_up_abandons_the_request() {
        let tmp = dir();
        let (server, mut rx) = Server::start_in(tmp.path(), Path::new("/repo")).unwrap();
        let mut stream = UnixStream::connect(&server.path).await.unwrap();
        let line = format!("{{\"protocol\":{PROTOCOL},\"command\":{{\"type\":\"status\"}}}}\n");
        stream.write_all(line.as_bytes()).await.unwrap();
        let mut incoming = rx.recv().await.unwrap();
        drop(stream);
        tokio::time::timeout(Duration::from_secs(10), incoming.answer.closed())
            .await
            .expect("request was not abandoned");
    }

    #[test]
    fn requests_are_checked_for_version_before_shape() {
        let code = |s: &str| parse_request(s.as_bytes()).unwrap_err().code;
        assert_eq!(code("nonsense"), "bad_request");
        assert_eq!(
            code(r#"{"protocol":999,"command":{"type":"new_thing"}}"#),
            "version_mismatch"
        );
        assert_eq!(
            code(&format!(
                r#"{{"protocol":{PROTOCOL},"command":{{"type":"new_thing"}}}}"#
            )),
            "bad_request"
        );
    }

    /// The socket of a rug that was killed is cleaned up; a live process's is
    /// not, even if it refuses.
    #[test]
    fn only_a_dead_rugs_socket_is_removed() {
        let tmp = dir();
        // The file stays behind, like after a SIGKILL. It never listened: a
        // child that another test forks at this moment can inherit the socket,
        // and a listening one would go on accepting there.
        let abandon = |pid: u32| {
            let path = tmp.path().join(format!("{pid}.sock"));
            let socket = tokio::net::UnixSocket::new_stream().unwrap();
            socket.bind(&path).unwrap();
            path
        };
        // Far above the highest pid a system hands out.
        let dead = abandon(i32::MAX as u32);
        let live = abandon(std::process::id());

        assert!(find_in(tmp.path()).unwrap().is_empty());
        assert!(!dead.exists());
        assert!(live.exists());
    }

    #[test]
    fn no_directory_means_no_rug() {
        assert!(find_in(Path::new("/tmp/rug-test-none")).unwrap().is_empty());
    }

    #[test]
    fn a_directory_others_could_control_is_refused() {
        let tmp = dir();
        let uid = current_uid();
        assert!(check_dir(tmp.path(), uid).is_ok());
        assert!(check_dir(tmp.path(), uid + 1).is_err());

        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(tmp.path(), &link).unwrap();
        assert!(check_dir(&link, uid).is_err());

        let open = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(tmp.path(), open).unwrap();
        assert!(check_dir(tmp.path(), uid).is_err());
        assert!(find_in(tmp.path()).is_err());
    }
}
