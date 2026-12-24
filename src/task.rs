use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use crate::plan_cache::PlanHandle;
use crate::util::strip_ansi;

/// Status of a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Pending,
    Running,
    /// SIGINT sent; waiting for the process to exit gracefully.
    Cancelling,
    Success,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Success | Self::Failed | Self::Cancelled)
    }
}

/// Who started a task, and so who owns the plan it makes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// A key in the TUI, or a headless run.
    #[default]
    User,
    /// `rug ctl`. An agent may cancel only these tasks, and replace only the
    /// plans they made unless it says `--replace`.
    Ctl,
}

/// Counts of resource operations extracted from a plan or apply summary line.
///
/// Covers all operation types that appear in the Plan:/Apply complete! summary:
///   add     — resource will be created
///   change  — resource will be updated in-place
///   destroy — resource will be deleted
///   import  — resource will be imported (import blocks, tf 1.5+ / tofu)
///   forget  — resource will be removed from state without destroying (tofu 1.7+)
///
/// Note: `moved` blocks do not appear in the Plan: summary line in current
/// terraform/OpenTofu — they are only shown in the plan body text.
///
/// `has_summary` is set when any terminal Plan/Apply/Destroy summary line was
/// parsed, allowing the UI to distinguish "saw 0 changes" from "no output yet".
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResourceCounts {
    pub add: u32,
    pub change: u32,
    pub destroy: u32,
    pub import: u32,
    pub forget: u32,
    /// A "No changes." line was seen.
    pub no_changes: bool,
    /// The plan only saves new output values to the state. terraform prints no
    /// `Plan:` line for one.
    #[serde(default)]
    pub outputs_only: bool,
    /// A terminal summary line was parsed (Plan:, Apply complete!, Destroy complete!).
    /// Not sent to `rug ctl`, which only ever gets counts that have one.
    #[serde(skip_serializing, default = "summary_seen")]
    pub has_summary: bool,
    /// They say what an apply or destroy did, not what is planned.
    #[serde(skip)]
    pub applied: bool,
}

fn summary_seen() -> bool {
    true
}

impl ResourceCounts {
    pub fn all_zero(&self) -> bool {
        self.add == 0
            && self.change == 0
            && self.destroy == 0
            && self.import == 0
            && self.forget == 0
    }

    /// The sum of those that have a summary; `None` if none of them has.
    pub fn total<'a>(counts: impl Iterator<Item = &'a Self>) -> Option<Self> {
        let counts: Vec<&Self> = counts.filter(|c| c.has_summary).collect();
        if counts.is_empty() {
            return None;
        }
        let sum = |f: fn(&Self) -> u32| counts.iter().map(|c| f(c)).sum();
        let no_changes = counts.iter().all(|c| c.no_changes);
        Some(Self {
            add: sum(|c| c.add),
            change: sum(|c| c.change),
            destroy: sum(|c| c.destroy),
            import: sum(|c| c.import),
            forget: sum(|c| c.forget),
            no_changes,
            outputs_only: !no_changes && counts.iter().all(|c| c.no_changes || c.outputs_only),
            has_summary: true,
            applied: counts.iter().all(|c| c.applied),
        })
    }
}

/// How the summary of what an apply or destroy *did* starts. Its `Plan:` line
/// comes earlier and only says what it is about to do.
const APPLIED: [&str; 2] = [
    "Apply complete! Resources: ",
    "Destroy complete! Resources: ",
];

/// Try to extract resource operation counts from a single output line.
///
/// Handles:
///   "No changes. ..."
///   "You can apply this plan to save these new output values to the ..."
///   "Plan: N to add, N to change, N to destroy[, N to move][, N to import][, N to forget]."
///     optionally followed by " Actions: N to invoke." on the same line (terraform 1.14+)
///   "Apply complete! Resources: N added, N changed, N destroyed[, ...]."
///   "Destroy complete! Resources: N destroyed."
///
/// Returns `None` if the line is not a recognised summary line. One that is can
/// still be quoted from a value: `Task::read_counts` decides which one counts.
pub fn parse_counts_from_line(line: &str) -> Option<ResourceCounts> {
    // terraform starts every summary in the first column. An indented one is
    // the text of some resource or output value in the plan. A carriage return
    // in such a value would hide the indentation, and no summary has one.
    if line.trim_end().contains('\r') {
        return None;
    }
    let clean = strip_ansi(line).trim_end().to_string();

    if clean.starts_with("No changes.") {
        return Some(ResourceCounts {
            no_changes: true,
            has_summary: true,
            ..Default::default()
        });
    }

    // Printed only when outputs are all that changes, unlike the
    // "Changes to Outputs:" above it. The rest of the sentence names the
    // binary and is wrapped.
    if clean.starts_with("You can apply this plan to save these new output values") {
        return Some(ResourceCounts {
            outputs_only: true,
            has_summary: true,
            ..Default::default()
        });
    }

    // "Plan: N to add, N to change, N to destroy[, ...].", always all three.
    let plan = clean.strip_prefix("Plan: ").filter(|rest| {
        let mut verbs = [" to add", " to change", " to destroy"].iter();
        verbs.all(|verb| rest.contains(verb))
    });
    if let Some(rest) = plan {
        let mut counts = parse_segment(rest, "to");
        counts.has_summary = true;
        return Some(counts);
    }

    // "Apply complete! Resources: N added, N changed, N destroyed[, ...]."
    // "Destroy complete! Resources: N destroyed."
    if let Some(rest) = APPLIED.iter().find_map(|p| clean.strip_prefix(p)) {
        let mut counts = parse_segment(rest, "");
        counts.has_summary = true;
        counts.applied = true;
        return Some(counts);
    }

    None
}

