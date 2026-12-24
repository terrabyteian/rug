//! Terminal input, read on a thread of its own.
//!
//! The event loop must stay in control when the terminal goes away, because
//! that is exactly when it has work to do: interrupt the running tasks, wait
//! for them, restore what can be restored. crossterm cannot be trusted with
//! that. Its reader loops on the tty until `read` would block, and on a
//! hung-up tty `read` returns end-of-file forever, so `event::poll` never
//! comes back and spins a core while it is at it. Called from the event loop,
//! that one call would swallow the SIGHUP handling along with everything
//! else.
//!
//! So the blocking read lives here, the event loop only ever waits on a
//! channel, and this thread looks at the tty itself first (`wait_readable`)
//! so that a closed terminal is normally reported as `Input::Closed` without
//! crossterm being asked at all.

use crossterm::event::{self, Event};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Duration;

/// What the input thread reports to the event loop.
pub enum Input {
    /// A key, mouse or resize event.
    Event(Event),
    /// The terminal is gone (end-of-file or an error on it). Nothing follows.
    Closed,
}

/// The receiving side of the input thread. Dropping it stops the thread.
pub struct InputReader {
    pub events: Receiver<Input>,
    stop: Arc<AtomicBool>,
}

#[cfg(test)]
impl InputReader {
    /// A reader with no thread behind it, for driving the event loop's side.
    pub fn from_events(events: Receiver<Input>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        Self { events, stop }
    }
}

impl Drop for InputReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Start reading terminal input. Call only once raw mode is on and anything
/// else that talks to the terminal through crossterm's reader (the keyboard
/// enhancement probe) is done: the two would steal each other's bytes.
pub fn spawn(tick: Duration) -> InputReader {
    let (tx, events) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();

    std::thread::spawn(move || {
        let tty = tty::Input::open();
        while !thread_stop.load(Ordering::Relaxed) {
            let wait = match tty.wait_readable(tick) {
                // Collect a resize now. crossterm learns of one by a signal,
                // and if that is still pending when a key arrives it reports
                // the resize and leaves the key unread until the next one.
                // (A key within a `tick` of the resize can still run into that.)
                Readiness::Idle => Duration::ZERO,
                Readiness::Closed => {
                    let _ = tx.send(Input::Closed);
                    return;
                }
                // The tty has bytes, so reading returns at once — nearly
                // always. crossterm's poller is edge-triggered and can report
                // nothing for bytes it has already been told about; waiting a
                // `tick` in there (rather than zero) keeps that case from
                // turning into a busy loop against the level-triggered check
                // above.
                Readiness::Ready => tick,
            };
            match read_available(wait, &tx) {
                Ok(true) => {}
                // The event loop is gone, or the terminal failed under
                // crossterm; the send is moot in the first case.
                Ok(false) => return,
                Err(_) => {
                    let _ = tx.send(Input::Closed);
                    return;
                }
            }
        }
    });

    InputReader { events, stop }
}

/// Forward every event crossterm has ready within `wait`. `Ok(false)` once
/// the receiver is gone.
fn read_available(mut wait: Duration, tx: &mpsc::Sender<Input>) -> std::io::Result<bool> {
    while event::poll(wait)? {
        if tx.send(Input::Event(event::read()?)).is_err() {
            return Ok(false);
        }
        wait = Duration::ZERO;
    }
    Ok(true)
}

/// What `wait_readable` saw on the terminal.
#[derive(Debug, PartialEq, Eq)]
pub enum Readiness {
    /// Nothing arrived within the timeout.
    Idle,
    /// There are bytes to read.
    Ready,
    /// End-of-file or an error: the other end is gone.
    Closed,
}

#[cfg(unix)]
mod tty {
    use super::Readiness;
    use std::fs::File;
    use std::os::fd::{AsRawFd, RawFd};
    use std::time::Duration;

    /// The fd crossterm reads keys from: stdin when that is a terminal,
    /// otherwise `/dev/tty` (opened here a second time, kept open in `_file`).
    pub struct Input {
        fd: Option<RawFd>,
        _file: Option<File>,
    }

