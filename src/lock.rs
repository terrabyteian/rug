use crate::state::resolve_state_path;
use crate::util::{ago, strip_ansi};
use serde::Deserialize;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::SystemTime;

#[derive(Debug, Clone, Deserialize)]
pub struct LockInfo {
    #[serde(rename = "ID")]
    pub id: String,
    #[serde(rename = "Who")]
    pub who: String,
    #[serde(rename = "Operation")]
    pub operation: String,
    /// When it was taken, as terraform wrote it. Empty if it didn't say.
    #[serde(rename = "Created", default)]
    pub created: String,
}

/// A lock that `force-unlock` can't remove: it goes when the process that holds
/// it ends, and no sooner.
#[derive(Debug, Clone)]
pub enum HeldLock {
    /// On a local state file, held right now.
    Local(LockInfo),
    /// In Postgres, seen by the module's last task. It belongs to the holder's
    /// database session, so `force-unlock` reports success and changes nothing.
    /// Who that is can't be known: the `Lock Info:` that terraform prints is
    /// about the command that was refused.
    Postgres,
}

impl LockInfo {
    /// What holds the lock and since when, as far as it says: `apply 2m ago`.
    /// This is what tells a stale lock from one that is in use.
    pub fn held_for(&self, now: SystemTime) -> String {
        let op = &self.operation;
        let op = op.strip_prefix("OperationType").unwrap_or(op);
        let age = utc_seconds(&self.created).and_then(|created| {
            let now = now.duration_since(SystemTime::UNIX_EPOCH).ok()?;
            // The holder's clock can be ahead of this one.
            Some(ago(now.as_secs().saturating_sub(created)))
        });
        [Some(op.to_lowercase()), age]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Seconds since 1970 of a lock's `Created`: `2026-12-24T06:11:22.526Z` in
/// JSON, `2026-12-24 06:11:22.526 +0000 UTC` in task output. `None` for
/// anything else, including the year 1 that stands for "not set".
fn utc_seconds(created: &str) -> Option<u64> {
    let (time, rest) = created.split_at_checked(19)?;
    let zone = rest.trim_start_matches(|c: char| c == '.' || c == ' ' || c.is_ascii_digit());
    if zone != "Z" && !zone.starts_with("+0000") {
        return None;
    }
    let fields: Vec<u64> = time
        .split(['-', 'T', ' ', ':'])
        .map(|f| f.parse().ok())
        .collect::<Option<_>>()?;
    let [year, month @ 1..=12, day, hour, minute, second] = fields[..] else {
        return None;
    };
    // Counted from March, so that a leap day is the last day of its year.
    let (y, m) = if month > 2 {
        (year, month - 3)
    } else {
        (year.checked_sub(1)?, month + 9)
    };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day;
    // 1970-01-01 by the same count.
    let days = days.checked_sub(719_469)?;
    Some(((days * 24 + hour) * 60 + minute) * 60 + second)
}

/// The lock another process holds on a module's local state right now. `None`
/// for a remote backend.
///
/// The operating system says whether the state file is locked; who holds it is
/// in the `.<name>.lock.info` beside it. That file alone proves nothing: a
/// killed process leaves it behind, and its lock is gone all the same.
pub fn read_local_lock(module_path: &Path) -> Option<LockInfo> {
    let state_path = resolve_state_path(module_path)?;
    if !is_locked(&state_path) {
        return None;
    }
    let name = state_path.file_name()?.to_str()?;
    let name = name.strip_prefix('.').unwrap_or(name);
    let info = state_path.with_file_name(format!(".{name}.lock.info"));
    serde_json::from_str(&std::fs::read_to_string(info).ok()?).ok()
}

/// Whether another process has the POSIX lock that terraform and tofu take on
/// a local state file.
fn is_locked(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut lock = whole_file_lock();
    // SAFETY: F_GETLK only reads and writes `lock`, which outlives the call.
    let asked = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) };
    asked == 0 && lock.l_type != libc::F_UNLCK as libc::c_short
}

fn whole_file_lock() -> libc::flock {
    // SAFETY: `flock` is plain integers; zero start and length is the whole file.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as libc::c_short;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    lock
}