/// Parse a comma-separated list of count segments. A full stop ends a segment
/// too: another sentence can follow on the line (`3 to destroy. Actions: …`),
/// and taking it for part of the last count would lose what is destroyed.
///
/// `sep` is the word between the number and the verb (e.g. "to" for plan).
/// Pass `""` for apply/destroy format where number immediately precedes the verb.
fn parse_segment(text: &str, sep: &str) -> ResourceCounts {
    let mut counts = ResourceCounts::default();
    for part in text.split([',', '.']) {
        let tokens: Vec<&str> = part.split_whitespace().collect();
        let (n_str, verb) = if sep.is_empty() {
            // "N verb" — apply/destroy format
            if tokens.len() >= 2 {
                (tokens[0], tokens[1])
            } else {
                continue;
            }
        } else {
            // "N sep verb" — plan format
            if tokens.len() >= 3 && tokens[1] == sep {
                (tokens[0], tokens[2])
            } else {
                continue;
            }
        };
        let Ok(n) = n_str.parse::<u32>() else {
            continue;
        };
        match verb {
            "add" | "added" => counts.add = n,
            "change" | "changed" => counts.change = n,
            "destroy" | "destroyed" => counts.destroy = n,
            "import" | "imported" => counts.import = n,
            // OpenTofu: remove from state without destroying (tofu 1.7+)
            "forget" | "forgotten" | "remove" | "removed" => counts.forget = n,
            _ => {}
        }
    }
    counts
}

/// Handle for cancelling a spawned task.
///
/// First call to `cancel()` sends SIGINT (graceful shutdown — same as Ctrl+C).
/// If the process hasn't exited by the time `force_kill()` is called, SIGKILL
/// is sent immediately. Both methods are idempotent.
pub struct CancelHandle {
    sigint: Option<tokio::sync::oneshot::Sender<()>>,
    sigkill: Option<tokio::sync::oneshot::Sender<()>>,
}

impl CancelHandle {
    pub fn new(
        sigint: tokio::sync::oneshot::Sender<()>,
        sigkill: tokio::sync::oneshot::Sender<()>,
    ) -> Self {
        Self {
            sigint: Some(sigint),
            sigkill: Some(sigkill),
        }
    }

    /// Send SIGINT — graceful shutdown. No-op if already sent.
    pub fn cancel(&mut self) {
        if let Some(tx) = self.sigint.take() {
            let _ = tx.send(());
        }
    }

    /// Send SIGKILL — immediate termination. No-op if already sent.
    pub fn force_kill(&mut self) {
        if let Some(tx) = self.sigkill.take() {
            let _ = tx.send(());
        }
    }
}

/// A single unit of work: run a terraform command in a module directory.
pub struct Task {
    pub id: usize,
    pub module_path: PathBuf,
    pub module_name: String,
    pub command: String,
    pub status: TaskStatus,
    pub output_lines: Vec<String>,
    pub started_at: Option<Instant>,
    pub finished_at: Option<Instant>,
    /// For plan tasks: the anonymous file terraform writes via
    /// `-out /dev/fd/N`. Moved into PlanCache on successful completion;
    /// dropped (fd closed) otherwise.
    pub plan_output: Option<PlanHandle>,
    /// The `-target=` addresses this task was scoped to (plan, apply, destroy,
    /// taint, state rm). Empty = untargeted (full) operation. Used for display;
    /// for plan tasks it is also registered into the plan cache alongside
    /// `plan_output`.
    pub targets: Vec<String>,
    /// For apply tasks consuming a cached plan: dropped (fd closed, plan
    /// bytes reclaimed) once the task reaches a terminal state.
    pub apply_plan: Option<PlanHandle>,
    /// Resource operation counts parsed from the plan/apply/destroy summary line.
    /// None until a summary line has been seen in the task output. Set by
    /// `read_counts`.
    pub resource_counts: Option<ResourceCounts>,
    /// Handle for gracefully cancelling the spawned task (SIGINT → SIGKILL).
    /// None for tasks that are still in the module queue (not yet spawned).
    pub cancel_handle: Option<CancelHandle>,
    pub origin: Origin,
}

