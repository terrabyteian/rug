use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use crate::plan_cache::PlanHandle;
use crate::plan_inputs::PlanInputs;
use crate::task::{CancelHandle, TaskEvent, TaskEventSender};

/// How long a force-killed task keeps waiting for its output pipes to close.
/// SIGKILL takes the whole process group, so they normally close at once; a
/// descendant that left the group (a daemon it started) can hold them open
/// indefinitely, and a kill must still end the task.
const KILL_DRAIN: Duration = Duration::from_secs(2);

/// The environment override that tells the binary not to prompt, or `None`
/// when the user already set `TF_INPUT` themselves (their value wins).
///
/// A flag would be the obvious tool, but `-input=false` is only accepted by
/// some subcommands and `rug exec` runs arbitrary ones; `TF_INPUT` is read by
/// all of them. Takes the current value as a parameter so tests need not
/// touch the process environment.
pub fn no_prompt_env(user_tf_input: Option<&OsStr>) -> Option<(&'static str, &'static str)> {
    match user_tf_input {
        Some(_) => None,
        None => Some(("TF_INPUT", "0")),
    }
}

/// The argument that turns off a `-detailed-exitcode` from the environment, or
/// `None` if there is none to turn off. With it a plan that worked and has
/// changes exits 2, and every status but 0 is a failed task. Reading a 2 as
/// success instead would need to be sure that the flag was in force.
///
/// terraform puts the arguments from these variables before those on its command
/// line, where the last one wins. `env` looks up a variable, so that tests need
/// not set any.
fn plain_exitcode_arg(
    command: &str,
    env: impl Fn(&str) -> Option<OsString>,
) -> Option<&'static str> {
    let has_it = |name: &&str| {
        env(name).is_some_and(|args| args.to_string_lossy().contains("-detailed-exitcode"))
    };
    let mut names = ["TF_CLI_ARGS", "TF_CLI_ARGS_plan"].iter();
    (command == "plan" && names.any(has_it)).then_some("-detailed-exitcode=false")
}

/// Send `sig` to the child's whole process group (the child leads it — see
/// the `setsid` in `spawn_task`), reaching the providers and provisioner
/// scripts under terraform exactly as a terminal Ctrl-C would.
///
/// Only call this while the child is unreaped: until then its pid, and so the
/// group id, cannot have been reused by an unrelated process.
#[cfg(unix)]
fn signal_group(pid: Option<u32>, sig: libc::c_int) {
    let Some(pid) = pid else { return };
    // SAFETY: killpg is a plain syscall; a group that is already gone just
    // yields ESRCH, which there is nothing to do about.
    unsafe {
        libc::killpg(pid as libc::pid_t, sig);
    }
}

// NOTE: no non-unix cancel path; SIGINT escalation is unix-only by design.
#[cfg(not(unix))]
fn signal_group(_pid: Option<u32>, _sig: i32) {}

#[cfg(unix)]
const SIGINT: libc::c_int = libc::SIGINT;
#[cfg(unix)]
const SIGKILL: libc::c_int = libc::SIGKILL;
#[cfg(not(unix))]
const SIGINT: i32 = 2;
#[cfg(not(unix))]
const SIGKILL: i32 = 9;

/// Run `spawn`, which starts a child process, while no other child is started.
///
/// macOS can't create a pipe that is close-on-exec from the start. A child
/// forked between the two steps, for another task, keeps the write end of this
/// one's pipes, and this task would seem to run until that child has exited.
/// So every child is started through here.
pub fn spawn_alone<T>(spawn: impl FnOnce() -> T) -> T {
    static SPAWNING: Mutex<()> = Mutex::new(());
    let _guard = SPAWNING.lock().unwrap_or_else(PoisonError::into_inner);
    spawn()
}