/// Parse lock information from tofu/terraform task output lines.
///
/// Works for any backend: whenever locking fails, tofu prints a "Lock Info:"
/// block to stdout/stderr containing the ID, Who, Operation and Created fields.
/// Scans from the end so it picks up the most recent lock error if there are
/// multiple in the same output buffer.
///
/// `who`, `operation` and `created` are empty if the block is not about the
/// holder (`http_holder`).
pub fn parse_lock_from_output(lines: &[String]) -> Option<LockInfo> {
    // Scan from the end to find the last "Lock Info:" marker.
    let lock_pos = lines
        .iter()
        .rposition(|l| strip_border(l).contains("Lock Info:"))?;

    let mut id = None;
    let mut who = String::new();
    let mut operation = String::new();
    let mut created = String::new();

    for line in &lines[lock_pos + 1..] {
        let clean = strip_border(line);
        let trimmed = clean.trim();
        if let Some(v) = trimmed.strip_prefix("ID:") {
            id = Some(v.trim().to_string());
        } else if let Some(v) = trimmed.strip_prefix("Who:") {
            who = v.trim().to_string();
        } else if let Some(v) = trimmed.strip_prefix("Operation:") {
            operation = v.trim().to_string();
        } else if let Some(v) = trimmed.strip_prefix("Created:") {
            created = v.trim().to_string();
        } else if trimmed.starts_with("Info:") {
            break; // The block's last field.
        }
    }

    let block = LockInfo {
        id: id?,
        who,
        operation,
        created,
    };
    Some(match http_holder(&lines[..lock_pos], &block.id) {
        HttpHolder::InBlock => block,
        HttpHolder::Unknown(id) => LockInfo {
            id: id.unwrap_or(block.id),
            who: String::new(),
            operation: String::new(),
            created: String::new(),
        },
    })
}

/// Whether a `Lock Info:` block is about the lock's holder.
enum HttpHolder {
    InBlock,
    /// It is about the command that was refused: naming that as the holder
    /// would make a lock in use look like one the user left behind. With the
    /// holder's lock ID, if the message has it.
    Unknown(Option<String>),
}

/// What the message above a `Lock Info:` block says about it. With the `http`
/// backend, terraform 1.5 puts only the ID of the real lock in the message.
/// If the server didn't send the lock, as it doesn't have to, terraform 1.5 and
/// OpenTofu say so there and print a lock of their own.
fn http_holder(above: &[String], block_id: &str) -> HttpHolder {
    let above: Vec<String> = above.iter().map(|l| strip_border(l)).collect();
    let start = above.iter().rposition(|l| l.starts_with("Error message:"));
    // Joined, because terraform wraps it.
    let message = above[start.unwrap_or(above.len())..].join(" ");
    if !message.contains("HTTP remote state already locked") {
        return HttpHolder::InBlock;
    }
    match message
        .split_whitespace()
        .find_map(|w| w.strip_prefix("ID="))
    {
        Some(id) if id == block_id => HttpHolder::InBlock,
        id => HttpHolder::Unknown(id.map(str::to_string)),
    }
}