impl Task {
    /// Whether this task, having succeeded, changed the state, which makes every
    /// plan from before it stale. An apply or destroy that changed no resource
    /// may not have. Nor may a `taint` of something already tainted, but making
    /// a plan again costs less than being offered one that is refused. The only
    /// `state` command run beside cached plans is `state rm`, which fails if it
    /// removes nothing.
    pub fn changed_state(&self) -> bool {
        match self.command.as_str() {
            "apply" | "destroy" => {
                let counts = self.resource_counts.as_ref();
                counts.is_some_and(|c| c.has_summary && !c.all_zero())
            }
            "state" | "taint" => true,
            _ => false,
        }
    }

    /// Take the resource counts from `line`, the next one of the output, if it
    /// is the command's own summary.
    ///
    /// The first summary is, and an apply or destroy prints a second one when it
    /// is done. Whatever looks like one after that is quoted: the output values
    /// below `Apply complete!` start in the first column, and so does a warning
    /// below `Plan:` if there is no colour.
    pub fn read_counts(&mut self, line: &str) {
        let applies = match self.command.as_str() {
            "plan" => false,
            "apply" | "destroy" => true,
            _ => return,
        };
        let Some(counts) = parse_counts_from_line(line) else {
            return;
        };
        let is_own = match &self.resource_counts {
            None => applies || !counts.applied,
            Some(before) => applies && counts.applied && !before.applied,
        };
        if is_own {
            self.resource_counts = Some(counts);
        }
    }

    pub fn elapsed(&self) -> Option<Duration> {
        match (self.started_at, self.finished_at) {
            (Some(s), Some(f)) => Some(f.duration_since(s)),
            (Some(s), None) => Some(s.elapsed()),
            _ => None,
        }
    }

    pub fn elapsed_str(&self) -> String {
        match self.elapsed() {
            Some(d) => format!("{}s", d.as_secs()),
            None => String::new(),
        }
    }
}

/// Messages streamed from a running task back to the app.
///
/// `at` is when it happened. The TUI only reads events about ten times a
/// second, so the time it reads one says little about a quick task.
#[derive(Debug)]
pub enum TaskEvent {
    Started {
        task_id: usize,
        at: Instant,
    },
    Line {
        task_id: usize,
        line: String,
    },
    Finished {
        task_id: usize,
        success: bool,
        at: Instant,
    },
}

pub type TaskEventSender = mpsc::UnboundedSender<TaskEvent>;
pub type TaskEventReceiver = mpsc::UnboundedReceiver<TaskEvent>;

