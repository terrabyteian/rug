use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::plan_cache::PlanHandle;
use crate::task::{CancelHandle, TaskEvent, TaskEventSender};

/// Spawn a task in a background tokio task, emitting events to `tx`.
///
/// Returns a `CancelHandle` with two escalation levels:
/// 1. `cancel()` → sends SIGINT (same as Ctrl+C); waits indefinitely for the
///    process to exit gracefully so tofu can release locks and print its
///    interrupt message.
/// 2. `force_kill()` → sends SIGKILL immediately if the process is still
///    running after a graceful-cancel request.
#[allow(clippy::too_many_arguments)] // subprocess spawn params; a struct would just move the noise
pub fn spawn_task(
    task_id: usize,
    module_path: std::path::PathBuf,
    _module_name: String,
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
        // Acquire semaphore slot; allow both cancel signals to abort the wait.
        let _permit = tokio::select! {
            result = semaphore.acquire_owned() => match result {
                Ok(p) => p,
                Err(_) => return,
            },
            _ = &mut sigint_rx  => {
                let _ = tx.send(TaskEvent::Finished { task_id, success: false });
                return;
            },
            _ = &mut sigkill_rx => {
                let _ = tx.send(TaskEvent::Finished { task_id, success: false });
                return;
            },
        };

        let mut cmd = Command::new(&binary);
        cmd.arg(&command)
            .args(&args)
            .current_dir(&module_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // Hand the plan fd to the child: `args` already reference it as
        // /dev/fd/N (same number in the child — fds are inherited across
        // fork, and holding `plan_fd` here pins the number until the child
        // has exited). The fd stays CLOEXEC in the parent so other children
        // never see it; only this child clears the flag, post-fork.
        #[cfg(unix)]
        if let Some(handle) = plan_fd.as_ref() {
            // Start at offset 0: macOS /dev/fd/N opens share this fd's offset.
            handle.rewind();
            let raw = handle.raw_fd();
            // SAFETY: the closure runs in the forked child before exec and
            // only calls fcntl, which is async-signal-safe.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::fcntl(raw, libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        let _ = tx.send(TaskEvent::Started { task_id });

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(TaskEvent::Line {
                    task_id,
                    line: format!("error: failed to spawn: {e}"),
                });
                let _ = tx.send(TaskEvent::Finished {
                    task_id,
                    success: false,
                });
                return;
            }
        };

        let pid = child.id();

        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        let tx_out = tx.clone();
        let tx_err = tx.clone();

        let out_task = tokio::spawn(forward_lines(stdout, task_id, tx_out));
        let err_task = tokio::spawn(forward_lines(stderr, task_id, tx_err));

        let success = tokio::select! {
            // Natural completion.
            status = child.wait() => {
                out_task.await.ok();
                err_task.await.ok();
                status.map(|s| s.success()).unwrap_or(false)
            },

            // Graceful cancel: send SIGINT then wait indefinitely.
            // A second escalation (force_kill) can arrive via sigkill_rx.
            _ = &mut sigint_rx => {
                if let Some(pid) = pid {
                    // NOTE: no non-unix cancel path; SIGINT escalation is unix-only by design.
                    #[cfg(unix)]
                    unsafe { libc::kill(pid as i32, libc::SIGINT); }
                }
                // Wait for graceful exit OR an explicit force-kill.
                tokio::select! {
                    _ = child.wait() => {},
                    _ = sigkill_rx => {
                        child.kill().await.ok();
                        child.wait().await.ok();
                    },
                }
                out_task.await.ok();
                err_task.await.ok();
                false
            },

            // Direct force-kill (e.g. second cancel before first completes,
            // or sigkill sent without a prior sigint).
            _ = &mut sigkill_rx => {
                child.kill().await.ok();
                child.wait().await.ok();
                out_task.await.ok();
                err_task.await.ok();
                false
            },
        };

        let _ = tx.send(TaskEvent::Finished { task_id, success });
    });

    CancelHandle::new(sigint_tx, sigkill_tx)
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
}