    impl Input {
        pub fn open() -> Self {
            // SAFETY: isatty only inspects the descriptor.
            if unsafe { libc::isatty(libc::STDIN_FILENO) } == 1 {
                return Self {
                    fd: Some(libc::STDIN_FILENO),
                    _file: None,
                };
            }
            let file = File::open("/dev/tty").ok();
            Self {
                fd: file.as_ref().map(|f| f.as_raw_fd()),
                _file: file,
            }
        }

        /// With no fd to look at, defer to crossterm entirely.
        pub fn wait_readable(&self, timeout: Duration) -> Readiness {
            match self.fd {
                Some(fd) => super::wait_readable(fd, timeout),
                None => Readiness::Ready,
            }
        }
    }
}

// NOTE: no non-unix path, as for signals: crossterm does all the waiting.
#[cfg(not(unix))]
mod tty {
    use super::Readiness;
    use std::time::Duration;

    pub struct Input;

    impl Input {
        pub fn open() -> Self {
            Self
        }

        pub fn wait_readable(&self, _timeout: Duration) -> Readiness {
            Readiness::Ready
        }
    }
}

/// Wait up to `timeout` for `fd` to have input, telling real bytes apart from
/// a closed terminal: both make the fd "readable", but a closed one has
/// nothing queued behind it.
///
/// `select` rather than `poll`, which macOS does not support on every
/// terminal device. `fd` must be below `FD_SETSIZE`; the terminal's always is.
#[cfg(unix)]
pub fn wait_readable(fd: std::os::fd::RawFd, timeout: Duration) -> Readiness {
    let mut tv = libc::timeval {
        tv_sec: timeout.as_secs() as libc::time_t,
        tv_usec: timeout.subsec_micros() as libc::suseconds_t,
    };
    // SAFETY: `set` is initialised by FD_ZERO before use and `fd` is a live
    // descriptor below FD_SETSIZE; select and ioctl only read and write the
    // locals passed to them.
    unsafe {
        let mut set: libc::fd_set = std::mem::zeroed();
        libc::FD_ZERO(&mut set);
        libc::FD_SET(fd, &mut set);
        let ready = libc::select(
            fd + 1,
            &mut set,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut tv,
        );
        if ready == 0 {
            return Readiness::Idle;
        }
        if ready < 0 {
            // A signal landing mid-wait is not the terminal's doing.
            return if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                Readiness::Idle
            } else {
                Readiness::Closed
            };
        }
        let mut queued: libc::c_int = 0;
        if libc::ioctl(fd, libc::FIONREAD, &mut queued) == -1 || queued <= 0 {
            return Readiness::Closed;
        }
    }
    Readiness::Ready
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    const SHORT: Duration = Duration::from_millis(20);

    /// A pty pair as `(master, slave)`: the slave is what a program like rug
    /// sees as its terminal, the master is the terminal emulator's end.
    fn open_pty() -> (OwnedFd, OwnedFd) {
        let (mut master, mut slave) = (0, 0);
        // SAFETY: openpty fills the two out-params; the null arguments ask
        // for defaults. The fds are owned from here on.
        unsafe {
            let rc = libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            assert_eq!(rc, 0, "openpty failed");
            (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
        }
    }

    fn write_all(fd: &OwnedFd, bytes: &[u8]) {
        // SAFETY: writes `bytes.len()` bytes from a live slice to a live fd.
        let n = unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
        assert_eq!(n, bytes.len() as isize);
    }

    /// A quiet terminal is `Idle`, a keystroke makes it `Ready`.
    #[test]
    fn live_terminal_is_idle_until_a_key_arrives() {
        let (master, slave) = open_pty();
        assert_eq!(wait_readable(slave.as_raw_fd(), SHORT), Readiness::Idle);

        // A newline, so the line reaches the slave in canonical mode too.
        write_all(&master, b"q\n");
        assert_eq!(
            wait_readable(slave.as_raw_fd(), Duration::from_secs(10)),
            Readiness::Ready
        );
    }

    /// The case this module exists for: once the terminal's end of the pty
    /// closes (a dropped ssh connection), the tty is "readable" with nothing
    /// in it, and that is reported as `Closed` — not `Ready`, which would
    /// send crossterm into its end-of-file spin.
    #[test]
    fn hung_up_terminal_is_closed_not_ready() {
        let (master, slave) = open_pty();
        drop(master);
        assert_eq!(
            wait_readable(slave.as_raw_fd(), Duration::from_secs(10)),
            Readiness::Closed
        );
    }
}