/// The line that says why a command failed: the first one starting `Error:`,
/// or `error:` where rug couldn't start it.
pub fn first_error(lines: &[String]) -> Option<String> {
    let mut lines = lines.iter().map(|line| crate::lock::strip_border(line));
    lines.find(|line| line.starts_with("Error:") || line.starts_with("error:"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_error_is_the_first_line_of_the_first_diagnostic() {
        let lines = |lines: &[&str]| lines.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        let output = lines(&[
            "Warning: Error: is only a word here",
            "\x1b[31m\u{2577}\x1b[0m",
            "\x1b[31m\u{2502}\x1b[0m \x1b[1m\x1b[31mError: \x1b[0mNo such resource instance",
            "\u{2502} Could not find it.",
            "\u{2502} Error: another",
        ]);
        let first = Some("Error: No such resource instance".to_string());
        assert_eq!(first_error(&output), first);
        let spawn = lines(&["error: failed to spawn: not found"]);
        assert_eq!(first_error(&spawn), Some(spawn[0].clone()));
        assert_eq!(first_error(&lines(&["killed"])), None);
    }

    #[test]
    fn parses_plan_summary_line() {
        let counts = parse_counts_from_line("Plan: 2 to add, 1 to change, 3 to destroy.").unwrap();
        assert_eq!(counts.add, 2);
        assert_eq!(counts.change, 1);
        assert_eq!(counts.destroy, 3);
        assert!(counts.has_summary);
        assert!(!counts.no_changes);
    }

    #[test]
    fn parses_import_and_forget_counts() {
        let counts = parse_counts_from_line(
            "Plan: 1 to add, 0 to change, 0 to destroy, 1 to import, 2 to forget.",
        )
        .unwrap();
        assert_eq!(counts.add, 1);
        assert_eq!(counts.import, 1);
        assert_eq!(counts.forget, 2);
    }

    #[test]
    fn parses_apply_complete_line() {
        let counts =
            parse_counts_from_line("Apply complete! Resources: 2 added, 1 changed, 0 destroyed.")
                .unwrap();
        assert_eq!(counts.add, 2);
        assert_eq!(counts.change, 1);
        assert_eq!(counts.destroy, 0);
        assert!(counts.has_summary);
    }

    #[test]
    fn parses_destroy_complete_line() {
        let counts = parse_counts_from_line("Destroy complete! Resources: 3 destroyed.").unwrap();
        assert_eq!(counts.destroy, 3);
        assert!(counts.has_summary);
    }

    #[test]
    fn parses_no_changes_line() {
        let counts =
            parse_counts_from_line("No changes. Your infrastructure matches the configuration.")
                .unwrap();
        assert!(counts.no_changes);
        assert!(counts.has_summary);
        assert!(counts.all_zero());
    }

    /// As both binaries print it: wrapped, the name of the binary apart. The
    /// heading above it is no evidence: a plan with counts has it as well.
    #[test]
    fn parses_an_outputs_only_plan() {
        for binary in ["Terraform", "OpenTofu"] {
            let counts = parse_counts_from_line(&format!(
                "You can apply this plan to save these new output values to the {binary}"
            ))
            .unwrap();
            assert!(counts.outputs_only && counts.has_summary && counts.all_zero());
        }
        assert!(parse_counts_from_line("Changes to Outputs:").is_none());
    }

    /// Real numbers win over the two words for a plan without any.
    #[test]
    fn total_keeps_the_words_only_while_there_are_no_numbers() {
        let parse = |line| parse_counts_from_line(line).unwrap();
        let none = parse("No changes.");
        let outputs = parse("You can apply this plan to save these new output values");
        let two = parse("Plan: 2 to add, 0 to change, 1 to destroy.");
        let total = |counts: &[&ResourceCounts]| ResourceCounts::total(counts.iter().copied());

        assert!(total(&[]).is_none());
        assert!(total(&[&ResourceCounts::default()]).is_none());
        assert!(total(&[&none, &none]).unwrap().no_changes);
        let t = total(&[&none, &outputs]).unwrap();
        assert!(t.outputs_only && !t.no_changes);
        let t = total(&[&none, &outputs, &two, &two]).unwrap();
        assert_eq!((t.add, t.destroy), (4, 2));
        assert!(!t.outputs_only && !t.no_changes);
    }

    #[test]
    fn parses_ansi_wrapped_summary_line() {
        let counts =
            parse_counts_from_line("\x1b[1mPlan: 1 to add, 0 to change, 0 to destroy.\x1b[0m")
                .unwrap();
        assert_eq!(counts.add, 1);
        assert!(counts.has_summary);
    }

    #[test]
    fn ordinary_line_returns_none() {
        assert!(parse_counts_from_line("Terraform will perform the following actions:").is_none());
        // Provisioner output that happens to use the word.
        assert!(parse_counts_from_line("x (local-exec): Resources: 9 added").is_none());
    }

    /// A multi-line output value is printed under the real summary, and must
    /// not replace what it says is destroyed.
    #[test]
    fn a_summary_quoted_in_a_value_is_not_one() {
        for line in [
            "        Plan: 1 to add, 0 to change, 0 to destroy.",
            "        No changes.",
            // The terminal overwrites the indentation, and so does `strip_ansi`.
            "        x\rNo changes. Nothing to see.",
            "        \rPlan: 1 to add, 0 to change, 0 to destroy.\r",
            "Plan: 9 to add later",
        ] {
            assert!(parse_counts_from_line(line).is_none(), "{line:?}");
        }
    }

    /// Terraform 1.14 adds its actions to the summary line. They are not
    /// resources, and must not hide the count in front of them.
    #[test]
    fn an_actions_suffix_does_not_hide_the_destroy_count() {
        for line in [
            "Plan: 1 to add, 2 to change, 3 to destroy. Actions: 4 to invoke.",
            "Apply complete! Resources: 1 added, 2 changed, 3 destroyed. Actions: 4 invoked.",
        ] {
            let counts = parse_counts_from_line(line).unwrap();
            assert_eq!((counts.add, counts.change, counts.destroy), (1, 2, 3));
        }
    }
}