/// Strip ANSI escape codes and the box-drawing border (`│`, `╷`, `╵`) that
/// tofu/terraform prints around error messages.
pub fn strip_border(s: &str) -> String {
    let no_ansi = strip_ansi(s);
    no_ansi
        .trim_start_matches(['\u{2502}', '\u{2577}', '\u{2575}', ' '])
        .to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Another process holding the lock on a module's local state, as a running
    /// apply would. Drop it and the lock is gone.
    pub(crate) struct Holder(std::process::Child);

    impl Holder {
        pub(crate) fn lock(module: &Path) -> Self {
            use std::os::unix::process::CommandExt;
            let info = r#"{"ID":"local-1","Who":"me@host","Operation":"OperationTypeApply"}"#;
            std::fs::write(module.join(".terraform.tfstate.lock.info"), info).unwrap();
            let state = module.join("terraform.tfstate");
            std::fs::write(&state, "{}").unwrap();
            let file = std::fs::File::options().write(true).open(state).unwrap();
            let fd = file.as_raw_fd();
            let mut command = std::process::Command::new("sleep");
            command.arg("30");
            // SAFETY: only fcntl, which is async-signal-safe, runs in the child.
            // The lock belongs to that process and outlives its exec, as long as
            // the descriptor does.
            unsafe {
                command.pre_exec(move || {
                    let lock = whole_file_lock();
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1
                        || libc::fcntl(fd, libc::F_SETLK, &lock) == -1
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            Self(crate::runner::spawn_alone(|| command.spawn()).unwrap())
        }
    }

    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A killed holder leaves its info file behind, but not its lock.
    #[test]
    fn a_local_lock_lasts_as_long_as_its_holder() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_local_lock(dir.path()).is_none());
        let holder = Holder::lock(dir.path());
        assert_eq!(read_local_lock(dir.path()).unwrap().who, "me@host");
        drop(holder);
        assert!(dir.path().join(".terraform.tfstate.lock.info").exists());
        assert!(read_local_lock(dir.path()).is_none());
    }

    fn lines(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn full_block_parses_id_and_who() {
        let out = lines(&[
            "│ Error: Error acquiring the state lock",
            "│",
            "│ Lock Info:",
            "│   ID:        abc-123",
            "│   Path:      terraform.tfstate",
            "│   Operation: OperationTypePlan",
            "│   Who:       user@host",
            "│   Version:   1.13.11",
            "│   Created:   2026-12-24 06:11:05.619548 +0000 UTC",
            "│   Info:      ",
            "│ ID: not part of the block",
        ]);
        let info = parse_lock_from_output(&out).unwrap();
        assert_eq!(info.id, "abc-123");
        assert_eq!(info.who, "user@host");
        assert_eq!(info.operation, "OperationTypePlan");
        assert_eq!(info.created, "2026-12-24 06:11:05.619548 +0000 UTC");
    }

    #[test]
    fn created_is_read_in_both_spellings() {
        for (created, seconds) in [
            ("2026-12-24T06:11:22.526187Z", Some(1_798_092_682)),
            ("2026-12-24 06:11:22.526187 +0000 UTC", Some(1_798_092_682)),
            ("2024-02-29T00:00:00Z", Some(1_709_164_800)),
            ("2024-03-01T00:00:00Z", Some(1_709_251_200)),
            ("1970-01-01T00:00:00Z", Some(0)),
            // Not set, another zone, and no date at all.
            ("0001-01-01 00:00:00 +0000 UTC", None),
            ("2026-12-24T06:11:22+02:00", None),
            ("2026-13-24T06:11:22Z", None),
            ("yesterday at about noon", None),
            ("ééééééééééé", None),
            ("", None),
        ] {
            assert_eq!(utc_seconds(created), seconds, "{created:?}");
        }
    }

    #[test]
    fn held_for_says_what_is_known() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_798_092_682 + 125);
        let held = |operation: &str, created: &str| {
            let lock = LockInfo {
                id: "1".to_string(),
                who: "me".to_string(),
                operation: operation.to_string(),
                created: created.to_string(),
            };
            lock.held_for(now)
        };
        let created = "2026-12-24T06:11:22.526187Z";
        assert_eq!(held("OperationTypeApply", created), "apply 2m ago");
        assert_eq!(held("state-rm", ""), "state-rm");
        assert_eq!(held("", created), "2m ago");
        assert_eq!(held("", ""), "");
        // A clock that is ahead.
        assert_eq!(held("taint", "2026-12-24T07:00:00Z"), "taint 0s ago");
    }

    #[test]
    fn no_lock_block_returns_none() {
        let out = lines(&[
            "Apply complete!",
            "Resources: 1 added, 0 changed, 0 destroyed.",
        ]);
        assert!(parse_lock_from_output(&out).is_none());
    }

    #[test]
    fn missing_id_returns_none() {
        let out = lines(&[
            "│ Lock Info:",
            "│   Who:       user@host",
            "│   Operation: OperationTypePlan",
        ]);
        assert!(parse_lock_from_output(&out).is_none());
    }

    #[test]
    fn last_block_wins() {
        let out = lines(&[
            "│ Lock Info:",
            "│   ID:        first-id",
            "│   Who:       first@host",
            "│   Operation: OperationTypePlan",
            "some unrelated retry output",
            "│ Lock Info:",
            "│   ID:        second-id",
            "│   Who:       second@host",
            "│   Operation: OperationTypeApply",
        ]);
        let info = parse_lock_from_output(&out).unwrap();
        assert_eq!(info.id, "second-id");
        assert_eq!(info.who, "second@host");
    }

    /// What terraform 1.5.7, 1.17.3 and tofu 1.13.11 print for a lock that an
    /// apply holds, and for one the server says nothing about.
    #[test]
    fn a_refused_plan_is_not_taken_for_the_holder_of_an_http_lock() {
        let parse = |message: &[&str]| {
            let mut out = vec!["│ Error: Error acquiring the state lock", "│"];
            out.extend(message);
            out.extend([
                "│ Lock Info:",
                "│   ID:        block-id",
                "│   Operation: OperationTypePlan",
                "│   Who:       me@host",
                "│   Created:   2026-12-24 06:11:05.619548 +0000 UTC",
                "│   Info:      ",
            ]);
            let lock = parse_lock_from_output(&lines(&out)).unwrap();
            let known = [&lock.who, &lock.operation, &lock.created].map(|s| !s.is_empty());
            (lock.id, known)
        };
        let locked = "│ Error message: HTTP remote state already locked:";
        let (id, known) = parse(&[locked, "│ ID=block-id"]);
        assert_eq!((id.as_str(), known), ("block-id", [true; 3]));
        let (id, known) = parse(&[locked, "│ ID=holder-id"]);
        assert_eq!((id.as_str(), known), ("holder-id", [false; 3]));
        let (id, known) =
            parse(&["│ Error message: HTTP remote state already locked, failed to unmarshal body"]);
        assert_eq!((id.as_str(), known), ("block-id", [false; 3]));
        // Another backend's message can have anything in it.
        let (id, known) = parse(&["│ Error message: operation error S3: PutObject, ID=x"]);
        assert_eq!((id.as_str(), known), ("block-id", [true; 3]));
    }
}