/// Spawn a task in a background tokio task, emitting events to `tx`.
///
/// The child never sees rug's terminal: stdin is `/dev/null`, `TF_INPUT=0`
/// tells terraform not to prompt, and it runs in a session of its own, so the
/// only signals it gets are the ones sent here.
///
/// Returns a `CancelHandle` with two escalation levels:
/// 1. `cancel()` → sends one SIGINT to the child's process group (what a
///    Ctrl+C in a terminal does); waits indefinitely for the process to exit
///    gracefully so tofu can release locks and print its interrupt message.
/// 2. `force_kill()` → sends SIGKILL to the group immediately if the process
///    is still running after a graceful-cancel request.
#[allow(clippy::too_many_arguments)] // subprocess spawn params; a struct would just move the noise
pub fn spawn_task(
    task_id: usize,
    module_path: std::path::PathBuf,
    binary: String,
    command: String,
    args: Vec<String>,
    plan_fd: Option<PlanHandle>,
    tx: TaskEventSender,
    semaphore: Arc<Semaphore>,
) -> CancelHandle {
    let (sigint_tx, mut sigint_rx) = tokio::sync::oneshot::channel::<()>();
    let (sigkill_tx, mut sigkill_rx) = tokio::sync::oneshot::channel::<()>();

    tokio::spawn(async move {
        let ready = async {
            let permit = semaphore.acquire_owned().await;
            // After the wait for a slot and before the child starts: an edit
            // while the plan runs may have missed it, so it has to count.
            if let (Some(plan), "plan") = (&plan_fd, command.as_str()) {
                let dir = module_path.clone();
                let read = tokio::task::spawn_blocking(move || PlanInputs::read(&dir));
                if let Ok(inputs) = read.await {
                    plan.set_inputs(inputs);
                }
            }
            permit
        };
        // Acquire semaphore slot; allow both cancel signals to abort the wait.
        let _permit = tokio::select! {
            result = ready => match result {
                Ok(p) => p,
                Err(_) => return,
            },
            _ = &mut sigint_rx  => {
                let _ = tx.send(TaskEvent::Finished { task_id, success: false, at: Instant::now() });
                return;
            },
            _ = &mut sigkill_rx => {
                let _ = tx.send(TaskEvent::Finished { task_id, success: false, at: Instant::now() });
                return;
            },
        };

        let mut cmd = Command::new(&binary);
        cmd.arg(&command)
            .args(plain_exitcode_arg(&command, |name| std::env::var_os(name)))
            .args(&args)
            .current_dir(&module_path)
            // Never rug's stdin: a terraform prompt would block forever on
            // input nobody knows it wants (the prompt has no trailing
            // newline, so `forward_lines` never shows it), and in the TUI the
            // child would be reading the same tty as the key handler.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some((key, value)) = no_prompt_env(std::env::var_os("TF_INPUT").as_deref()) {
            cmd.env(key, value);
        }

        // The plan fd, if any: `args` already reference it as /dev/fd/N (same
        // number in the child — fds are inherited across fork, and holding
        // `plan_fd` here pins the number until the child has exited). The fd
        // stays CLOEXEC in the parent so other children never see it; only
        // this child clears the flag, post-fork.
        #[cfg(unix)]
        {
            let plan_raw = plan_fd.as_ref().map(|handle| {
                // Start at offset 0: macOS /dev/fd/N opens share this fd's offset.
                handle.rewind();
                handle.raw_fd()
            });
            // SAFETY: the closure runs in the forked child before exec and
            // only calls setsid, signal and fcntl, which are async-signal-safe.
            unsafe {
                cmd.pre_exec(move || {
                    // A session of its own, for two reasons.
                    //
                    // Signals: a terminal sends Ctrl-C (and SIGHUP on hangup)
                    // to the whole foreground process group. Were the child in
                    // rug's group it would get that SIGINT directly *and* the
                    // one rug forwards as a cancel — and terraform treats a
                    // second interrupt as "stop now, skip the cleanup". Out of
                    // the group, rug is the only sender and sends exactly one.
                    // It also makes the child a group leader, so that one
                    // signal can be addressed to terraform's whole process
                    // tree (`signal_group`).
                    //
                    // The terminal: with no controlling tty, nothing under the
                    // child can prompt on /dev/tty either (ssh asking for a
                    // passphrase during `init`, say). That fails fast instead
                    // of hanging — a mere background process group would be
                    // stopped by SIGTTIN the moment it tried to read.
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    // A shell starts a background job (`rug … &` in a script)
                    // with SIGINT ignored, and children inherit that. A
                    // cancel is a SIGINT, so it has to reach this one.
                    if libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR {
                        return Err(std::io::Error::last_os_error());
                    }
                    if let Some(raw) = plan_raw {
                        if libc::fcntl(raw, libc::F_SETFD, 0) == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
        }

        let _ = tx.send(TaskEvent::Started {
            task_id,
            at: Instant::now(),
        });

        let mut child = match spawn_alone(|| cmd.spawn()) {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(TaskEvent::Line {
                    task_id,
                    line: spawn_error(&binary, &module_path, &e),
                });
                let _ = tx.send(TaskEvent::Finished {
                    task_id,
                    success: false,
                    at: Instant::now(),
                });
                return;
            }
        };

        let pid = child.id();

        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        let tx_out = tx.clone();
        let tx_err = tx.clone();

        let mut out_task = tokio::spawn(forward_lines(stdout, task_id, tx_out));
        let mut err_task = tokio::spawn(forward_lines(stderr, task_id, tx_err));

        let success = tokio::select! {
            // Natural completion.
            status = child.wait() => {
                // Its output normally ends with it, but a background process
                // it left behind can hold the pipes open. Either cancel level
                // stops the wait; like below, neither sends anything.
                tokio::select! {
                    _ = async {
                        (&mut out_task).await.ok();
                        (&mut err_task).await.ok();
                    } => {},
                    _ = &mut sigint_rx => {},
                    _ = &mut sigkill_rx => {},
                }
                status.map(|s| s.success()).unwrap_or(false)
            },

            // Graceful cancel: send SIGINT then wait indefinitely.
            // A second escalation (force_kill) can arrive via sigkill_rx.
            _ = &mut sigint_rx => {
                signal_group(pid, SIGINT);
                // Wait for graceful exit OR an explicit force-kill.
                tokio::select! {
                    status = child.wait() => {
                        // Exited by itself; its output normally ends with it.
                        // A descendant that ignored the interrupt can still
                        // hold the pipes, so a force-kill stops the wait. It
                        // sends nothing: the child is reaped, so its group id
                        // is no longer ours to signal.
                        tokio::select! {
                            _ = async {
                                (&mut out_task).await.ok();
                                (&mut err_task).await.ok();
                            } => {},
                            _ = &mut sigkill_rx => {},
                        }
                        // It can have done its work all the same.
                        status.map(|s| s.success()).unwrap_or(false)
                    },
                    _ = &mut sigkill_rx => {
                        kill_group(&mut child, pid, out_task, err_task).await;
                        false
                    },
                }
            },

            // Direct force-kill (e.g. second cancel before first completes,
            // or sigkill sent without a prior sigint).
            _ = &mut sigkill_rx => {
                kill_group(&mut child, pid, out_task, err_task).await;
                false
            },
        };

        let _ = tx.send(TaskEvent::Finished {
            task_id,
            success,
            at: Instant::now(),
        });
    });

    CancelHandle::new(sigint_tx, sigkill_tx)
}

/// Why a child did not start. A missing directory and a missing binary give the
/// same error, so look which one it is.
fn spawn_error(binary: &str, dir: &Path, e: &std::io::Error) -> String {
    match std::fs::metadata(dir) {
        Err(why) => format!("error: module directory {}: {why}", dir.display()),
        Ok(_) if e.kind() == std::io::ErrorKind::NotFound => {
            format!("error: failed to run {binary}: {e}")
        }
        // Not obvious which one it is about, so name both.
        Ok(_) => format!("error: failed to run {binary} in {}: {e}", dir.display()),
    }
}

/// SIGKILL the child and everything in its process group, reap it, and give
/// the output pipes `KILL_DRAIN` to close.
async fn kill_group(
    child: &mut tokio::process::Child,
    pid: Option<u32>,
    out_task: JoinHandle<()>,
    err_task: JoinHandle<()>,
) {
    // The group first, while the unreaped child still pins its id: killing
    // only terraform would orphan its providers and provisioner scripts.
    signal_group(pid, SIGKILL);
    child.kill().await.ok();
    child.wait().await.ok();
    let _ = tokio::time::timeout(KILL_DRAIN, async {
        out_task.await.ok();
        err_task.await.ok();
    })
    .await;
}

/// Stream `pipe` to `tx` one line at a time until EOF.
///
/// Lines are decoded lossily rather than with `AsyncBufReadExt::lines`: that
/// errors on the first invalid UTF-8 byte, which would end the loop and drop
/// the pipe's read end — and a child (a provider, a `local-exec` script)
/// that keeps writing to a closed pipe gets SIGPIPE mid-apply.
async fn forward_lines(pipe: impl AsyncRead + Unpin, task_id: usize, tx: TaskEventSender) {
    let mut reader = BufReader::new(pipe);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if buf.last() == Some(&b'\n') {
            buf.pop();
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
        }
        let line = String::from_utf8_lossy(&buf).into_owned();
        let _ = tx.send(TaskEvent::Line { task_id, line });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Invalid UTF-8 is replaced, not fatal: the lines after it still arrive.
    #[tokio::test]
    async fn forward_lines_survives_invalid_utf8() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        forward_lines(&b"ok\xff\r\nafter\nno newline"[..], 7, tx).await;

        let mut lines = Vec::new();
        while let Some(TaskEvent::Line { task_id, line }) = rx.recv().await {
            assert_eq!(task_id, 7);
            lines.push(line);
        }
        assert_eq!(lines, vec!["ok\u{fffd}", "after", "no newline"]);
    }

    /// rug only supplies `TF_INPUT` when the user has not: their value wins.
    #[test]
    fn no_prompt_env_defers_to_the_users_value() {
        assert_eq!(no_prompt_env(None), Some(("TF_INPUT", "0")));
        assert_eq!(no_prompt_env(Some(OsStr::new("1"))), None);
        assert_eq!(no_prompt_env(Some(OsStr::new(""))), None);
    }

    /// Only a plan gets the argument, as no other command knows the flag, and
    /// only when there is something to turn off.
    #[test]
    fn a_detailed_exitcode_from_the_environment_is_turned_off() {
        let arg = |command: &str, name: &str, value: &str| {
            plain_exitcode_arg(command, |n| (n == name).then(|| value.into()))
        };
        let off = Some("-detailed-exitcode=false");
        assert_eq!(arg("plan", "TF_CLI_ARGS_plan", "-detailed-exitcode"), off);
        let among_others = "-lock=false --detailed-exitcode=true -no-color";
        assert_eq!(arg("plan", "TF_CLI_ARGS", among_others), off);
        assert_eq!(arg("plan", "TF_CLI_ARGS_plan", "-lock=false"), None);
        assert_eq!(arg("plan", "OTHER", "-detailed-exitcode"), None);
        assert_eq!(arg("apply", "TF_CLI_ARGS", "-detailed-exitcode"), None);
    }

    /// Run `sh -c <script>` through `spawn_task`.
    #[cfg(unix)]
    fn spawn_sh(script: &str) -> (CancelHandle, crate::task::TaskEventReceiver) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = spawn_task(
            0,
            std::env::temp_dir(),
            "sh".to_string(),
            "-c".to_string(),
            vec![script.to_string()],
            None,
            tx,
            Arc::new(Semaphore::new(1)),
        );
        (handle, rx)
    }

    /// The next output line, or `None` once the task has finished.
    #[cfg(unix)]
    async fn next_line(rx: &mut crate::task::TaskEventReceiver) -> Option<String> {
        let next = async {
            loop {
                match rx.recv().await {
                    Some(TaskEvent::Line { line, .. }) => return Some(line),
                    Some(TaskEvent::Finished { .. }) | None => return None,
                    Some(TaskEvent::Started { .. }) => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), next)
            .await
            .expect("no task event within 10s")
    }

    /// A deleted module directory and a missing binary fail alike underneath;
    /// the message names the one that is gone.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_start_names_what_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        for (path, binary, missing) in [
            (gone.clone(), "sh", gone.to_str().unwrap()),
            (dir.path().to_path_buf(), "no-such-tofu", "no-such-tofu"),
        ] {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let slots = Arc::new(Semaphore::new(1));
            let binary = binary.to_string();
            let _handle = spawn_task(0, path, binary, "plan".into(), vec![], None, tx, slots);
            let line = next_line(&mut rx).await.expect("an error line");
            assert!(
                line.starts_with("error: ") && line.contains(missing),
                "{line}"
            );
        }
    }

    /// A child that reads stdin gets EOF at once instead of blocking on
    /// whatever rug's own stdin happens to be (a terminal, when a developer
    /// runs the tests): `cat` returns immediately and the script carries on.
    #[cfg(unix)]
    #[tokio::test]
    async fn child_stdin_is_null() {
        let (_handle, mut rx) = spawn_sh("cat; echo eof");
        assert_eq!(next_line(&mut rx).await.as_deref(), Some("eof"));
        assert_eq!(next_line(&mut rx).await, None);
    }

    /// The child leads a session of its own — its session and process-group
    /// ids are its own pid, not the test process's — which is what keeps a
    /// terminal's Ctrl-C and hangup away from it.
    #[cfg(unix)]
    #[tokio::test]
    async fn child_runs_in_its_own_session() {
        // `exec`, so the pid printed is the process the cancel below ends.
        let (mut handle, mut rx) = spawn_sh("echo $$; exec sleep 30");
        let pid: libc::pid_t = next_line(&mut rx)
            .await
            .expect("no pid line")
            .parse()
            .unwrap();

        // SAFETY: plain libc queries on a live child.
        let (pgid, sid, ours) = unsafe { (libc::getpgid(pid), libc::getsid(pid), libc::getsid(0)) };
        assert_eq!(pgid, pid, "child does not lead its process group");
        assert_eq!(sid, pid, "child does not lead its session");
        assert_ne!(sid, ours);

        handle.cancel();
        assert_eq!(next_line(&mut rx).await, None);
    }

    /// A cancel reaches the child even if SIGINT was ignored when rug started,
    /// as it is for a background job of a script.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancel_works_when_sigint_was_ignored() {
        // SAFETY: plain libc calls; no test sends this process a SIGINT.
        let before = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
        let (mut handle, mut rx) = spawn_sh("echo ready; exec sleep 30");
        let ready = next_line(&mut rx).await;
        unsafe { libc::signal(libc::SIGINT, before) };
        assert_eq!(ready.as_deref(), Some("ready"));

        handle.cancel();
        assert_eq!(next_line(&mut rx).await, None);
    }

    /// A force-kill takes the child's whole process group, not just the
    /// binary: a background grandchild (terraform's providers and
    /// provisioner scripts, in real life) is gone afterwards too.
    #[cfg(unix)]
    #[tokio::test]
    async fn force_kill_takes_the_whole_process_group() {
        // The shell ignores the interrupt, so it is still alive — and still
        // the group leader — when the kill arrives.
        let (mut handle, mut rx) = spawn_sh("trap '' INT; sleep 30 & echo $!; wait");
        let grandchild: libc::pid_t = next_line(&mut rx)
            .await
            .expect("no grandchild pid")
            .parse()
            .unwrap();

        handle.cancel();
        handle.force_kill();
        assert_eq!(next_line(&mut rx).await, None);

        // Killed with the group; poll until init has reaped it.
        let gone = async {
            // SAFETY: signal 0 only checks that the process exists.
            while unsafe { libc::kill(grandchild, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), gone)
            .await
            .expect("grandchild survived the force-kill");
    }
}
