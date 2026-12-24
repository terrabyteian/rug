//! Termination signals as values both front ends can consume.
//!
//! rug has to outlive a SIGINT, SIGTERM or SIGHUP for long enough to cancel
//! its children: dying on the default disposition orphans every running
//! terraform, which then holds its state lock with nobody supervising it. So
//! each front end installs these handlers while it has tasks to look after and
//! turns a signal into the engine's cancel path — headless awaits `recv`, the
//! TUI polls `try_recv` from its synchronous event loop.

use tokio::sync::mpsc;

/// A signal that asks rug to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// SIGINT: Ctrl-C in headless mode, or `kill -INT`.
    Interrupt,
    /// SIGTERM: what a CI cancel, a timeout or `kill` sends.
    Terminate,
    /// SIGHUP: the terminal went away (a dropped ssh connection, a closed
    /// multiplexer pane).
    Hangup,
}

impl Signal {
    pub fn name(self) -> &'static str {
        match self {
            Self::Interrupt => "SIGINT",
            Self::Terminate => "SIGTERM",
            Self::Hangup => "SIGHUP",
        }
    }

    /// The signal number. These three are the same on every unix.
    pub fn number(self) -> u8 {
        match self {
            Self::Hangup => 1,
            Self::Interrupt => 2,
            Self::Terminate => 15,
        }
    }

    /// The exit status for a run this signal ended: `128 + number`, the shell
    /// convention, so a caller can tell "rug was stopped" (130, 143, 129)
    /// from "terraform failed" (1).
    pub fn exit_code(self) -> u8 {
        128 + self.number()
    }
}

/// The installed handlers. Signals queue in arrival order until read.
pub struct Signals {
    rx: mpsc::UnboundedReceiver<Signal>,
}

impl Signals {
    /// Take over SIGINT, SIGTERM and SIGHUP for the rest of the process's
    /// life (the default "die at once" disposition does not come back, so
    /// only install this once there is something to shut down). Must be
    /// called from inside the tokio runtime.
    ///
    /// Except a SIGHUP that was already ignored when rug started: that is
    /// `nohup rug apply`, whose whole point is to survive the hangup.
    #[cfg(unix)]
    pub fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};

        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = if is_ignored(libc::SIGHUP) {
            None
        } else {
            Some(signal(SignalKind::hangup())?)
        };

        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let hung_up = async {
                    match hangup.as_mut() {
                        Some(h) => h.recv().await,
                        None => std::future::pending().await,
                    }
                };
                let sig = tokio::select! {
                    _ = interrupt.recv() => Signal::Interrupt,
                    _ = terminate.recv() => Signal::Terminate,
                    _ = hung_up => Signal::Hangup,
                };
                if tx.send(sig).is_err() {
                    break;
                }
            }
        });
        Ok(Self { rx })
    }

    // NOTE: no non-unix signal path, matching cancel: nothing ever arrives.
    #[cfg(not(unix))]
    pub fn install() -> std::io::Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        std::mem::forget(tx);
        Ok(Self { rx })
    }

    /// Signals that come from the returned sender only.
    #[cfg(test)]
    pub fn for_test() -> (mpsc::UnboundedSender<Signal>, Self) {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, Self { rx })
    }

    /// Wait for the next signal.
    pub async fn recv(&mut self) -> Signal {
        match self.rx.recv().await {
            Some(sig) => sig,
            // The forwarder only stops when this receiver is dropped.
            None => std::future::pending().await,
        }
    }

    /// The next signal already delivered, if any (non-blocking).
    pub fn try_recv(&mut self) -> Option<Signal> {
        self.rx.try_recv().ok()
    }
}

/// Whether `sig` is currently set to be ignored, which after an exec means the
/// parent asked for it.
#[cfg(unix)]
fn is_ignored(sig: libc::c_int) -> bool {
    // SAFETY: with a null new action, sigaction only writes the current one
    // into `current`; an all-zero sigaction is a valid place to put it.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(sig, std::ptr::null(), &mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Uses a signal nothing else in the test binary touches.
    #[cfg(unix)]
    #[test]
    fn an_ignored_signal_is_recognised() {
        assert!(!is_ignored(libc::SIGUSR2));
        // SAFETY: plain libc calls on a signal no other test uses.
        unsafe { libc::signal(libc::SIGUSR2, libc::SIG_IGN) };
        assert!(is_ignored(libc::SIGUSR2));
        unsafe { libc::signal(libc::SIGUSR2, libc::SIG_DFL) };
    }

    /// Exit statuses follow the shell's `128 + signal` convention.
    #[test]
    fn exit_codes_follow_the_shell_convention() {
        assert_eq!(Signal::Interrupt.exit_code(), 130);
        assert_eq!(Signal::Terminate.exit_code(), 143);
        assert_eq!(Signal::Hangup.exit_code(), 129);
    }

    /// The numbers hard-coded above are the platform's.
    #[cfg(unix)]
    #[test]
    fn numbers_match_libc() {
        assert_eq!(Signal::Interrupt.number() as i32, libc::SIGINT);
        assert_eq!(Signal::Terminate.number() as i32, libc::SIGTERM);
        assert_eq!(Signal::Hangup.number() as i32, libc::SIGHUP);
    }

    /// A real SIGHUP reaches `recv` instead of killing the process. Raised
    /// only after `install`, which has already replaced the default
    /// disposition, so the test binary survives it.
    #[cfg(unix)]
    #[tokio::test]
    async fn installed_handlers_deliver_a_raised_signal() {
        let mut signals = Signals::install().unwrap();
        assert_eq!(signals.try_recv(), None);

        // SAFETY: raise is a plain libc call; the handler is installed.
        unsafe {
            libc::raise(libc::SIGHUP);
        }

        let sig = tokio::time::timeout(Duration::from_secs(10), signals.recv())
            .await
            .expect("signal was not delivered within 10s");
        assert_eq!(sig, Signal::Hangup);
    }
}
