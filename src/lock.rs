use crate::state::resolve_state_path;
use crate::util::{ago, strip_ansi};
use serde::Deserialize;
use std::path::{Path, PathBuf};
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

/// Read the lock file for a module using a local-backend `.lock.info` file.
///
/// Looks for `<statefile>.lock.info` next to the module's state file.
/// Returns `None` if no state file is found or no lock file exists.
pub fn read_lock_info(module_path: &Path) -> Option<LockInfo> {
    let state_path = resolve_state_path(module_path)?;
    let mut p = state_path.into_os_string();
    p.push(".lock.info");
    let content = std::fs::read_to_string(PathBuf::from(p)).ok()?;
    serde_json::from_str(&content).ok()
}

/// Parse lock information from tofu/terraform task output lines.
///
/// Works for any backend: whenever locking fails, tofu prints a "Lock Info:"
/// block to stdout/stderr containing the ID, Who, Operation and Created fields.
/// Scans from the end so it picks up the most recent lock error if there are
/// multiple in the same output buffer.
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

    Some(LockInfo {
        id: id?,
        who,
        operation,
        created,
    })
}

/// Strip ANSI escape codes and the box-drawing border (`│`, `╷`, `╵`) that
/// tofu/terraform prints around error messages.
fn strip_border(s: &str) -> String {
    let no_ansi = strip_ansi(s);
    no_ansi
        .trim_start_matches(['\u{2502}', '\u{2577}', '\u{2575}', ' '])
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
