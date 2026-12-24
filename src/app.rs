use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::control::ControlStatus;
use crate::discovery;
use crate::engine::{TaskEngine, TaskSpec};
use crate::lock::{parse_lock_from_output, read_local_lock, HeldLock, LockInfo};
use crate::module::Module;
use crate::output_search::{OutputPin, OutputSearch};
use crate::plan_cache::PlanHandle;
use crate::plan_inputs::Hashed;
use crate::state::{has_pg_backend, has_remote_backend, StateContent};
use crate::task::{first_error, Origin, ResourceCounts, Task, TaskStatus};
use crate::ui::output_layout::OutputLayout;

/// The two top-level screens: the module picker and the run board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Select,
    Run,
}

/// One module brought into a Run session. `path` is the source of truth;
/// `module_idx` is a cache into `app.modules`, re-resolved after a refresh.
#[derive(Debug, Clone)]
pub struct SessionModule {
    pub module_idx: usize,
    pub path: PathBuf,
    pub name: String,
    /// Added by `rug ctl` to a session the user already had. A guest row
    /// works with the Shift keys, but a lowercase key reaches it only if it is
    /// marked, and it does not count when `Enter` decides whether the user's
    /// picks are the same session. Otherwise an agent adding a module would
    /// widen the user's next `p` or `d` to it.
    pub guest: bool,
}

/// The set of modules the user is running actions against on the Run screen,
/// plus that screen's board/output view state.
pub struct RunSession {
    /// Display order = selection order at creation.
    pub modules: Vec<SessionModule>,
    /// Cursor index into `modules` (never into `app.modules`).
    pub cursor: usize,
    /// Board multi-select: indices into `modules`.
    pub selected: Vec<usize>,
    /// Anchor position for range-select on the board.
    pub select_anchor: Option<usize>,
    /// The oldest task a module's row can show, by path. The row shows one
    /// task out of this and all later ones (`TaskEngine::module_task`), so a
    /// queued task can neither hide the running one nor make its result go
    /// missing.
    pub first_task: HashMap<PathBuf, usize>,
    /// Tasks with a lower id were started before this session (`·prev`).
    pub opened_at_task: usize,
    /// The earlier failure whose output the pane shows instead of the display
    /// task's. Ignored once that is no longer the cursor row's earlier failure.
    pub failed_output: Option<usize>,
    /// Output pane fills the whole window.
    pub fullscreen: bool,
    /// Display rows scrolled up from the tail; 0 = tail-follow.
    pub output_scroll: usize,
    /// Content the pane stays on while output arrives; `output_scroll` then
    /// follows from it (`App::place_output`). `None` while following the tail.
    pub output_pin: Option<OutputPin>,
    /// Soft-wrap long output lines.
    pub output_wrap: bool,
    /// The search in the output pane, open or kept.
    pub search: Option<OutputSearch>,
    /// In-progress or completed drag selection over the output pane.
    pub selection: Option<OutputSelection>,
    /// A press anchor waiting to be promoted into a selection by a drag.
    pub pending_sel: Option<PendingSel>,
    pub created_at: Instant,
}

impl RunSession {
    pub fn new(modules: Vec<SessionModule>) -> Self {
        Self {
            modules,
            cursor: 0,
            selected: Vec::new(),
            select_anchor: None,
            first_task: HashMap::new(),
            opened_at_task: 0,
            failed_output: None,
            fullscreen: false,
            output_scroll: 0,
            output_pin: None,
            output_wrap: false,
            search: None,
            selection: None,
            pending_sel: None,
            created_at: Instant::now(),
        }
    }
}

/// A position in output content: source line index + char index into the
/// ANSI-stripped line text. Content-anchored so selections survive resize,
/// wrap toggles, and streaming appends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SelPos {
    pub line: usize,
    pub ch: usize,
}

/// An in-progress or completed drag selection over the output pane.
#[derive(Debug, Clone, Copy)]
pub struct OutputSelection {
    /// Display task the coordinates refer to; the selection is dropped when
    /// the cursor module's display task changes.
    pub task: Option<usize>,
    pub anchor: SelPos,
    pub head: SelPos,
    pub dragging: bool,
}

impl OutputSelection {
    /// `(min, max)` of `anchor`/`head` in document order.
    pub fn ordered(&self) -> (SelPos, SelPos) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// True when `anchor == head` (a click with no drag).
    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// A left-press on output content that has not yet become a selection.
/// Promoted to an `OutputSelection` by the first drag; discarded on release.
#[derive(Debug, Clone, Copy)]
pub struct PendingSel {
    /// Display task at press time; stale pendings are discarded.
    pub task: Option<usize>,
    pub pos: SelPos,
}

/// Per-module info shown in a confirmation overlay.
#[derive(Debug, Clone)]
pub struct ConfirmTarget {
    pub module_idx: usize,
    pub module_name: String,
    /// Human-readable plan age ("2m ago") or None if no prior plan.
    pub plan_age: Option<String>,
    /// For Apply: the plan task whose cached plan the dialog shows. Confirming
    /// applies that plan or nothing (see `App::confirm_execute`).
    pub plan_task: Option<usize>,
    /// For Apply: `-target=` addresses of the cached plan (empty = full plan).
    pub plan_targets: Vec<String>,
    /// For Apply: what the cached plan would change, if it said.
    pub plan_changes: Option<ResourceCounts>,
    /// For Apply: the module's files are not those the cached plan was made
    /// from. Only a warning; the plan still applies.
    pub files_changed: bool,
    /// For ForceUnlock: the lock to remove.
    pub lock: Option<LockInfo>,
}

/// Which destructive operation is waiting for confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmKind {
    Apply,
    Destroy,
    InitUpgrade,
    ForceUnlock,
}

impl ConfirmKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Apply => "APPLY",
            Self::Destroy => "DESTROY",
            Self::InitUpgrade => "INIT -UPGRADE",
            Self::ForceUnlock => "FORCE UNLOCK",
        }
    }
}

/// A destructive command staged for user confirmation.
#[derive(Debug, Clone)]
pub struct PendingConfirm {
    pub kind: ConfirmKind,
    pub targets: Vec<ConfirmTarget>,
    /// For ForceUnlock: how many of the modules asked for are not in
    /// `targets`, because rug knows of no lock on them.
    pub without_lock: usize,
    /// The same, because `force-unlock` can't remove their lock
    /// (`App::held_lock`).
    pub held_locks: usize,
    /// This dialog replaced one whose cached plans changed while it was up.
    pub plans_changed: bool,
    /// The `rug ctl` request this dialog answers; `None` if a key staged it.
    pub request: Option<usize>,
}

/// A destructive command asked for through `rug ctl`. It runs only once the
/// user opens it and presses `y`, and then exactly as it was asked: unlike a
/// dialog of the user's own, it is never put up again with a newer plan.
#[derive(Debug, Clone)]
pub struct Request {
    /// Shown as `r3`. Counts up from 1 for as long as rug runs.
    pub id: usize,
    pub kind: ConfirmKind,
    pub targets: Vec<RequestTarget>,
    pub state: RequestState,
}

/// One module of a `Request`, by path: the module list can be refreshed
/// before the user gets to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestTarget {
    pub path: PathBuf,
    pub name: String,
    /// For Apply: the plan to apply, by the id of the task that made it.
    pub plan_task: Option<usize>,
    /// For ForceUnlock: the lock to remove.
    pub lock_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestState {
    /// Waiting for the user.
    Open,
    /// The user pressed `y`; these are the tasks that started.
    Approved(Vec<usize>),
    /// The user pressed `n`.
    Declined,
    /// Over without an answer.
    Ended(RequestEnd),
}

/// Why a request ended without the user answering it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestEnd {
    /// This module's cached plan is not the requested one any more.
    PlanChanged(String),
    /// This module's lock is gone, or is another one.
    LockChanged(String),
    /// This module is not in the list any more.
    ModuleGone(String),
    /// Taken back through `rug ctl cancel`.
    Withdrawn,
    /// The user reset the session.
    Reset,
    /// rug is closing.
    Quit,
}

/// What a refresh did to the module list, by display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleChanges {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// Why a refresh left the module list as it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshError {
    /// Discovery failed, and how.
    Discovery(String),
    /// This module is gone from disk, but the user has a confirm dialog or the
    /// state explorer open on it. Taking either away under their hands could
    /// send their next key somewhere else.
    InUse(String),
}

/// A single overlay modal. At most one is active at a time.
pub enum Modal {
    /// The first row shown, when they don't all fit.
    Help(usize),
    Confirm(PendingConfirm),
    /// This request ended just as the user turned to it. Says so, because
    /// otherwise their `o` or `y` would seem to have done nothing.
    RequestEnded(usize),
    /// `U`, and there is no lock to remove on any of the modules. Says so,
    /// because otherwise the key would seem to have done nothing.
    NoLock {
        /// By display name.
        modules: Vec<String>,
        /// Whether a module's last task failed on a local lock, which no
        /// process holds any more.
        local_gone: bool,
    },
    /// `U`, and nothing but the end of the processes that hold the locks can
    /// remove them.
    HeldLock {
        /// By display name.
        held: Vec<(String, HeldLock)>,
        /// How many of the modules asked for have no known lock.
        without_lock: usize,
    },
    /// Task IDs staged to be interrupted. Always non-empty.
    CancelTasks(Vec<usize>),
    /// Task IDs that ignored their interrupt so far, staged for SIGKILL.
    /// Always non-empty.
    KillTasks(Vec<usize>),
    ClearTasks,
    Reset,
    /// Leaving with tasks still active. Two stages, told apart by
    /// `TaskEngine::is_shutting_down`: first a confirmation, then (once the
    /// tasks have been interrupted) a wait for them to stop.
    Quit,
}

/// How long a shutdown started by a signal waits for interrupted tasks to
/// exit by themselves before SIGKILLing them. A signal means nobody may be
/// watching — a SIGHUP means the terminal is gone — so, unlike a quit from
/// the keyboard, the wait has to end without anyone pressing a key.
pub const SIGNAL_GRACE: Duration = Duration::from_secs(30);

/// How long after that SIGKILL rug keeps waiting for the tasks to be reaped
/// before it exits regardless.
pub const KILL_GRACE: Duration = Duration::from_secs(5);

/// Detail view for a single resource instance — the drill-down from the list.
pub struct ResourceDetail {
    /// Address displayed in the sub-title.
    pub address: String,
    /// The raw instance, kept so `lines` can be rebuilt when the mask toggles.
    instance: crate::state::StateResource,
    /// Pre-formatted lines of the instance JSON body, masked unless
    /// `revealed`. The only copy of the body the UI sees, so nothing can
    /// render or copy an unmasked value without going through the toggle.
    pub lines: Vec<String>,
    /// Number of lines scrolled from the top.
    pub scroll: usize,
    /// Sensitive values are shown in clear. Always starts `false`: reveal
    /// lives and dies with this one detail view.
    pub revealed: bool,
    /// How many values the mask hides (0 ⇒ nothing to toggle).
    pub sensitive_count: usize,
}

impl ResourceDetail {
    pub fn new(resource: crate::state::StateResource) -> Self {
        let mut detail = ResourceDetail {
            address: resource.address.clone(),
            instance: resource,
            lines: Vec::new(),
            scroll: 0,
            revealed: false,
            sensitive_count: 0,
        };
        detail.rebuild_lines();
        detail
    }

    fn rebuild_lines(&mut self) {
        let (masked, count) = self.instance.masked_instance();
        self.sensitive_count = count;
        let body = if self.revealed {
            &self.instance.instance
        } else {
            &masked
        };
        let json = serde_json::to_string_pretty(body).unwrap_or_else(|_| "{}".to_string());
        self.lines = json.lines().map(|l| l.to_string()).collect();
        // Masking collapses objects to one line, so the body length changes.
        self.scroll = self.scroll.min(self.lines.len().saturating_sub(1));
    }

    /// Show or hide sensitive values. A no-op when there are none.
    pub fn toggle_reveal(&mut self) {
        if self.sensitive_count == 0 {
            return;
        }
        self.revealed = !self.revealed;
        self.rebuild_lines();
    }
}

/// Which state-explorer operation is being confirmed / run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplorerOpKind {
    Taint,
    StateRm,
    /// Targeted destroy: single command with all -target flags, not sequential.
    TargetedDestroy,
    /// Targeted apply: single `apply -auto-approve` with all -target flags.
    TargetedApply,
}

impl ExplorerOpKind {
    /// Terraform sub-command to pass to runner.
    pub fn command(self) -> &'static str {
        match self {
            Self::Taint => "taint",
            Self::StateRm => "state",
            Self::TargetedDestroy => "destroy",
            Self::TargetedApply => "apply",
        }
    }

    /// Extra args before the resource address (sequential ops only).
    pub fn pre_args(self) -> &'static [&'static str] {
        match self {
            Self::Taint => &[],
            Self::StateRm => &["rm"],
            Self::TargetedDestroy => &[],
            Self::TargetedApply => &[],
        }
    }

    /// Whether it runs one address at a time, or as a single command.
    pub fn is_sequential(self) -> bool {
        matches!(self, Self::Taint | Self::StateRm)
    }

    pub fn confirm_title(self) -> &'static str {
        match self {
            Self::Taint => " Confirm Taint ",
            Self::StateRm => " Confirm Remove from State ",
            Self::TargetedDestroy => " ⚠  Confirm Targeted Destroy ",
            Self::TargetedApply => " ⚠  Confirm Targeted Apply ",
        }
    }

    pub fn confirm_verb(self) -> &'static str {
        match self {
            Self::Taint => "Taint",
            Self::StateRm => "Remove from state",
            Self::TargetedDestroy => "DESTROY (targeted)",
            Self::TargetedApply => "APPLY (targeted)",
        }
    }

    pub fn progress_title(self) -> &'static str {
        match self {
            Self::Taint => " Taint Progress ",
            Self::StateRm => " State Remove Progress ",
            Self::TargetedDestroy => " Targeted Destroy ",
            Self::TargetedApply => " Targeted Apply ",
        }
    }

    pub fn result_title(self, all_ok: bool) -> &'static str {
        match (self, all_ok) {
            (Self::Taint, true) => " Taint Complete ",
            (Self::Taint, false) => " Taint — Not All Done ",
            (Self::StateRm, true) => " State Remove Complete ",
            (Self::StateRm, false) => " State Remove — Not All Done ",
            (Self::TargetedDestroy, true) => " Targeted Destroy Complete ",
            (Self::TargetedDestroy, false) => " Targeted Destroy Failed ",
            (Self::TargetedApply, true) => " Targeted Apply Complete ",
            (Self::TargetedApply, false) => " Targeted Apply Failed ",
        }
    }
}

/// An explorer operation in progress (sequential, one address at a time).
pub struct PendingOp {
    pub kind: ExplorerOpKind,
    /// Remaining addresses (front = next).
    pub queue: Vec<String>,
    /// The task that is running or waiting for its turn, and its address.
    pub running: (usize, String),
    /// Finished addresses, in the order they ran.
    pub done: Vec<(String, OpOutcome)>,
    /// The user asked to start nothing more.
    pub stopped: bool,
}

impl PendingOp {
    /// Whether closing the explorer now loses nothing: no address is waiting to
    /// be started from here, and no outcome is known only here. The task itself
    /// is on the Run board. Once stopped, the box has shown what is not done.
    pub fn can_leave(&self) -> bool {
        self.stopped || (self.queue.is_empty() && self.done.is_empty())
    }
}

/// How an explorer operation went for one address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpOutcome {
    Done,
    /// With the error, if the command printed one. Kept here because the Run
    /// board shows one earlier failure of a module at most.
    Failed(Option<String>),
    /// Never started, because the operation was stopped before.
    NotDone,
}

/// Result of a completed explorer operation, shown until dismissed.
pub struct OpResult {
    pub kind: ExplorerOpKind,
    pub entries: Vec<(String, OpOutcome)>,
}

/// Heights of each scrollable region, updated every draw pass.
/// Used to compute page-up/page-down scroll amounts and mouse hit-testing.
#[derive(Debug, Default, Clone, Copy)]
pub struct ViewportHeights {
    /// Select list height (for page navigation).
    pub list: u16,
    /// Run output pane height (for page navigation).
    pub output: u16,
    /// State explorer window height (for page navigation). How many rows that
    /// shows depends on the view: see `ui::explorer_page`.
    pub explorer: u16,
    /// Run board list height (for page navigation).
    pub board: u16,
    /// Rows of the help overlay (for page navigation).
    pub help: usize,
    /// How far the help overlay can scroll: 0 when all of it is on screen.
    pub help_max: usize,
    /// Select list area top row (mouse hit-testing).
    pub list_top: u16,
    /// Select list scroll offset from the last render (mouse hit-testing).
    pub list_offset: u16,
    /// Run board list area top row (mouse hit-testing).
    pub board_top: u16,
    /// Run board list scroll offset from the last render (mouse hit-testing).
    pub board_offset: u16,
    /// Run output area top row; `u16::MAX` when no output pane is shown (H4).
    pub output_top: u16,
    /// Run output area left column (mouse hit-testing).
    pub output_left: u16,
    /// Run output area width in columns (wrap math, mouse hit-testing).
    pub output_width: u16,
}

/// One rendered row of the state explorer's grouped list: either a selectable
/// module header, or a resource line (indented when it belongs to a group).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplorerRow {
    ModuleHeader {
        prefix: String,
        count: usize,
    },
    /// `res_idx` is the UNFILTERED index into `StateContent::Resources`.
    Resource {
        res_idx: usize,
        indent: bool,
    },
}

/// Build the grouped explorer row list from `resources` under `filter`.
///
/// Root resources (no module prefix) come first in original order, then one
/// group per distinct module prefix (sorted lexicographically) with its
/// members in original order. A group header is emitted only when at least one
/// member survives the (case-insensitive substring) filter; `count` is the
/// number of surviving members.
pub fn build_explorer_rows(
    resources: &[crate::state::StateResource],
    filter: &str,
) -> Vec<ExplorerRow> {
    let filter_lower = filter.to_lowercase();
    let matches = |addr: &str| filter.is_empty() || addr.to_lowercase().contains(&filter_lower);

    // One pass: root resources go straight to `rows` in original order, module
    // members are collected per prefix, which the map keeps sorted. This runs
    // on every frame and keypress, so it must stay linear in the resources.
    let mut rows = Vec::new();
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, r) in resources.iter().enumerate() {
        if !matches(&r.address) {
            continue;
        }
        match crate::state::module_prefix(&r.address) {
            Some(prefix) => groups.entry(prefix).or_default().push(idx),
            None => rows.push(ExplorerRow::Resource {
                res_idx: idx,
                indent: false,
            }),
        }
    }

    for (prefix, members) in groups {
        rows.push(ExplorerRow::ModuleHeader {
            prefix,
            count: members.len(),
        });
        rows.extend(members.into_iter().map(|res_idx| ExplorerRow::Resource {
            res_idx,
            indent: true,
        }));
    }

    rows
}

/// State shown in the state-explorer for a single module.
pub struct StateExplorer {
    pub module_idx: usize,
    pub module_name: String,
    pub content: StateContent,
    /// Index into the grouped row list (`rows()`) that is currently highlighted.
    pub selected: usize,
    /// Current filter string (case-insensitive substring match against addresses).
    pub filter: String,
    /// Whether the filter input is actively receiving keystrokes.
    pub filter_active: bool,
    /// When `Some`, the view shows resource detail instead of the resource list.
    pub detail_view: Option<ResourceDetail>,
    /// Unfiltered resource indices that are multi-selected.
    pub multi_select: Vec<usize>,
    /// Whole module prefixes that are selected (targets the module as a unit).
    pub module_select: Vec<String>,
    /// When `Some`, a confirmation dialog is shown for the given operation.
    pub op_confirm: Option<ExplorerOpKind>,
    /// Addresses staged for the pending confirmation.
    pub op_targets: Vec<String>,
    /// Operation currently in progress.
    pub pending_op: Option<PendingOp>,
    /// Result of the last operation (dismissed on any keypress).
    pub op_result: Option<OpResult>,
    /// Set briefly after a targeted plan is queued; dismissed on any keypress.
    pub plan_queued_notice: bool,
    /// Receiver for an in-flight background state load, if one is running.
    /// `content` is `Loading` for as long as this is `Some`.
    pub load_rx: Option<tokio::sync::oneshot::Receiver<StateContent>>,
}

impl StateExplorer {
    /// Resources in the current content, if any were successfully loaded.
    pub fn resources(&self) -> Option<&[crate::state::StateResource]> {
        match &self.content {
            StateContent::Resources(r) => Some(r),
            _ => None,
        }
    }

    /// The grouped row list under the current filter (empty unless resources
    /// are loaded).
    pub fn rows(&self) -> Vec<ExplorerRow> {
        match self.resources() {
            Some(resources) => build_explorer_rows(resources, &self.filter),
            None => Vec::new(),
        }
    }

    /// Number of rows currently visible (headers included).
    pub fn row_count(&self) -> usize {
        self.rows().len()
    }

    /// The currently highlighted row, if any.
    pub fn selected_row(&self) -> Option<ExplorerRow> {
        self.rows().into_iter().nth(self.selected)
    }

    /// Addresses an operation should target (`-target=` / `state rm` accept
    /// module addresses too). If anything is selected: the deduped selected
    /// module prefixes (a prefix covered by another selected prefix is dropped),
    /// sorted, followed by every multi-selected resource address NOT already
    /// covered by a selected prefix. Otherwise: the highlighted row — a header
    /// yields its prefix, a resource its address.
    pub fn target_addresses(&self) -> Vec<String> {
        let Some(resources) = self.resources() else {
            return Vec::new();
        };
        if !self.module_select.is_empty() || !self.multi_select.is_empty() {
            let mut prefixes: Vec<String> = self
                .module_select
                .iter()
                .filter(|p| {
                    !self.module_select.iter().any(|other| {
                        other.as_str() != p.as_str() && crate::state::is_covered_by(p, other)
                    })
                })
                .cloned()
                .collect();
            prefixes.sort();
            prefixes.dedup();

            let mut out = prefixes.clone();
            for &i in &self.multi_select {
                if let Some(r) = resources.get(i) {
                    if !prefixes
                        .iter()
                        .any(|p| crate::state::is_covered_by(&r.address, p))
                    {
                        out.push(r.address.clone());
                    }
                }
            }
            out
        } else {
            match self.selected_row() {
                Some(ExplorerRow::ModuleHeader { prefix, .. }) => vec![prefix],
                Some(ExplorerRow::Resource { res_idx, .. }) => resources
                    .get(res_idx)
                    .map(|r| r.address.clone())
                    .into_iter()
                    .collect(),
                None => Vec::new(),
            }
        }
    }

    /// How many resources a module address covers, nested modules included and
    /// whatever the filter hides: what an operation on it really reaches.
    /// `None` if `addr` is not a module address.
    pub fn module_coverage(&self, addr: &str) -> Option<usize> {
        let resources = self.resources()?;
        if resources.iter().any(|r| r.address == addr) {
            return None;
        }
        let covered = resources
            .iter()
            .filter(|r| crate::state::is_covered_by(&r.address, addr))
            .count();
        (covered > 0).then_some(covered)
    }

    /// Addresses to pass to an operation of `kind`. For `Taint` (which accepts
    /// only single resource addresses) each selected module prefix is expanded
    /// into its managed member addresses, skipping data sources. For every
    /// other kind, module addresses are valid so `target_addresses()` is used
    /// verbatim.
    pub fn op_targets_for(&self, kind: ExplorerOpKind) -> Vec<String> {
        match kind {
            ExplorerOpKind::Taint => {
                let Some(resources) = self.resources() else {
                    return Vec::new();
                };
                let mut out = Vec::new();
                for addr in self.target_addresses() {
                    // A module prefix is never itself a full resource address.
                    if resources.iter().any(|r| r.address == addr) {
                        out.push(addr);
                    } else {
                        for r in resources {
                            if crate::state::is_covered_by(&r.address, &addr)
                                && !crate::state::is_data_address(&r.address)
                            {
                                out.push(r.address.clone());
                            }
                        }
                    }
                }
                out
            }
            _ => self.target_addresses(),
        }
    }
}

/// TUI application state: module selection, UI modes, and a TaskEngine.
pub struct App {
    pub config: Config,
    /// Root directory used for module discovery (re-used on refresh).
    pub root: PathBuf,
    /// Which top-level screen is showing.
    pub screen: Screen,
    pub modules: Vec<Module>,
    /// How many library modules the last refresh found; `modules` has none.
    pub library_modules: usize,
    pub selected_module: usize,
    /// Modules currently multi-selected (indices into `modules`).
    pub multi_select: Vec<usize>,
    /// Visible-list position of the last Space press; used as the anchor for
    /// Ctrl+Space range selection.
    pub multi_select_anchor: Option<usize>,
    /// Spinner frame counter, incremented each drain_events call (~10 Hz).
    /// Used by the UI to animate the Cancelling status indicator.
    pub spinner_tick: u8,
    /// Filter string for the module list.
    pub filter: String,
    pub filter_active: bool,
    /// Maximum directory depth to show (None = unlimited). Controlled by `[`/`]`.
    pub max_depth: Option<usize>,
    /// The single active overlay modal, if any. Mutually exclusive by construction.
    pub modal: Option<Modal>,
    /// Heights/positions of scrollable regions from the last render pass
    /// (page up/down amounts and mouse hit-testing).
    pub viewport: ViewportHeights,
    /// Task execution engine: task list, plan cache, run/queue bookkeeping.
    pub engine: TaskEngine,
    /// State explorer popup, open when `Some`.
    pub state_explorer: Option<StateExplorer>,
    /// Active Run session. Invariant: `screen == Run` ⇒ `session.is_some()`.
    pub session: Option<RunSession>,
    /// Display-row layout cache for the Run output pane, kept in sync with
    /// the display task/geometry every render pass (`sync_output_layout`).
    pub output_layout: OutputLayout,
    /// When a shutdown started by a signal gives up on graceful exits and
    /// SIGKILLs what is left (`shutdown_tick`). `None` for a quit from the
    /// keyboard: the user is there to escalate.
    pub shutdown_deadline: Option<Instant>,
    /// Whether `rug ctl` can reach this rug; shown in the help overlay.
    pub control_status: ControlStatus,
    /// When the user last pressed a key, clicked or pasted. `rug ctl show`
    /// leaves the screen alone for `VIEW_QUIET` after that.
    pub last_input: Option<Instant>,
    /// What `rug ctl` has asked the user to approve, oldest first. Answered
    /// ones stay, so a client that comes back later still gets its answer.
    pub requests: Vec<Request>,
}

impl App {
    pub fn new(config: Config, root: PathBuf, modules: Vec<Module>) -> Self {
        let parallelism = config.parallelism;
        let engine = TaskEngine::new(config.binary.clone(), parallelism);
        Self {
            config,
            root,
            screen: Screen::Select,
            modules,
            library_modules: 0,
            selected_module: 0,
            multi_select: Vec::new(),
            multi_select_anchor: None,
            spinner_tick: 0,
            filter: String::new(),
            filter_active: false,
            max_depth: None,
            modal: None,
            viewport: ViewportHeights::default(),
            engine,
            state_explorer: None,
            session: None,
            output_layout: OutputLayout::default(),
            shutdown_deadline: None,
            control_status: ControlStatus::Off("not started".to_string()),
            last_input: None,
            requests: Vec::new(),
        }
    }

    // ── Module navigation ────────────────────────────────────────────────────

    /// Indices of modules visible after applying the current filter and depth limit.
    pub fn visible_module_indices(&self) -> Vec<usize> {
        let filter = self.filter.to_lowercase();
        self.modules
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                (filter.is_empty() || m.display_name.to_lowercase().contains(&filter))
                    && self.max_depth.is_none_or(|d| module_depth(m) <= d)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Deepest depth level present across all modules.
    fn max_module_depth(&self) -> usize {
        self.modules.iter().map(module_depth).max().unwrap_or(1)
    }

    pub fn decrease_depth(&mut self) {
        let current = self.max_depth.unwrap_or_else(|| self.max_module_depth());
        self.max_depth = Some(current.saturating_sub(1).max(1));
        self.clamp_module_selection();
    }

    /// A narrower filter or depth limit can remove the cursor's row.
    pub fn clamp_module_selection(&mut self) {
        let last = self.visible_module_indices().len().saturating_sub(1);
        self.selected_module = self.selected_module.min(last);
    }

    pub fn increase_depth(&mut self) {
        if let Some(n) = self.max_depth {
            if n + 1 >= self.max_module_depth() {
                self.max_depth = None; // back to unlimited
            } else {
                self.max_depth = Some(n + 1);
            }
        }
        // already unlimited — nothing to do
    }

    /// Set the module cursor to an absolute position in the visible list
    /// (mouse click). No-op if out of range.
    pub fn set_module_cursor(&mut self, pos: usize) {
        if pos < self.visible_module_indices().len() {
            self.selected_module = pos;
        }
    }

    /// Returns true if the selection actually moved.
    pub fn move_module_selection(&mut self, delta: i32) -> bool {
        let count = self.visible_module_indices().len();
        if count == 0 {
            return false;
        }
        let new = (self.selected_module as i32 + delta).clamp(0, count as i32 - 1) as usize;
        let changed = new != self.selected_module;
        self.selected_module = new;
        changed
    }

    pub fn toggle_multi_select(&mut self) {
        let visible = self.visible_module_indices();
        let Some(&real_idx) = visible.get(self.selected_module) else {
            return;
        };
        if let Some(pos) = self.multi_select.iter().position(|&i| i == real_idx) {
            self.multi_select.remove(pos);
        } else {
            self.multi_select.push(real_idx);
        }
        self.multi_select_anchor = Some(self.selected_module);
    }

    /// Add all visible modules between the last Space anchor and the cursor to
    /// the selection (Ctrl+Space range-select). Falls back to a plain toggle if
    /// there is no anchor yet.
    pub fn range_select(&mut self) {
        let Some(anchor) = self.multi_select_anchor else {
            self.toggle_multi_select();
            return;
        };
        let visible = self.visible_module_indices();
        let current = self.selected_module;
        let lo = anchor.min(current);
        let hi = (anchor.max(current)).min(visible.len().saturating_sub(1));
        // The anchor outlives filter/depth changes, so the range can fall
        // outside what is visible now (or the list can be empty).
        let Some(range) = visible.get(lo..=hi) else {
            return;
        };
        for &real_idx in range {
            if !self.multi_select.contains(&real_idx) {
                self.multi_select.push(real_idx);
            }
        }
        self.multi_select_anchor = Some(current);
    }

    /// Re-run module discovery against the original root directory and update
    /// the module list. `rug ctl refresh` can do this at any moment, so
    /// whatever the user has marked or open stays on the modules it was on. On
    /// an error the old list stays.
    pub fn refresh_modules(&mut self) -> Result<ModuleChanges, RefreshError> {
        let found = discovery::discover(&self.root, &self.config)
            .map_err(|e| RefreshError::Discovery(format!("{e:#}")))?;
        let (roots, libraries): (Vec<_>, Vec<_>) =
            found.modules.into_iter().partition(|m| m.is_root());
        let changes = self.replace_modules(roots)?;
        self.library_modules = libraries.len();
        Ok(changes)
    }

    /// Swap in a new module list, moving every index into the old one by path.
    fn replace_modules(&mut self, new: Vec<Module>) -> Result<ModuleChanges, RefreshError> {
        let index: HashMap<&Path, usize> = new
            .iter()
            .enumerate()
            .map(|(i, m)| (m.path.as_path(), i))
            .collect();
        // Where each module of the old list is in the new one.
        let moved: Vec<Option<usize>> = self
            .modules
            .iter()
            .map(|m| index.get(m.path.as_path()).copied())
            .collect();
        let new_idx = |old: usize| moved.get(old).copied().flatten();

        for old in self.overlay_modules() {
            if new_idx(old).is_none() {
                let name = self.modules.get(old).map(|m| m.display_name.clone());
                return Err(RefreshError::InUse(name.unwrap_or_default()));
            }
        }

        let kept: HashSet<usize> = moved.iter().flatten().copied().collect();
        let added = new.iter().enumerate().filter(|(i, _)| !kept.contains(i));
        let gone = self
            .modules
            .iter()
            .zip(&moved)
            .filter(|(_, to)| to.is_none());
        let changes = ModuleChanges {
            added: added.map(|(_, m)| m.display_name.clone()).collect(),
            removed: gone.map(|(m, _)| m.display_name.clone()).collect(),
        };

        // The cursor and the anchor are positions in the visible list.
        let visible = self.visible_module_indices();
        let at = |pos: usize| visible.get(pos).and_then(|&old| new_idx(old));
        let cursor = at(self.selected_module);
        let anchor = self.multi_select_anchor.and_then(at);

        self.modules = new;
        self.multi_select = self
            .multi_select
            .iter()
            .filter_map(|&old| new_idx(old))
            .collect();
        let visible = self.visible_module_indices();
        let position = |idx: Option<usize>| visible.iter().position(|&i| Some(i) == idx);
        if let Some(pos) = position(cursor) {
            self.selected_module = pos;
        }
        self.multi_select_anchor = position(anchor);
        self.clamp_module_selection();

        if let Some(Modal::Confirm(confirm)) = &mut self.modal {
            for target in &mut confirm.targets {
                target.module_idx = new_idx(target.module_idx).unwrap_or(target.module_idx);
            }
        }
        if let Some(explorer) = &mut self.state_explorer {
            explorer.module_idx = new_idx(explorer.module_idx).unwrap_or(explorer.module_idx);
        }
        self.remap_session();
        Ok(changes)
    }

    /// The modules that an open confirm dialog or state explorer acts on.
    fn overlay_modules(&self) -> Vec<usize> {
        let mut modules = Vec::new();
        if let Some(Modal::Confirm(confirm)) = &self.modal {
            modules.extend(confirm.targets.iter().map(|t| t.module_idx));
        }
        modules.extend(self.state_explorer.as_ref().map(|e| e.module_idx));
        modules
    }

    /// `*` key: select every visible module, or clear them all if they are
    /// already all selected. Only touches visible modules; hidden selections
    /// (under a filter) are preserved when selecting all.
    pub fn toggle_select_all_visible(&mut self) {
        let visible = self.visible_module_indices();
        if visible.is_empty() {
            return;
        }
        let all_selected = visible.iter().all(|i| self.multi_select.contains(i));
        if all_selected {
            self.multi_select.retain(|i| !visible.contains(i));
        } else {
            for i in visible {
                if !self.multi_select.contains(&i) {
                    self.multi_select.push(i);
                }
            }
        }
    }

    /// Spinner frame + command for the task running in `path`, if any. Used
    /// to draw a running indicator next to a module.
    pub fn module_activity(&self, path: &Path) -> Option<(&'static str, String)> {
        let task = self.engine.module_task(path, 0);
        let task = task.filter(|t| !t.status.is_terminal())?;
        let frame = crate::ui::theme::spinner(self.spinner_tick);
        Some((frame, task.command.clone()))
    }

    /// Resource counts of the plan currently cached for `path`, if it printed a
    /// summary. From the cache entry, as the task's row can be cleared first.
    pub fn ready_plan_counts(&self, path: &Path) -> Option<&ResourceCounts> {
        self.engine.plan_cache.get(path)?.changes.as_ref()
    }

    // ── Run session ──────────────────────────────────────────────────────────

    /// Enter the Run screen for the current Select targets. Resumes an existing
    /// session if the target set matches it exactly; otherwise starts a fresh
    /// session (old tasks keep running in the engine). No-op if no targets.
    pub fn enter_run(&mut self) {
        let mut targets = self.target_indices();
        if targets.is_empty() {
            return;
        }
        targets.sort_unstable();
        targets.dedup();

        let target_paths: HashSet<PathBuf> = targets
            .iter()
            .map(|&i| self.modules[i].path.clone())
            .collect();

        // Guest rows are not the user's picks, so they neither stop a resume
        // nor need picking to get one; a resumed session keeps them.
        let same = self
            .session
            .as_ref()
            .map(|s| {
                let session_paths: HashSet<PathBuf> = s
                    .modules
                    .iter()
                    .filter(|m| !m.guest)
                    .map(|m| m.path.clone())
                    .collect();
                session_paths == target_paths
            })
            .unwrap_or(false);

        if same {
            self.screen = Screen::Run;
            return;
        }

        let modules: Vec<SessionModule> = targets
            .iter()
            .map(|&i| SessionModule {
                module_idx: i,
                path: self.modules[i].path.clone(),
                name: self.modules[i].display_name.clone(),
                guest: false,
            })
            .collect();

        self.start_session(modules);
        self.screen = Screen::Run;
    }

    /// Replace the session with a new one. What is running in its modules goes
    /// on their rows, and stays there when it is done.
    fn start_session(&mut self, modules: Vec<SessionModule>) {
        let mut session = RunSession::new(modules);
        session.opened_at_task = self.engine.next_task_id();
        for module in &session.modules {
            if let Some(id) = self.running_task_id(&module.path) {
                session.first_task.insert(module.path.clone(), id);
            }
        }
        self.session = Some(session);
    }

    fn running_task_id(&self, path: &Path) -> Option<usize> {
        let task = self.engine.module_task(path, 0);
        task.filter(|t| !t.status.is_terminal()).map(|t| t.id)
    }

    /// Raw `app.modules` indices the next Run action should target: the board
    /// multi-selected subset if non-empty, else every session module that is
    /// not a guest row.
    pub fn run_scope_indices(&self) -> Vec<usize> {
        let Some(s) = &self.session else {
            return Vec::new();
        };
        if s.selected.is_empty() {
            let own = s.modules.iter().filter(|m| !m.guest);
            own.map(|m| m.module_idx).collect()
        } else {
            s.selected
                .iter()
                .filter_map(|&i| s.modules.get(i))
                .map(|m| m.module_idx)
                .collect()
        }
    }

    /// What `C` acts on: the same, except that on a guest row with nothing
    /// marked it is that row alone. The scope passes a guest row by, so `C`
    /// would offer to stop every task but the one under the cursor.
    pub fn run_cancel_indices(&self) -> Vec<usize> {
        let unmarked = self.session.as_ref().filter(|s| s.selected.is_empty());
        let row = unmarked.and_then(|s| s.modules.get(s.cursor));
        match row.filter(|m| m.guest) {
            Some(guest) => vec![guest.module_idx],
            None => self.run_scope_indices(),
        }
    }

    /// Raw `app.modules` index of the highlighted board row.
    pub fn run_highlight_index(&self) -> Option<usize> {
        let s = self.session.as_ref()?;
        s.modules.get(s.cursor).map(|m| m.module_idx)
    }

    /// Path of the highlighted board module, if any.
    pub fn run_cursor_path(&self) -> Option<PathBuf> {
        let s = self.session.as_ref()?;
        s.modules.get(s.cursor).map(|m| m.path.clone())
    }

    /// The task shown for `path` on the Run board, plus whether it is a
    /// background task from a previous session (the `·prev` tag). The running
    /// task goes before one queued behind it (`TaskEngine::module_task`).
    pub fn display_task_for(&self, path: &Path) -> Option<(&Task, bool)> {
        display_task(&self.engine, self.session.as_ref(), path)
    }

    /// The task that failed in `path` before the one its row shows, while that
    /// is still worth knowing: the same command has not finished there since
    /// (`TaskEngine::failure_before`), and the user has not started anything
    /// there after seeing it (`record_session_tasks`).
    pub fn earlier_failure(&self, path: &Path) -> Option<&Task> {
        earlier_failure(&self.engine, self.session.as_ref()?, path)
    }

    /// The task whose output the pane shows: the highlighted module's display
    /// task, or its earlier failure if the user turned to that.
    pub fn run_output_task(&self) -> Option<&Task> {
        output_task(&self.engine, self.session.as_ref())
    }

    /// Turn the output pane to the highlighted module's earlier failure, or
    /// back. No-op if it has none.
    pub fn run_toggle_failed_output(&mut self) {
        let path = self.run_cursor_path();
        let failed = path.and_then(|p| self.earlier_failure(&p)).map(|t| t.id);
        let Some(s) = self.session.as_mut().filter(|_| failed.is_some()) else {
            return;
        };
        s.failed_output = failed.filter(|_| s.failed_output != failed);
        s.output_scroll = 0;
        s.output_pin = None;
        s.selection = None;
        s.pending_sel = None;
    }

    /// Output lines of `run_output_task`.
    pub fn run_output_lines(&self) -> &[String] {
        self.run_output_task()
            .map(|t| t.output_lines.as_slice())
            .unwrap_or_default()
    }

    /// Id of the task whose output `run_output_lines` returns, if any.
    pub fn run_display_task_id(&self) -> Option<usize> {
        self.run_output_task().map(|t| t.id)
    }

    /// Bring `self.output_layout` up to date with the output of
    /// `run_output_task` at the given pane geometry.
    ///
    /// Routed through the free `output_task` helper (rather than
    /// `self.run_output_task`) because `lines` borrows `self.engine` while
    /// `self.output_layout` needs a simultaneous `&mut` borrow; destructuring
    /// `self` here lets the borrow checker see the two fields as disjoint.
    pub fn sync_output_layout(&mut self, width: u16, wrap: bool) {
        let App {
            engine,
            session,
            output_layout,
            ..
        } = self;
        let shown = output_task(engine, session.as_ref());
        let task_id = shown.map(|t| t.id);
        let lines: &[String] = shown.map(|t| t.output_lines.as_slice()).unwrap_or(&[]);
        output_layout.sync(task_id, lines, width, wrap);

        // A selection anchored to a display task that's no longer showing
        // (cursor moved to a different module, or the module's display task
        // changed) is no longer meaningful — drop it.
        if let Some(s) = session.as_mut() {
            if s.selection.is_some_and(|sel| sel.task != task_id) {
                s.selection = None;
            }
            if s.pending_sel.is_some_and(|p| p.task != task_id) {
                s.pending_sel = None;
            }
            // A new task's output is followed, not held at the old one's place,
            // and so is any output once the selection that held it is gone.
            let selecting = s.selection.is_some() || s.pending_sel.is_some();
            let stale = |p: OutputPin| p.task != task_id || (p.selecting && !selecting);
            if s.output_pin.is_some_and(stale) {
                s.output_pin = None;
                s.output_scroll = 0;
            }
            if let Some(search) = s.search.as_mut() {
                search.sync(task_id, lines);
            }
        }
    }

    /// `sync_output_layout` at the geometry of the last draw, for a key that
    /// needs output or a cursor move the pane hasn't drawn yet.
    pub fn resync_output(&mut self) {
        let (width, wrap) = self.output_layout.geometry();
        self.sync_output_layout(width, wrap);
    }

    /// Move the board cursor by `delta`, resetting output scroll on a change.
    /// Returns true if the cursor moved.
    pub fn run_move_cursor(&mut self, delta: i32) -> bool {
        let Some(s) = self.session.as_mut() else {
            return false;
        };
        let count = s.modules.len();
        if count == 0 {
            return false;
        }
        let new = (s.cursor as i32 + delta).clamp(0, count as i32 - 1) as usize;
        let changed = new != s.cursor;
        s.cursor = new;
        if changed {
            s.failed_output = None;
            s.output_scroll = 0;
            s.output_pin = None;
            s.selection = None;
            s.pending_sel = None;
        }
        changed
    }

    /// Set the board cursor to an absolute index (mouse click), resetting the
    /// output scroll on a change. Returns true if the cursor moved.
    pub fn run_set_cursor(&mut self, pos: usize) -> bool {
        let Some(s) = self.session.as_mut() else {
            return false;
        };
        if pos >= s.modules.len() {
            return false;
        }
        let changed = pos != s.cursor;
        s.cursor = pos;
        if changed {
            s.failed_output = None;
            s.output_scroll = 0;
            s.output_pin = None;
            s.selection = None;
            s.pending_sel = None;
        }
        changed
    }

    /// Board positions of the rows whose display task failed, or that have an
    /// earlier failure.
    pub fn run_failed_rows(&self) -> Vec<usize> {
        let modules = self.session.iter().flat_map(|s| s.modules.iter());
        let failed = modules.enumerate().filter(|(_, m)| {
            self.display_task_for(&m.path)
                .is_some_and(|(t, _)| t.status == TaskStatus::Failed)
                || self.earlier_failure(&m.path).is_some()
        });
        failed.map(|(pos, _)| pos).collect()
    }

    /// Move the board cursor to the next failed row, or the previous one if
    /// `back`, around the ends. Stays put if no other row failed.
    pub fn run_move_to_failed(&mut self, back: bool) {
        let failed = self.run_failed_rows();
        let Some(cursor) = self.session.as_ref().map(|s| s.cursor) else {
            return;
        };
        let target = if back {
            let before = failed.iter().rfind(|&&pos| pos < cursor);
            before.or(failed.last())
        } else {
            let after = failed.iter().find(|&&pos| pos > cursor);
            after.or(failed.first())
        };
        if let Some(&pos) = target {
            self.run_set_cursor(pos);
        }
    }

    /// Make the failed rows the board subset, or clear it if they already are.
    /// Leaves it alone if nothing failed.
    pub fn run_board_mark_failed(&mut self) {
        let failed = self.run_failed_rows();
        if failed.is_empty() {
            return;
        }
        if let Some(s) = self.session.as_mut() {
            let mut marked = s.selected.clone();
            marked.sort_unstable();
            s.selected = if marked == failed { Vec::new() } else { failed };
        }
    }

    /// Toggle the cursor row in/out of the board multi-select; set the anchor.
    pub fn run_board_toggle(&mut self) {
        if let Some(s) = self.session.as_mut() {
            let cur = s.cursor;
            if let Some(pos) = s.selected.iter().position(|&i| i == cur) {
                s.selected.remove(pos);
            } else {
                s.selected.push(cur);
            }
            s.select_anchor = Some(cur);
        }
    }

    /// Range-select board rows from the anchor to the cursor (inclusive).
    pub fn run_board_range(&mut self) {
        if let Some(s) = self.session.as_mut() {
            let Some(anchor) = s.select_anchor else {
                let cur = s.cursor;
                if !s.selected.contains(&cur) {
                    s.selected.push(cur);
                }
                s.select_anchor = Some(cur);
                return;
            };
            let lo = anchor.min(s.cursor);
            let hi = anchor.max(s.cursor).min(s.modules.len().saturating_sub(1));
            for i in lo..=hi {
                if !s.selected.contains(&i) {
                    s.selected.push(i);
                }
            }
            s.select_anchor = Some(s.cursor);
        }
    }

    /// Select every board row, or clear if all are already selected.
    pub fn run_board_toggle_all(&mut self) {
        if let Some(s) = self.session.as_mut() {
            if !s.modules.is_empty() && s.selected.len() == s.modules.len() {
                s.selected.clear();
            } else {
                s.selected = (0..s.modules.len()).collect();
            }
        }
    }

    /// Clear the board multi-select.
    pub fn run_board_clear(&mut self) {
        if let Some(s) = self.session.as_mut() {
            s.selected.clear();
        }
    }

    /// Stage a cancel confirmation for the active tasks of the modules in
    /// `targets` (raw indices), running and queued. No-op if there are none.
    ///
    /// Tasks already cancelling are left out as long as anything else is
    /// active, so cancelling "the rest" never kills one that is still
    /// releasing its state lock. Only when they are all that is left does the
    /// request escalate, to a dialog that says so.
    pub fn request_cancel_run_scope(&mut self, targets: &[usize]) {
        let (cancelling, active): (Vec<&Task>, Vec<&Task>) = targets
            .iter()
            .filter_map(|&i| self.modules.get(i))
            .flat_map(|m| self.engine.tasks.iter().filter(|t| t.module_path == m.path))
            .filter(|t| !t.status.is_terminal())
            .partition(|t| t.status == TaskStatus::Cancelling);
        let ids = |tasks: Vec<&Task>| tasks.iter().map(|t| t.id).collect::<Vec<_>>();

        let modal = if !active.is_empty() {
            Modal::CancelTasks(ids(active))
        } else if !cancelling.is_empty() {
            Modal::KillTasks(ids(cancelling))
        } else {
            return;
        };
        self.modal = Some(modal);
    }

    /// Scroll the help overlay by `delta` rows. Does nothing, and returns false,
    /// when all of it is on screen.
    pub fn scroll_help(&mut self, delta: isize) -> bool {
        let max = self.viewport.help_max;
        match &mut self.modal {
            Some(Modal::Help(scroll)) if max > 0 => {
                *scroll = (*scroll).min(max).saturating_add_signed(delta).min(max);
                true
            }
            _ => false,
        }
    }

    /// Scroll the Run output pane by `delta` DISPLAY rows (positive = scroll
    /// up toward older lines). Clamped to `output_layout`'s total display-row
    /// count minus the pane height recorded at the last draw
    /// (`viewport.output`). Returns true if it moved.
    pub fn run_scroll_output(&mut self, delta: i32) -> bool {
        let max = self
            .output_layout
            .total_rows()
            .saturating_sub(self.viewport.output as usize);
        let Some(s) = self.session.as_mut() else {
            return false;
        };
        let before = s.output_scroll;
        if delta < 0 {
            s.output_scroll = s.output_scroll.saturating_sub((-delta) as usize);
        } else {
            s.output_scroll = s.output_scroll.saturating_add(delta as usize).min(max);
        }
        let moved = s.output_scroll != before;
        self.pin_output(delta < 0);
        moved
    }

    /// Scroll the Run output pane all the way up (oldest content), at the
    /// pane geometry recorded at the last draw.
    pub fn run_scroll_to_top(&mut self) {
        let max = self
            .output_layout
            .total_rows()
            .saturating_sub(self.viewport.output as usize);
        if let Some(s) = self.session.as_mut() {
            s.output_scroll = max;
        }
        self.pin_output(false);
    }

    /// Scroll the Run output pane back to the tail (0 = follow tail).
    pub fn run_scroll_to_bottom(&mut self) {
        if let Some(s) = self.session.as_mut() {
            s.output_scroll = 0;
            s.output_pin = None;
        }
    }

    /// Map a mouse (column,row) to a content position in the output pane, using
    /// the geometry recorded by the last draw. `clamp`: coordinates outside the
    /// pane clamp to the nearest edge (used for drags); when false, misses
    /// return None (used for the initial press).
    pub fn output_hit_test(&self, col: u16, row: u16, clamp: bool) -> Option<SelPos> {
        let vp = self.viewport;
        if vp.output_top == u16::MAX || vp.output_width == 0 {
            return None;
        }
        let total = self.output_layout.total_rows();
        if total == 0 {
            return None;
        }
        let session = self.session.as_ref()?;

        // Same first_row math as the renderers.
        let max_scroll = total.saturating_sub(vp.output as usize);
        let scroll = session.output_scroll.min(max_scroll);
        let first_row = max_scroll - scroll;

        let bottom = vp.output_top.saturating_add(vp.output);
        let right = vp.output_left.saturating_add(vp.output_width);

        let (row, col) = if clamp {
            (
                row.clamp(vp.output_top, bottom.saturating_sub(1)),
                col.clamp(vp.output_left, right.saturating_sub(1)),
            )
        } else {
            if row < vp.output_top || row >= bottom || col < vp.output_left || col >= right {
                return None;
            }
            (row, col)
        };

        let display_row = first_row + (row - vp.output_top) as usize;
        let (line, row_in_line, cell) = if display_row >= total {
            if !clamp {
                return None;
            }
            // Past the last display row: clamp to the end of the last line
            // (char_at_cell below clamps an overflowing cell to range.end).
            let (line, row_in_line) = self.output_layout.locate(total - 1)?;
            (line, row_in_line, usize::MAX)
        } else {
            let (line, row_in_line) = self.output_layout.locate(display_row)?;
            (line, row_in_line, (col - vp.output_left) as usize)
        };

        let lines = self.run_output_lines();
        let raw = lines.get(line)?;
        let stripped = crate::util::strip_ansi(raw);
        let ranges = self.output_layout.row_ranges(line, &stripped);
        let row_range = ranges.get(row_in_line)?.clone();
        let ch = crate::ui::output_layout::char_at_cell(&stripped, row_range, cell);

        Some(SelPos { line, ch })
    }

    /// Record a press anchor on output content, anchored to the current
    /// display task (so it's discarded if the display task changes
    /// underneath it). Clears any existing selection (click-to-deselect) but
    /// creates none of its own — see `run_selection_begin_from_pending`.
    pub fn run_selection_arm(&mut self, pos: SelPos) {
        let task = self.run_display_task_id();
        if let Some(s) = self.session.as_mut() {
            s.selection = None;
            s.pending_sel = Some(PendingSel { task, pos });
            // Hold the text still under the mouse, if nothing does already.
            if s.output_pin.is_none() {
                self.pin_output(false);
            }
        }
    }

    /// Promote the pending press anchor into a real dragging selection.
    /// Consumes the pending anchor; returns false (and creates nothing) if
    /// none exists or its display task no longer matches the current one.
    pub fn run_selection_begin_from_pending(&mut self) -> bool {
        let task = self.run_display_task_id();
        let Some(s) = self.session.as_mut() else {
            return false;
        };
        let Some(p) = s.pending_sel.take() else {
            return false;
        };
        if p.task != task {
            return false;
        }
        s.selection = Some(OutputSelection {
            task,
            anchor: p.pos,
            head: p.pos,
            dragging: true,
        });
        true
    }

    /// Discard the pending press anchor, if any. Returns whether one existed.
    pub fn run_discard_pending_sel(&mut self) -> bool {
        let Some(s) = self.session.as_mut() else {
            return false;
        };
        s.pending_sel.take().is_some()
    }

    /// Extend the in-progress drag selection to `pos`. No-op unless a
    /// selection exists and is currently dragging.
    pub fn run_selection_drag(&mut self, pos: SelPos) {
        if let Some(sel) = self.session.as_mut().and_then(|s| s.selection.as_mut()) {
            if sel.dragging {
                sel.head = pos;
            }
        }
    }

    /// End the in-progress drag, leaving the selected range in place — unless
    /// the drag never moved, in which case the zero-length selection is
    /// dropped rather than left lingering to eat the next Esc.
    pub fn run_selection_end(&mut self) {
        if let Some(s) = self.session.as_mut() {
            if let Some(sel) = s.selection.as_mut() {
                sel.dragging = false;
                if sel.is_empty() {
                    s.selection = None;
                }
            }
        }
    }

    /// Clear any selection and any not-yet-promoted press anchor.
    pub fn run_clear_selection(&mut self) {
        if let Some(s) = self.session.as_mut() {
            s.selection = None;
            s.pending_sel = None;
        }
    }

    /// ANSI-stripped selected text, lines joined with '\n'. None when there is
    /// no selection, it is empty, or its task no longer matches.
    pub fn run_selected_text(&self) -> Option<String> {
        let session = self.session.as_ref()?;
        let sel = session.selection?;
        if sel.is_empty() || sel.task != self.run_display_task_id() {
            return None;
        }
        let (a, b) = sel.ordered();
        let lines = self.run_output_lines();

        if a.line == b.line {
            let stripped = crate::util::strip_ansi(lines.get(a.line)?);
            let chars: Vec<char> = stripped.chars().collect();
            let lo = a.ch.min(chars.len());
            let hi = b.ch.min(chars.len());
            return Some(chars[lo..hi].iter().collect());
        }

        let mut out = Vec::new();
        if let Some(raw) = lines.get(a.line) {
            let stripped = crate::util::strip_ansi(raw);
            let chars: Vec<char> = stripped.chars().collect();
            let lo = a.ch.min(chars.len());
            out.push(chars[lo..].iter().collect::<String>());
        }
        for line in lines.iter().take(b.line).skip(a.line + 1) {
            out.push(crate::util::strip_ansi(line));
        }
        if let Some(raw) = lines.get(b.line) {
            let stripped = crate::util::strip_ansi(raw);
            let chars: Vec<char> = stripped.chars().collect();
            let hi = b.ch.min(chars.len());
            out.push(chars[..hi].iter().collect::<String>());
        }

        Some(out.join("\n"))
    }

    /// ANSI-stripped full output of the highlighted task, lines joined with '\n'.
    /// None when there are no output lines.
    pub fn run_all_output_text(&self) -> Option<String> {
        let lines = self.run_output_lines();
        if lines.is_empty() {
            return None;
        }
        let stripped: Vec<String> = lines
            .iter()
            .map(|line| crate::util::strip_ansi(line))
            .collect();
        Some(stripped.join("\n"))
    }

    /// `(module_count, running_count)` for the current session, if any.
    pub fn session_indicator(&self) -> Option<(usize, usize)> {
        let s = self.session.as_ref()?;
        let n = s.modules.len();
        let running = s
            .modules
            .iter()
            .filter(|m| {
                self.engine
                    .tasks
                    .iter()
                    .any(|t| t.module_path == m.path && !t.status.is_terminal())
            })
            .count();
        Some((n, running))
    }

    /// Put tasks the user started on the rows of their modules. One that starts
    /// right away begins its row anew: the user saw how things stood there and
    /// moved on. One that has to wait says nothing about what runs before it.
    pub fn record_session_tasks(&mut self, ids: &[usize]) {
        for &id in ids {
            self.record_task(id);
            let Some(path) = self.engine.task(id).map(|t| t.module_path.clone()) else {
                continue;
            };
            let waits = self.engine.queued_task(&path).is_some_and(|t| t.id == id);
            if let Some(session) = self.session.as_mut().filter(|_| !waits) {
                session.first_task.insert(path, id);
            }
        }
    }

    /// Let a new task's row show it, once it is its turn.
    fn record_task(&mut self, id: usize) {
        if let (Some(task), Some(session)) = (self.engine.task(id), self.session.as_mut()) {
            let path = task.module_path.clone();
            session.first_task.entry(path).or_insert(id);
            // A session made for this task is made after it.
            session.opened_at_task = session.opened_at_task.min(id);
        }
    }

    /// Make an explorer-launched task first-class on the Run board: ensure the
    /// module is part of a session and record the task on its row, like any
    /// other the user starts. The user stays where they are; Tab/Enter reach it
    /// as usual.
    fn record_explorer_task(&mut self, module_idx: usize, task_id: usize) {
        self.join_session(module_idx, false);
        self.record_session_tasks(&[task_id]);
    }

    /// Put tasks started through `rug ctl` on the Run board, without
    /// switching screens. With no session, their modules become one, with
    /// normal rows. Otherwise a module the session lacks joins it as a guest
    /// row (`SessionModule::guest`).
    pub fn record_ctl_tasks(&mut self, ids: &[usize]) {
        let guest = self.session.is_some();
        for &id in ids {
            let Some(path) = self.engine.task(id).map(|t| t.module_path.clone()) else {
                continue;
            };
            if let Some(idx) = self.modules.iter().position(|m| m.path == path) {
                self.join_session(idx, guest);
                self.record_task(id);
            }
        }
    }

    /// Ensure a module is on the board. With no session one is created holding
    /// just this module, as a normal row whatever `guest` says. A module the
    /// session lacks is appended, so existing cursor and selection indices stay
    /// valid.
    fn join_session(&mut self, module_idx: usize, guest: bool) {
        let Some(module) = self.modules.get(module_idx) else {
            return;
        };
        let row = SessionModule {
            module_idx,
            path: module.path.clone(),
            name: module.display_name.clone(),
            guest,
        };
        let running = self.running_task_id(&row.path);
        let Some(session) = self.session.as_mut() else {
            self.start_session(vec![SessionModule {
                guest: false,
                ..row
            }]);
            return;
        };
        if !session.modules.iter().any(|m| m.path == row.path) {
            if let Some(id) = running {
                session.first_task.insert(row.path.clone(), id);
            }
            session.modules.push(row);
        }
    }

    /// Why `rug ctl show` must leave the screen alone right now, if it must:
    /// the user is busy with something a jump would take away from them.
    pub fn view_busy(&self, now: Instant) -> Option<&'static str> {
        let session = self.session.as_ref();
        if self
            .last_input
            .is_some_and(|at| now.saturating_duration_since(at) < VIEW_QUIET)
        {
            Some("the user pressed a key in the last two seconds")
        } else if self.modal.is_some() {
            Some("a dialog is open")
        } else if self.state_explorer.is_some() {
            Some("the state explorer is open")
        } else if self.filter_active {
            Some("the module filter is open")
        } else if self.run_search_typing() {
            Some("the output search is open")
        } else if self.screen == Screen::Run && session.is_some_and(|s| s.fullscreen) {
            Some("output is fullscreen")
        } else if session.is_some_and(|s| s.selection.is_some() || s.pending_sel.is_some()) {
            Some("output text is selected")
        } else {
            None
        }
    }

    /// Put a module's output on the screen: the Run board, with the cursor
    /// on its row and the output following the tail. A module that is not on
    /// the board joins it like a `rug ctl` task's would. A row with nothing to
    /// show gets its module's last task, from before the session. The caller
    /// checks `view_busy` first.
    pub fn show_module(&mut self, module_idx: usize) {
        let Some(path) = self.modules.get(module_idx).map(|m| m.path.clone()) else {
            return;
        };
        let guest = self.session.is_some();
        self.join_session(module_idx, guest);
        // A row shows nothing if its module last ran before the session began.
        if self.display_task_for(&path).is_none() {
            let last = self.engine.module_task(&path, 0).map(|t| t.id);
            if let (Some(id), Some(session)) = (last, self.session.as_mut()) {
                session.first_task.insert(path.clone(), id);
            }
        }
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if let Some(pos) = session.modules.iter().position(|m| m.path == path) {
            session.cursor = pos;
        }
        session.failed_output = None;
        session.output_scroll = 0;
        session.output_pin = None;
        session.selection = None;
        session.pending_sel = None;
        self.screen = Screen::Run;
    }

    /// Re-resolve the session against the current module list after a refresh:
    /// remap `module_idx` by path, drop missing modules, clamp cursor and
    /// selection. Drops the session entirely (and leaves the Run screen) if no
    /// module survives.
    fn remap_session(&mut self) {
        let Some(mut session) = self.session.take() else {
            return;
        };

        let index: HashMap<PathBuf, usize> = self
            .modules
            .iter()
            .enumerate()
            .map(|(i, m)| (m.path.clone(), i))
            .collect();

        let mut kept: Vec<SessionModule> = Vec::new();
        let mut old_to_new: HashMap<usize, usize> = HashMap::new();
        for (old_pos, sm) in session.modules.iter().enumerate() {
            if let Some(&new_idx) = index.get(&sm.path) {
                old_to_new.insert(old_pos, kept.len());
                kept.push(SessionModule {
                    module_idx: new_idx,
                    path: sm.path.clone(),
                    name: sm.name.clone(),
                    guest: sm.guest,
                });
            }
        }

        if kept.is_empty() {
            if self.screen == Screen::Run {
                self.screen = Screen::Select;
            }
            return; // session already taken; stays None
        }
        // The user's own rows are gone: what is left is the whole session,
        // or a lowercase key would reach nothing.
        if kept.iter().all(|m| m.guest) {
            for m in &mut kept {
                m.guest = false;
            }
        }

        let new_selected: Vec<usize> = session
            .selected
            .iter()
            .filter_map(|old| old_to_new.get(old).copied())
            .collect();
        let cursor = old_to_new
            .get(&session.cursor)
            .copied()
            .unwrap_or(0)
            .min(kept.len() - 1);

        session.modules = kept;
        session.selected = new_selected;
        session.cursor = cursor;
        session.select_anchor = None;
        session.first_task.retain(|p, _| index.contains_key(p));

        self.session = Some(session);
    }

    // ── Target resolution ────────────────────────────────────────────────────

    /// Module indices that the next action should target.
    fn target_indices(&self) -> Vec<usize> {
        if self.multi_select.is_empty() {
            let visible = self.visible_module_indices();
            visible
                .get(self.selected_module)
                .copied()
                .into_iter()
                .collect()
        } else {
            self.multi_select.clone()
        }
    }

    // ── Command enqueueing ───────────────────────────────────────────────────

    /// Enqueue `plan` for `targets`, writing each plan into an anonymous fd
    /// (never a named file on disk) so it can be reused by a subsequent
    /// apply. Returns created ids.
    pub fn enqueue_plan(&mut self, targets: &[usize], origin: Origin) -> Vec<usize> {
        let mut ids = Vec::new();
        for &idx in targets {
            // Fresh anonymous fd per plan run: no stale content to truncate.
            let (args, handle) = match PlanHandle::anonymous() {
                Ok(h) => (vec!["-out".to_string(), h.dev_fd_path()], Some(h)),
                // Can't create the fd (fd exhaustion): degrade to an
                // uncached plan rather than fail — still never touches disk.
                Err(_) => (Vec::new(), None),
            };
            ids.push(self.push_task_for(idx, "plan", args, handle, Vec::new(), None, origin));
        }
        ids
    }

    /// Enqueue a generic command (init, exec, etc.) for `targets`. Returns ids.
    pub fn enqueue_command(
        &mut self,
        command: &str,
        extra_args: Vec<String>,
        targets: &[usize],
        origin: Origin,
    ) -> Vec<usize> {
        let mut ids = Vec::new();
        for &idx in targets {
            let args = extra_args.clone();
            ids.push(self.push_task_for(idx, command, args, None, Vec::new(), None, origin));
        }
        ids
    }

    /// Enqueue apply for explicitly captured target indices (from a PendingConfirm).
    ///
    /// Per module: if a plan exists in the cache, apply from its fd;
    /// otherwise fall back to `-auto-approve`. The cache entry is removed so
    /// the UI stops advertising a stale plan; the plan's fd closes (and its
    /// bytes are reclaimed) once the apply task reaches a terminal state.
    fn enqueue_apply_for(&mut self, targets: &[usize], origin: Origin) -> Vec<usize> {
        let mut ids = Vec::new();
        for &idx in targets {
            let module_path = self.modules[idx].path.clone();
            let (args, apply_plan) = if let Some(handle) = self.engine.plan_cache.take(&module_path)
            {
                (vec![handle.dev_fd_path()], Some(handle))
            } else {
                (vec!["-auto-approve".to_string()], None)
            };
            ids.push(self.push_task_for(idx, "apply", args, None, Vec::new(), apply_plan, origin));
        }

        ids
    }

    /// Bridge from module-index-based call sites to the `TaskEngine`, which
    /// only knows about module path/name (not the `App`-level module list).
    #[allow(clippy::too_many_arguments)] // the parts of a `TaskSpec` it does not fill in itself
    fn push_task_for(
        &mut self,
        module_idx: usize,
        command: &str,
        args: Vec<String>,
        plan_output: Option<PlanHandle>,
        targets: Vec<String>,
        apply_plan: Option<PlanHandle>,
        origin: Origin,
    ) -> usize {
        let module = &self.modules[module_idx];
        self.engine.push_task(TaskSpec {
            module_path: module.path.clone(),
            module_name: module.display_name.clone(),
            command: command.to_string(),
            args,
            plan_output,
            targets,
            apply_plan,
            origin,
        })
    }

    // ── Confirmation flow ────────────────────────────────────────────────────

    /// Stage `apply` for confirmation against `targets`, annotating each with
    /// plan info. Apply consumes any cached plan file per module.
    pub fn request_apply_confirm(&mut self, targets: &[usize]) {
        self.stage_module_confirm(ConfirmKind::Apply, targets);
    }

    /// Whether `task` is the plan whose output the plan cache currently owns
    /// for its module (i.e. a subsequent apply would consume it). Task ids are
    /// globally unique, so `plan.task_id == task.id` is a complete identity
    /// check. Retained for the cache-owner invariant it encodes and its
    /// regression test; the live apply path re-derives this via
    /// `plan_cache.take` in `enqueue_apply_for`.
    #[allow(dead_code)]
    pub fn ready_plan_for_task(&self, task: &Task) -> Option<&crate::plan_cache::PlanEntry> {
        let plan = self.engine.plan_cache.get(&task.module_path)?;
        if task.command == "plan" && task.status == TaskStatus::Success && plan.task_id == task.id {
            Some(plan)
        } else {
            None
        }
    }

    /// Stage `destroy` for confirmation against `targets`.
    pub fn request_destroy_confirm(&mut self, targets: &[usize]) {
        self.stage_module_confirm(ConfirmKind::Destroy, targets);
    }

    /// Build a `ConfirmTarget` for `module_idx` under `kind`, or `None` to skip
    /// the module (only possible for `ForceUnlock`, when no lock is detected).
    fn annotate_confirm_target(
        &self,
        kind: &ConfirmKind,
        idx: usize,
        m: &Module,
    ) -> Option<ConfirmTarget> {
        match kind {
            ConfirmKind::Apply => {
                let entry = self.engine.plan_cache.get(&m.path);
                Some(ConfirmTarget {
                    module_idx: idx,
                    module_name: m.display_name.clone(),
                    plan_age: entry.map(|e| e.age_str()),
                    plan_task: entry.map(|e| e.task_id),
                    plan_targets: entry.map(|e| e.targets.clone()).unwrap_or_default(),
                    plan_changes: entry.and_then(|e| e.changes.clone()),
                    files_changed: false,
                    lock: None,
                })
            }
            ConfirmKind::Destroy | ConfirmKind::InitUpgrade => Some(ConfirmTarget {
                module_idx: idx,
                module_name: m.display_name.clone(),
                plan_age: None,
                plan_task: None,
                plan_targets: Vec::new(),
                plan_changes: None,
                files_changed: false,
                lock: None,
            }),
            ConfirmKind::ForceUnlock => {
                let lock = self.removable_lock(idx)?;
                Some(ConfirmTarget {
                    module_idx: idx,
                    module_name: m.display_name.clone(),
                    plan_age: None,
                    plan_task: None,
                    plan_targets: Vec::new(),
                    plan_changes: None,
                    files_changed: false,
                    lock: Some(lock),
                })
            }
        }
    }

    /// Stage `kind` for confirmation against `targets`, annotating each target
    /// via `annotate_confirm_target`. Stages nothing if the target list or the
    /// annotated target list is empty.
    fn stage_module_confirm(&mut self, kind: ConfirmKind, targets: &[usize]) {
        if targets.is_empty() {
            return;
        }

        let mut confirm_targets: Vec<ConfirmTarget> = targets
            .iter()
            .filter_map(|&i| self.modules.get(i).map(|m| (i, m)))
            .filter_map(|(i, m)| self.annotate_confirm_target(&kind, i, m))
            .collect();

        if confirm_targets.is_empty() {
            return;
        }
        self.mark_changed_files(&mut confirm_targets);
        let held_locks = match kind {
            ConfirmKind::ForceUnlock => self.held_locks(targets).len(),
            _ => 0,
        };

        self.modal = Some(Modal::Confirm(PendingConfirm {
            kind,
            without_lock: targets.len() - confirm_targets.len() - held_locks,
            held_locks,
            targets: confirm_targets,
            plans_changed: false,
            request: None,
        }));
    }

    /// Set `files_changed` where the files of a cached plan have changed since
    /// it was made. Returns whether that is news to a dialog showing `targets`.
    fn mark_changed_files(&self, targets: &mut [ConfirmTarget]) -> bool {
        let mut hashed = Hashed::new();
        let mut news = false;
        for target in targets.iter_mut().filter(|t| !t.files_changed) {
            let plan = target.plan_task.and_then(|_| {
                let module = self.modules.get(target.module_idx)?;
                self.engine.plan_cache.get(&module.path)
            });
            target.files_changed = plan.is_some_and(|p| p.files_changed(&mut hashed));
            news |= target.files_changed;
        }
        news
    }

    /// True if a module's cached plan is not the one `confirm` shows for it:
    /// a plan that was running finished while the dialog was up.
    fn confirmed_plans_changed(&self, confirm: &PendingConfirm) -> bool {
        confirm.kind == ConfirmKind::Apply
            && confirm.targets.iter().any(|t| {
                let cached = self
                    .modules
                    .get(t.module_idx)
                    .and_then(|m| self.engine.plan_cache.get(&m.path));
                cached.map(|e| e.task_id) != t.plan_task
            })
    }

    /// Execute the confirmed command. Call after user presses `y`.
    ///
    /// An apply runs exactly the plans the dialog showed: if any of them has
    /// changed since, nothing runs and the dialog goes up again with what is
    /// cached now. A `rug ctl` request ends instead (`approve_request`). Files
    /// that changed while the dialog was up bring it back once, with a warning.
    pub fn confirm_execute(&mut self) {
        match self.modal.take() {
            Some(Modal::Confirm(confirm)) if confirm.request.is_some() => {
                self.approve_request(confirm);
            }
            Some(Modal::Confirm(confirm)) if self.confirmed_plans_changed(&confirm) => {
                let indices: Vec<usize> = confirm.targets.iter().map(|t| t.module_idx).collect();
                self.stage_module_confirm(confirm.kind, &indices);
                if let Some(Modal::Confirm(restaged)) = &mut self.modal {
                    restaged.plans_changed = true;
                }
            }
            Some(Modal::Confirm(mut confirm)) => {
                if self.mark_changed_files(&mut confirm.targets) {
                    self.modal = Some(Modal::Confirm(confirm));
                    return;
                }
                let ids = self.run_confirmed(confirm, Origin::User);
                self.record_session_tasks(&ids);
            }
            other => self.modal = other,
        }
    }

    /// Start what a confirm dialog showed. Returns created ids.
    fn run_confirmed(&mut self, confirm: PendingConfirm, origin: Origin) -> Vec<usize> {
        let indices: Vec<usize> = confirm.targets.iter().map(|t| t.module_idx).collect();
        let args = |args: &[&str]| args.iter().map(|a| a.to_string()).collect();
        match confirm.kind {
            ConfirmKind::Apply => self.enqueue_apply_for(&indices, origin),
            ConfirmKind::Destroy => {
                self.enqueue_command("destroy", args(&["-auto-approve"]), &indices, origin)
            }
            ConfirmKind::InitUpgrade => {
                self.enqueue_command("init", args(&["-upgrade"]), &indices, origin)
            }
            ConfirmKind::ForceUnlock => {
                let mut ids = Vec::new();
                for target in &confirm.targets {
                    if let Some(lock) = &target.lock {
                        let args = args(&["-force", &lock.id]);
                        let idx = [target.module_idx];
                        ids.extend(self.enqueue_command("force-unlock", args, &idx, origin));
                    }
                }
                ids
            }
        }
    }

    /// Stage `init -upgrade` for confirmation against `targets`.
    pub fn request_init_upgrade_confirm(&mut self, targets: &[usize]) {
        self.stage_module_confirm(ConfirmKind::InitUpgrade, targets);
    }

    /// Detect a lock for a module by parsing the output of its most recent
    /// terminal task that contains a "Lock Info:" block, unless a later task
    /// shows that lock to be gone: it was force-unlocked, or an apply or destroy
    /// got the lock for itself. A plan that worked shows nothing, because plans
    /// are often run with `-lock=false`.
    ///
    /// Used as a fallback for remote/S3 backends that don't write a local
    /// `.lock.info` file but do print the lock details to stdout/stderr when
    /// lock acquisition fails.
    fn detect_lock_from_tasks(&self, module_idx: usize) -> Option<LockInfo> {
        let module_path = &self.modules[module_idx].path;
        self.engine
            .tasks
            .iter()
            .filter(|t| &t.module_path == module_path && t.status.is_terminal())
            .filter_map(|t| {
                let lock_gone = t.status == TaskStatus::Success
                    && matches!(t.command.as_str(), "force-unlock" | "apply" | "destroy");
                if lock_gone {
                    return Some((t.finished_at, None));
                }
                let lock = parse_lock_from_output(&t.output_lines)?;
                Some((t.finished_at, Some(lock)))
            })
            .max_by_key(|(fa, _)| *fa)
            .and_then(|(_, lock)| lock)
    }

    /// Stage `force-unlock` for confirmation.
    ///
    /// If no target has a lock it could remove, says that instead, and what is
    /// known of those it can't.
    pub fn request_force_unlock_confirm(&mut self, targets: &[usize]) {
        self.stage_module_confirm(ConfirmKind::ForceUnlock, targets);
        if self.modal.is_some() || targets.is_empty() {
            return;
        }
        let held = self.held_locks(targets);
        self.modal = Some(if held.is_empty() {
            let modules = targets.iter().filter_map(|&i| self.modules.get(i));
            let local_gone =
                |m: &Module| !has_remote_backend(&m.path) && self.last_task_met_lock(&m.path);
            Modal::NoLock {
                local_gone: modules.clone().any(local_gone),
                modules: modules.map(|m| m.display_name.clone()).collect(),
            }
        } else {
            Modal::HeldLock {
                without_lock: targets.len() - held.len(),
                held,
            }
        });
    }

    /// The lock on a module that `force-unlock` can't remove, if there is one:
    /// it goes when the process that holds it ends.
    pub fn held_lock(&self, module_idx: usize) -> Option<HeldLock> {
        let path = &self.modules.get(module_idx)?.path;
        if let Some(lock) = read_local_lock(path) {
            return Some(HeldLock::Local(lock));
        }
        (has_pg_backend(path) && self.last_task_met_lock(path)).then_some(HeldLock::Postgres)
    }

    /// Whether the last task that ran in a module failed on a lock.
    fn last_task_met_lock(&self, path: &Path) -> bool {
        let tasks = self.engine.tasks.iter().filter(|t| t.module_path == path);
        tasks
            .filter(|t| matches!(t.status, TaskStatus::Success | TaskStatus::Failed))
            .max_by_key(|t| t.finished_at)
            .is_some_and(|t| {
                t.status == TaskStatus::Failed && parse_lock_from_output(&t.output_lines).is_some()
            })
    }

    fn held_locks(&self, targets: &[usize]) -> Vec<(String, HeldLock)> {
        let held = |&i: &usize| {
            Some((
                self.modules.get(i)?.display_name.clone(),
                self.held_lock(i)?,
            ))
        };
        targets.iter().filter_map(held).collect()
    }

    /// The lock `force-unlock` could remove. Never one on local state or in
    /// Postgres, not even after its holder ended, when old task output still
    /// shows it.
    fn removable_lock(&self, module_idx: usize) -> Option<LockInfo> {
        let path = &self.modules.get(module_idx)?.path;
        if !has_remote_backend(path) || has_pg_backend(path) {
            return None;
        }
        self.detect_lock_from_tasks(module_idx)
    }

    // ── Requests from `rug ctl` ──────────────────────────────────────────────

    pub fn request(&self, id: usize) -> Option<&Request> {
        self.requests.iter().find(|r| r.id == id)
    }

    /// Requests the user has not answered, oldest first.
    pub fn open_requests(&self) -> impl Iterator<Item = &Request> {
        let requests = self.requests.iter();
        requests.filter(|r| r.state == RequestState::Open)
    }

    /// What asking for `kind` in a module means right now: the plan or lock it
    /// has at this moment, and no other. `None` if it is an unlock and there
    /// is no lock.
    pub fn request_target(&self, kind: &ConfirmKind, module_idx: usize) -> Option<RequestTarget> {
        let module = self.modules.get(module_idx)?;
        let target = self.annotate_confirm_target(kind, module_idx, module)?;
        Some(RequestTarget {
            path: module.path.clone(),
            name: module.display_name.clone(),
            plan_task: target.plan_task,
            lock_id: target.lock.map(|l| l.id),
        })
    }

    /// Note a request for the user to review, and return its id. Nothing pops
    /// up. Asking again for what is already waiting gives the same request: a
    /// client that was cut off may well retry, and the user should not have to
    /// answer twice.
    pub fn add_request(&mut self, kind: ConfirmKind, targets: Vec<RequestTarget>) -> usize {
        let same = |r: &&Request| r.kind == kind && r.targets == targets;
        if let Some(open) = self.open_requests().find(same) {
            return open.id;
        }
        let id = self.requests.len() + 1;
        self.requests.push(Request {
            id,
            kind,
            targets,
            state: RequestState::Open,
        });
        id
    }

    /// `o`: put the oldest open request in the normal confirm dialog, or end
    /// it and say why if it can't run as it was asked any more.
    pub fn open_oldest_request(&mut self) {
        let Some(request) = self.open_requests().next() else {
            return;
        };
        let (id, kind) = (request.id, request.kind.clone());
        match self.request_indices(request) {
            Err(end) => self.end_seen_request(id, end),
            Ok(indices) => {
                self.stage_module_confirm(kind, &indices);
                if let Some(Modal::Confirm(confirm)) = &mut self.modal {
                    confirm.request = Some(id);
                }
            }
        }
    }

    /// The modules of a request as indices, or why it can't run as asked.
    fn request_indices(&self, request: &Request) -> Result<Vec<usize>, RequestEnd> {
        let targets = request.targets.iter();
        targets
            .map(|t| {
                let idx = self.modules.iter().position(|m| m.path == t.path);
                let idx = idx.ok_or_else(|| RequestEnd::ModuleGone(t.name.clone()))?;
                let now = self.request_target(&request.kind, idx);
                if now.as_ref().and_then(|n| n.plan_task) != t.plan_task {
                    return Err(RequestEnd::PlanChanged(t.name.clone()));
                }
                if now.and_then(|n| n.lock_id) != t.lock_id {
                    return Err(RequestEnd::LockChanged(t.name.clone()));
                }
                Ok(idx)
            })
            .collect()
    }

    /// `y` on a request's dialog: start it if it still stands.
    fn approve_request(&mut self, mut confirm: PendingConfirm) {
        let request = confirm.request.and_then(|id| self.request(id));
        let Some(request) = request.filter(|r| r.state == RequestState::Open) else {
            return;
        };
        let id = request.id;
        if let Err(end) = self.request_indices(request) {
            self.end_seen_request(id, end);
            return;
        }
        if self.mark_changed_files(&mut confirm.targets) {
            self.modal = Some(Modal::Confirm(confirm));
            return;
        }
        let ids = self.run_confirmed(confirm, Origin::Ctl);
        self.record_ctl_tasks(&ids);
        self.settle_request(id, RequestState::Approved(ids));
    }

    /// `n`: decline the request whose dialog is up.
    pub fn decline_request(&mut self) {
        if let Some(Modal::Confirm(PendingConfirm {
            request: Some(id), ..
        })) = self.modal
        {
            self.modal = None;
            self.settle_request(id, RequestState::Declined);
        }
    }

    /// `rug ctl cancel r3`. A dialog that shows the request comes down with
    /// it, so a `y` on its way can't approve what was taken back.
    pub fn withdraw_request(&mut self, id: usize) {
        self.settle_request(id, RequestState::Ended(RequestEnd::Withdrawn));
        let shown = matches!(&self.modal, Some(Modal::Confirm(c)) if c.request == Some(id));
        if shown {
            self.modal = Some(Modal::RequestEnded(id));
        }
    }

    /// End every open request, because what they were asked of is going away.
    pub fn end_open_requests(&mut self, end: RequestEnd) {
        for request in &mut self.requests {
            if request.state == RequestState::Open {
                request.state = RequestState::Ended(end.clone());
            }
        }
    }

    /// End a request the user just turned to, and tell them.
    fn end_seen_request(&mut self, id: usize, end: RequestEnd) {
        self.settle_request(id, RequestState::Ended(end));
        self.modal = Some(Modal::RequestEnded(id));
    }

    /// Give a request its final state. An answer already given stands.
    fn settle_request(&mut self, id: usize, state: RequestState) {
        let open = |r: &&mut Request| r.id == id && r.state == RequestState::Open;
        if let Some(request) = self.requests.iter_mut().find(open) {
            request.state = state;
        }
    }

    // ── Cancelling and clearing tasks ────────────────────────────────────────

    /// Take the confirmed step for the staged tasks: interrupt them, or kill
    /// them. A task that is no longer at the stage the dialog showed is left
    /// alone, because `TaskEngine::cancel_task` would take the next step.
    pub fn cancel_staged_tasks(&mut self) {
        let (ids, kill) = match self.modal.take() {
            Some(Modal::CancelTasks(ids)) => (ids, false),
            Some(Modal::KillTasks(ids)) => (ids, true),
            other => {
                self.modal = other;
                return;
            }
        };
        for id in ids {
            let cancelling = self
                .engine
                .task(id)
                .is_some_and(|t| t.status == TaskStatus::Cancelling);
            if cancelling == kill {
                self.engine.cancel_task(id);
            }
        }
    }

    pub fn completed_task_count(&self) -> usize {
        self.engine
            .tasks
            .iter()
            .filter(|t| t.status.is_terminal())
            .count()
    }

    /// Stage clearing completed task history for confirmation.
    ///
    /// Active tasks are never cleared because their completion events still need
    /// to be tracked by the app.
    pub fn request_clear_tasks_confirm(&mut self) {
        if self.completed_task_count() > 0 {
            self.modal = Some(Modal::ClearTasks);
        }
    }

    /// Clear terminal tasks from the engine history, preserving active tasks.
    /// The Run board falls back to live task resolution for any module whose
    /// recorded display task was cleared (see `display_task_for`).
    pub fn clear_completed_tasks(&mut self) {
        self.modal = None;
        self.engine.tasks.retain(|t| !t.status.is_terminal());
    }

    /// Stage a session reset for confirmation.
    pub fn request_reset_confirm(&mut self) {
        self.modal = Some(Modal::Reset);
    }

    /// Counts of items the next `reset_session` call will clear.
    /// Returns (cached plans, queued tasks, finished tasks).
    pub fn reset_summary(&self) -> (usize, usize, usize) {
        let queued = self
            .engine
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Pending)
            .count();
        let finished = self
            .engine
            .tasks
            .iter()
            .filter(|t| t.status.is_terminal())
            .count();
        (self.engine.plan_cache.entry_count(), queued, finished)
    }

    /// Reset session state to a fresh-launch feel, preserving only tasks that
    /// are currently executing. Cancels queued tasks, drops terminal-task
    /// history, clears the plan cache, ends open `rug ctl` requests, resets
    /// navigation/selection, and dismisses any open overlays.
    pub fn reset_session(&mut self) {
        let queued_ids: Vec<usize> = self
            .engine
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Pending)
            .map(|t| t.id)
            .collect();
        for id in queued_ids {
            self.engine.cancel_task(id);
        }

        self.engine.tasks.retain(|t| !t.status.is_terminal());

        self.engine.plan_cache.clear();

        self.end_open_requests(RequestEnd::Reset);

        self.multi_select.clear();
        self.multi_select_anchor = None;
        self.filter.clear();
        self.filter_active = false;
        self.max_depth = None;
        self.selected_module = 0;

        self.modal = None;

        self.session = None;
        self.screen = Screen::Select;
    }

    // ── State explorer ───────────────────────────────────────────────────────

    /// Open the state explorer for the currently selected (or focused) module.
    /// State is loaded in the background (see `spawn_state_load`); the
    /// explorer opens immediately showing `StateContent::Loading`.
    pub fn open_state_explorer(&mut self, module_idx: usize) {
        let Some(module) = self.modules.get(module_idx) else {
            return;
        };
        self.state_explorer = Some(StateExplorer {
            module_idx,
            module_name: module.display_name.clone(),
            content: StateContent::Loading,
            selected: 0,
            filter: String::new(),
            filter_active: false,
            detail_view: None,
            multi_select: Vec::new(),
            module_select: Vec::new(),
            op_confirm: None,
            op_targets: Vec::new(),
            pending_op: None,
            op_result: None,
            plan_queued_notice: false,
            load_rx: None,
        });
        self.spawn_state_load();
    }

    pub fn close_state_explorer(&mut self) {
        self.state_explorer = None;
    }

    /// Move the selected resource in the state explorer by `delta` rows,
    /// operating on the currently filtered list.
    pub fn state_explorer_move(&mut self, delta: i32) {
        let Some(explorer) = &mut self.state_explorer else {
            return;
        };
        let count = explorer.row_count();
        if count == 0 {
            return;
        }
        explorer.selected = (explorer.selected as i32 + delta).clamp(0, count as i32 - 1) as usize;
    }

    pub fn state_explorer_go_first(&mut self) {
        if let Some(explorer) = &mut self.state_explorer {
            explorer.selected = 0;
        }
    }

    pub fn state_explorer_go_last(&mut self) {
        if let Some(explorer) = &mut self.state_explorer {
            let count = explorer.row_count();
            if count > 0 {
                explorer.selected = count - 1;
            }
        }
    }

    pub fn state_explorer_activate_filter(&mut self) {
        if let Some(explorer) = &mut self.state_explorer {
            explorer.filter.clear();
            explorer.filter_active = true;
            explorer.selected = 0;
        }
    }

    /// Deactivate filter input mode. Keeps the filter string applied.
    pub fn state_explorer_deactivate_filter(&mut self) {
        if let Some(explorer) = &mut self.state_explorer {
            explorer.filter_active = false;
        }
    }

    /// `Esc` on the resource list: clear an applied filter first, and only
    /// close the explorer once there is none.
    pub fn state_explorer_back(&mut self) {
        let filtered = self
            .state_explorer
            .as_ref()
            .is_some_and(|e| !e.filter.is_empty());
        if filtered {
            self.state_explorer_clear_filter();
        } else {
            self.close_state_explorer();
        }
    }

    /// Clear the filter string and deactivate filter mode.
    pub fn state_explorer_clear_filter(&mut self) {
        if let Some(explorer) = &mut self.state_explorer {
            explorer.filter.clear();
            explorer.filter_active = false;
            explorer.selected = 0;
        }
    }

    pub fn state_explorer_filter_push(&mut self, c: char) {
        if let Some(explorer) = &mut self.state_explorer {
            explorer.filter.push(c);
            self.clamp_state_explorer_selection();
        }
    }

    pub fn state_explorer_filter_pop(&mut self) {
        if let Some(explorer) = &mut self.state_explorer {
            explorer.filter.pop();
            self.clamp_state_explorer_selection();
        }
    }

    /// Pasted text goes into whichever filter is taking input, minus control
    /// characters (a trailing newline, escape sequences). Anywhere else it is
    /// dropped: acting on it key by key could run commands.
    pub fn paste(&mut self, text: &str) {
        let text = text.chars().filter(|c| !c.is_control());
        if self.modal.is_some() {
            return;
        }
        if let Some(explorer) = &mut self.state_explorer {
            if explorer.filter_active {
                explorer.filter.extend(text);
                self.clamp_state_explorer_selection();
            }
        } else if self.screen == Screen::Select && self.filter_active {
            self.filter.extend(text);
            self.clamp_module_selection();
        } else if self.run_search_typing() {
            self.run_search_edit(|query| query.extend(text));
        }
    }

    /// True while a dialog waits for the user to confirm something.
    pub fn awaiting_confirm(&self) -> bool {
        self.modal
            .as_ref()
            .is_some_and(|m| !matches!(m, Modal::Help(_)))
            || self
                .state_explorer
                .as_ref()
                .is_some_and(|e| e.op_confirm.is_some())
    }

    fn clamp_state_explorer_selection(&mut self) {
        let Some(explorer) = &mut self.state_explorer else {
            return;
        };
        let count = explorer.row_count();
        if count == 0 {
            explorer.selected = 0;
        } else if explorer.selected >= count {
            explorer.selected = count - 1;
        }
    }

    // ── Resource detail view ─────────────────────────────────────────────────

    /// Open the detail view for the currently selected filtered resource.
    pub fn open_resource_detail(&mut self) {
        // Gather data under an immutable borrow first.
        let resource: Option<crate::state::StateResource> = (|| {
            let explorer = self.state_explorer.as_ref()?;
            // Headers have no detail view — only resource rows drill down.
            let res_idx = match explorer.selected_row()? {
                ExplorerRow::Resource { res_idx, .. } => res_idx,
                ExplorerRow::ModuleHeader { .. } => return None,
            };
            explorer.resources()?.get(res_idx).cloned()
        })();

        if let (Some(explorer), Some(resource)) = (&mut self.state_explorer, resource) {
            explorer.detail_view = Some(ResourceDetail::new(resource));
        }
    }

    /// Show or hide sensitive values in the open detail view.
    pub fn resource_detail_toggle_reveal(&mut self) {
        if let Some(detail) = self
            .state_explorer
            .as_mut()
            .and_then(|e| e.detail_view.as_mut())
        {
            detail.toggle_reveal();
        }
    }

    /// Close the detail view and return to the resource list.
    pub fn close_resource_detail(&mut self) {
        if let Some(explorer) = &mut self.state_explorer {
            explorer.detail_view = None;
        }
    }

    pub fn resource_detail_scroll(&mut self, delta: i32) {
        let Some(explorer) = &mut self.state_explorer else {
            return;
        };
        let Some(detail) = &mut explorer.detail_view else {
            return;
        };
        let max = detail.lines.len().saturating_sub(1);
        if delta < 0 {
            detail.scroll = detail.scroll.saturating_sub((-delta) as usize);
        } else {
            detail.scroll = (detail.scroll + delta as usize).min(max);
        }
    }

    pub fn resource_detail_go_first(&mut self) {
        if let Some(explorer) = &mut self.state_explorer {
            if let Some(detail) = &mut explorer.detail_view {
                detail.scroll = 0;
            }
        }
    }

    pub fn resource_detail_go_last(&mut self) {
        if let Some(explorer) = &mut self.state_explorer {
            if let Some(detail) = &mut explorer.detail_view {
                detail.scroll = detail.lines.len().saturating_sub(1);
            }
        }
    }

    // ── State explorer multi-select & taint ──────────────────────────────────

    /// Toggle the currently highlighted row in the selection: a resource row
    /// toggles its index in `multi_select`; a module header toggles its prefix
    /// in `module_select`, and selecting a prefix drops any individually
    /// selected member it now covers (redundancy rule).
    pub fn state_explorer_toggle_select(&mut self) {
        let Some(explorer) = &mut self.state_explorer else {
            return;
        };
        match explorer.selected_row() {
            Some(ExplorerRow::Resource { res_idx, .. }) => {
                if let Some(pos) = explorer.multi_select.iter().position(|&i| i == res_idx) {
                    explorer.multi_select.remove(pos);
                } else {
                    explorer.multi_select.push(res_idx);
                }
            }
            Some(ExplorerRow::ModuleHeader { prefix, .. }) => {
                if let Some(pos) = explorer.module_select.iter().position(|p| p == &prefix) {
                    explorer.module_select.remove(pos);
                } else {
                    // Compute covered members under an immutable borrow first.
                    let covered: Vec<usize> = match &explorer.content {
                        StateContent::Resources(rs) => explorer
                            .multi_select
                            .iter()
                            .copied()
                            .filter(|&i| {
                                rs.get(i)
                                    .map(|r| crate::state::is_covered_by(&r.address, &prefix))
                                    .unwrap_or(false)
                            })
                            .collect(),
                        _ => Vec::new(),
                    };
                    explorer.multi_select.retain(|i| !covered.contains(i));
                    explorer.module_select.push(prefix);
                }
            }
            None => {}
        }
    }

    pub fn state_explorer_clear_select(&mut self) {
        if let Some(explorer) = &mut self.state_explorer {
            explorer.multi_select.clear();
            explorer.module_select.clear();
        }
    }

    /// Enqueue a targeted plan for the selected (or multi-selected) resources.
    /// Runs as a normal task (appears on the Run board). No confirmation needed.
    pub fn enqueue_targeted_plan(&mut self) {
        let Some(explorer) = self.state_explorer.as_ref() else {
            return;
        };
        let module_idx = explorer.module_idx;
        let targets = explorer.target_addresses();

        if targets.is_empty() {
            return;
        }

        // Fresh anonymous fd per plan run; on failure (fd exhaustion),
        // degrade to an uncached plan rather than fail.
        let (mut args, handle) = match PlanHandle::anonymous() {
            Ok(h) => (vec!["-out".to_string(), h.dev_fd_path()], Some(h)),
            Err(_) => (Vec::new(), None),
        };
        for addr in &targets {
            args.push(format!("-target={}", addr));
        }
        let task_id = self.push_task_for(
            module_idx,
            "plan",
            args,
            handle,
            targets.clone(),
            None,
            Origin::User,
        );
        self.record_explorer_task(module_idx, task_id);
        if let Some(explorer) = self.state_explorer.as_mut() {
            explorer.plan_queued_notice = true;
        }
    }

    /// Stage a confirmation for the given operation on the selected (or multi-selected) resources.
    pub fn request_op_confirm(&mut self, kind: ExplorerOpKind) {
        let Some(explorer) = &mut self.state_explorer else {
            return;
        };
        let targets = explorer.op_targets_for(kind);
        if targets.is_empty() {
            return;
        }
        explorer.op_targets = targets;
        explorer.op_confirm = Some(kind);
    }

    pub fn cancel_op_confirm(&mut self) {
        if let Some(explorer) = &mut self.state_explorer {
            explorer.op_confirm = None;
            explorer.op_targets.clear();
        }
    }

    /// Begin executing the confirmed operation: start the first task, set up PendingOp.
    pub fn start_op(&mut self) {
        let Some(explorer) = self.state_explorer.as_mut() else {
            return;
        };
        let Some(kind) = explorer.op_confirm.take() else {
            return;
        };
        let mut queue = std::mem::take(&mut explorer.op_targets);
        if queue.is_empty() {
            return;
        }
        let module_idx = explorer.module_idx;

        let running = match kind {
            // Sequential: one address at a time, chained by `poll_op`.
            ExplorerOpKind::Taint | ExplorerOpKind::StateRm => {
                let first = queue.remove(0);
                (self.push_op_task(module_idx, kind, &first), first)
            }
            ExplorerOpKind::TargetedDestroy | ExplorerOpKind::TargetedApply => {
                // Single batch: all -target flags in one command. Runs
                // `<command> -auto-approve -target=…` directly; a targeted apply
                // deliberately does NOT consume the module's cached plan entry.
                let targets = std::mem::take(&mut queue);
                let mut args = vec!["-auto-approve".to_string()];
                args.extend(targets.iter().map(|addr| format!("-target={addr}")));
                let label = match targets.as_slice() {
                    [only] => only.clone(),
                    all => format!("{} targeted addresses", all.len()),
                };
                let task_id = self.push_task_for(
                    module_idx,
                    kind.command(),
                    args,
                    None,
                    targets,
                    None,
                    Origin::User,
                );
                (task_id, label)
            }
        };
        self.record_explorer_task(module_idx, running.0);
        if let Some(explorer) = self.state_explorer.as_mut() {
            explorer.pending_op = Some(PendingOp {
                kind,
                queue,
                running,
                done: Vec::new(),
                stopped: false,
            });
            explorer.multi_select.clear();
            explorer.module_select.clear();
        }
    }

    /// Start one address of a sequential operation. Returns the task's id.
    fn push_op_task(&mut self, module_idx: usize, kind: ExplorerOpKind, addr: &str) -> usize {
        let mut args: Vec<String> = kind.pre_args().iter().map(|s| s.to_string()).collect();
        args.push(addr.to_string());
        self.push_task_for(
            module_idx,
            kind.command(),
            args,
            None,
            vec![addr.to_string()],
            None,
            Origin::User,
        )
    }

    /// Move the pending explorer operation on once its task has ended: start
    /// the next address, or show the result. Goes by the task's status, because
    /// one cancelled while it waited for its turn never sends a `Finished`.
    fn poll_op(&mut self) {
        let Some((module_idx, pending)) = self
            .state_explorer
            .as_mut()
            .and_then(|e| Some((e.module_idx, e.pending_op.as_mut()?)))
        else {
            return;
        };
        let (task_id, addr) = &pending.running;
        let task = self.engine.task(*task_id);
        if task.is_some_and(|t| !t.status.is_terminal()) {
            return;
        }
        let cancelled = task.is_none_or(|t| t.status == TaskStatus::Cancelled);
        let outcome = match task {
            Some(t) if t.status == TaskStatus::Success => OpOutcome::Done,
            Some(t) if cancelled && t.started_at.is_none() => OpOutcome::NotDone,
            // terraform doesn't stop a taint or `state rm` for an interrupt.
            Some(_) if cancelled => {
                OpOutcome::Failed(Some("cancelled, but may be done all the same".to_string()))
            }
            _ => OpOutcome::Failed(task.and_then(|t| first_error(&t.output_lines))),
        };
        pending.done.push((addr.clone(), outcome));

        if !cancelled && !pending.stopped && !pending.queue.is_empty() {
            let next = pending.queue.remove(0);
            let kind = pending.kind;
            let task_id = self.push_op_task(module_idx, kind, &next);
            // Not a new start: a failure of an address before stays on the row.
            self.record_task(task_id);
            let explorer = self.state_explorer.as_mut();
            if let Some(pending) = explorer.and_then(|e| e.pending_op.as_mut()) {
                pending.running = (task_id, next);
            }
            return;
        }
        if let Some(explorer) = self.state_explorer.as_mut() {
            if let Some(pending) = explorer.pending_op.take() {
                let mut entries = pending.done;
                let not_done = pending.queue.into_iter();
                entries.extend(not_done.map(|addr| (addr, OpOutcome::NotDone)));
                explorer.op_result = Some(OpResult {
                    kind: pending.kind,
                    entries,
                });
            }
        }
        // Refresh the resource list so tainted/removed resources reflect
        // their new status when the result popup is dismissed.
        self.refresh_state_explorer();
    }

    /// Start none of the addresses still waiting. One that has not begun, as it
    /// waits behind another task, is cancelled. One that has is left to finish:
    /// terraform ignores an interrupt during a taint or `state rm`, so sending
    /// one would only make the task look cancelled when it went through.
    ///
    /// A targeted apply or destroy is one command, with nothing to stop but
    /// itself; the Run board does that, and asks first.
    pub fn stop_op(&mut self) {
        let explorer = self.state_explorer.as_mut();
        let Some(pending) = explorer.and_then(|e| e.pending_op.as_mut()) else {
            return;
        };
        if !pending.kind.is_sequential() {
            return;
        }
        pending.stopped = true;
        let task_id = pending.running.0;
        let task = self.engine.task(task_id);
        if task.is_some_and(|t| t.status == TaskStatus::Pending) {
            self.engine.cancel_task(task_id);
        }
    }

    /// Close the explorer and leave its operation to the Run board, unless that
    /// would lose something. Returns whether it did.
    pub fn leave_op(&mut self) -> bool {
        let explorer = self.state_explorer.as_ref();
        let pending = explorer.and_then(|e| e.pending_op.as_ref());
        let leave = pending.is_some_and(PendingOp::can_leave);
        if leave {
            self.close_state_explorer();
        }
        leave
    }

    /// `leave_op`, and on to the task on the Run screen.
    pub fn follow_op(&mut self) {
        let module_idx = self.state_explorer.as_ref().map(|e| e.module_idx);
        if let (Some(idx), true) = (module_idx, self.leave_op()) {
            self.show_module(idx);
        }
    }

    pub fn dismiss_op_result(&mut self) {
        if let Some(explorer) = &mut self.state_explorer {
            explorer.op_result = None;
        }
    }

    /// Re-read the state file for the current explorer module in the
    /// background and update the resource list once it lands. The view shows
    /// a loading spinner while the read is in flight; done on the UI thread, a
    /// remote backend would freeze it.
    pub fn refresh_state_explorer(&mut self) {
        self.spawn_state_load();
    }

    /// Kick off a background state read for the current explorer module, if
    /// one isn't already in flight. Sets `content = Loading` immediately;
    /// the result is installed by `poll_state_load` once it arrives.
    fn spawn_state_load(&mut self) {
        let Some(explorer) = self.state_explorer.as_mut() else {
            return;
        };
        if explorer.load_rx.is_some() {
            // A load is already in flight — don't start a second one.
            return;
        }
        let Some(module) = self.modules.get(explorer.module_idx) else {
            return;
        };
        let path = module.path.clone();
        let binary = self.config.binary.clone();

        let (tx, rx) = tokio::sync::oneshot::channel();
        // Not `spawn_blocking`: the runtime waits for those when it shuts down,
        // so quitting would hang for as long as a remote backend takes to
        // answer. The read holds no lock, so exiting in the middle is fine.
        std::thread::spawn(move || {
            let _ = tx.send(crate::state::read_state(&path, &binary));
        });

        explorer.content = StateContent::Loading;
        explorer.load_rx = Some(rx);
    }

    /// Poll for a completed background state load, installing the result and
    /// clamping selection if one has landed. Called at the end of `drain_events`.
    fn poll_state_load(&mut self) {
        let Some(explorer) = self.state_explorer.as_mut() else {
            return;
        };
        let Some(rx) = explorer.load_rx.as_mut() else {
            return;
        };

        let content = match rx.try_recv() {
            Ok(content) => content,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                StateContent::Error("state load task failed".to_string())
            }
        };

        explorer.load_rx = None;
        explorer.content = content;
        explorer.multi_select.clear();
        explorer.module_select.clear();
        let count = explorer.row_count();
        if count == 0 {
            explorer.selected = 0;
        } else if explorer.selected >= count {
            explorer.selected = count - 1;
        }
    }

    // ── Quit and shutdown ────────────────────────────────────────────────────

    /// One press of a quit key (`q` or Ctrl-C). Returns true when rug should
    /// leave now because nothing is active.
    ///
    /// With active tasks, each press goes one step further and no step is
    /// skipped: open the Quit modal (the tasks keep running, and `Esc` backs
    /// out); interrupt every task and wait for them to stop
    /// (`TaskEngine::shutdown`); SIGKILL whatever is still there. Leaving
    /// without the middle step would let the runtime's `kill_on_drop`
    /// SIGKILL a running apply with no chance to release its state lock.
    pub fn quit_step(&mut self) -> bool {
        if self.active_tasks().is_empty() {
            return true;
        }
        if self.engine.is_shutting_down() {
            self.engine.force_shutdown();
        } else if matches!(self.modal, Some(Modal::Quit)) {
            self.engine.shutdown();
        } else {
            self.modal = Some(Modal::Quit);
        }
        false
    }

    /// Start a shutdown nobody confirmed — a termination signal arrived, or
    /// the terminal stopped working: interrupt every task now and SIGKILL
    /// what is left at `kill_at`. The Quit modal goes up so a terminal that
    /// is still there shows what rug is waiting for.
    pub fn begin_shutdown(&mut self, kill_at: Instant) {
        self.modal = Some(Modal::Quit);
        self.engine.shutdown();
        self.shutdown_deadline = Some(
            self.shutdown_deadline
                .map_or(kill_at, |deadline| deadline.min(kill_at)),
        );
    }

    /// Advance a shutdown in progress; call once per event-loop pass.
    /// Returns true when the loop should exit: every task is gone, or
    /// `KILL_GRACE` has passed since the deadline's SIGKILL and waiting any
    /// longer would only keep rug alive on a terminal nobody is at.
    pub fn shutdown_tick(&mut self, now: Instant) -> bool {
        if !self.engine.is_shutting_down() {
            return false;
        }
        if !self.engine.has_active_tasks() {
            return true;
        }
        let Some(deadline) = self.shutdown_deadline else {
            return false;
        };
        if now >= deadline {
            self.engine.force_shutdown();
        }
        now >= deadline + KILL_GRACE
    }

    // ── Event processing ─────────────────────────────────────────────────────

    /// Drain pending task events (non-blocking).
    ///
    /// Bumps the spinner tick, applies every engine update to `self.engine.tasks`
    /// (already done inside the engine), and moves a pending state-explorer
    /// operation on (`poll_op`). Also polls for a completed background state
    /// load (see `spawn_state_load`).
    pub fn drain_events(&mut self) {
        self.spinner_tick = self.spinner_tick.wrapping_add(1);
        self.engine.drain_events();
        self.poll_op();
        self.poll_state_load();
    }

    /// Tasks that are still Pending or Running.
    pub fn active_tasks(&self) -> Vec<&Task> {
        self.engine
            .tasks
            .iter()
            .filter(|t| !t.status.is_terminal())
            .collect()
    }
}

fn module_depth(module: &crate::module::Module) -> usize {
    std::path::Path::new(&module.display_name)
        .components()
        .count()
}

/// How long after the user's last key `rug ctl show` leaves the screen alone.
pub const VIEW_QUIET: Duration = Duration::from_secs(2);

/// Shared resolution behind `App::display_task_for`: the task shown for
/// `path`, plus whether it is a background task from a previous session.
///
/// A free function (rather than an `&self` method) so callers that need a
/// simultaneous `&mut` borrow of another `App` field — see
/// `App::sync_output_layout` — can call it without borrowing all of `self`.
fn display_task<'a>(
    engine: &'a TaskEngine,
    session: Option<&RunSession>,
    path: &Path,
) -> Option<(&'a Task, bool)> {
    let session = session?;
    let task = engine.module_task(path, *session.first_task.get(path)?)?;
    Some((task, task.id < session.opened_at_task))
}

/// See `App::earlier_failure`; free for the same reason as `display_task`.
fn earlier_failure<'a>(
    engine: &'a TaskEngine,
    session: &RunSession,
    path: &Path,
) -> Option<&'a Task> {
    let (shown, _) = display_task(engine, Some(session), path)?;
    engine.failure_before(shown, *session.first_task.get(path)?)
}

/// See `App::run_output_task`; free for the same reason as `display_task`.
fn output_task<'a>(engine: &'a TaskEngine, session: Option<&RunSession>) -> Option<&'a Task> {
    let session = session?;
    let path = &session.modules.get(session.cursor)?.path;
    earlier_failure(engine, session, path)
        .filter(|t| session.failed_output == Some(t.id))
        .or_else(|| display_task(engine, Some(session), path).map(|(t, _)| t))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::{Module, ModuleKind};
    use std::path::PathBuf;
    use std::time::Instant;

    fn test_app() -> App {
        let root = PathBuf::from("/tmp/rug-test");
        let modules = vec![Module {
            path: root.join("app"),
            display_name: "app".to_string(),
            kind: ModuleKind::Root,
        }];
        let config = Config {
            binary: "terraform".to_string(),
            parallelism: 1,
            ignore_dirs: Vec::new(),
            show_library_modules: false,
            ..Default::default()
        };

        App::new(config, root, modules)
    }

    fn push_plan_task(app: &mut App, id: usize) {
        let module = &app.modules[0];
        app.engine.tasks.push(Task {
            id,
            module_path: module.path.clone(),
            module_name: module.display_name.clone(),
            command: "plan".to_string(),
            status: TaskStatus::Success,
            output_lines: Vec::new(),
            started_at: Some(Instant::now()),
            finished_at: Some(Instant::now()),
            plan_output: None,
            targets: Vec::new(),
            apply_plan: None,
            resource_counts: None,
            cancel_handle: None,
            origin: Origin::User,
        });
    }

    fn multi_module_app(n: usize) -> App {
        let root = PathBuf::from("/tmp/rug-test-multi");
        let modules: Vec<Module> = (0..n)
            .map(|i| Module {
                path: root.join(format!("m{i}")),
                display_name: format!("m{i}"),
                kind: ModuleKind::Root,
            })
            .collect();
        let config = Config {
            binary: "terraform".to_string(),
            parallelism: 1,
            ignore_dirs: Vec::new(),
            show_library_modules: false,
            ..Default::default()
        };
        App::new(config, root, modules)
    }

    #[test]
    fn enter_run_resumes_same_set_and_forks_on_change() {
        let mut app = multi_module_app(3);

        // Enter Run for modules {0,1}.
        app.multi_select = vec![0, 1];
        app.enter_run();
        assert_eq!(app.screen, Screen::Run);
        assert_eq!(app.session.as_ref().unwrap().modules.len(), 2);

        // Dirty the board state, go back, re-enter with the same set → RESUME
        // (board state preserved, no fresh session).
        app.session.as_mut().unwrap().cursor = 1;
        app.session.as_mut().unwrap().selected = vec![0];
        app.screen = Screen::Select;
        app.enter_run();
        assert_eq!(app.screen, Screen::Run);
        assert_eq!(app.session.as_ref().unwrap().cursor, 1);
        assert_eq!(app.session.as_ref().unwrap().selected, vec![0]);
        assert_eq!(app.session.as_ref().unwrap().modules.len(), 2);

        // Change the target set → FRESH session (board state reset).
        app.screen = Screen::Select;
        app.multi_select = vec![0, 1, 2];
        app.enter_run();
        assert_eq!(app.session.as_ref().unwrap().cursor, 0);
        assert!(app.session.as_ref().unwrap().selected.is_empty());
        assert_eq!(app.session.as_ref().unwrap().modules.len(), 3);
    }

    /// The range-select anchor outlives filter changes: with a filter that
    /// matches nothing, Ctrl+Space must be a no-op, not an out-of-range slice.
    #[test]
    fn range_select_with_stale_anchor_and_empty_filter_is_noop() {
        let mut app = multi_module_app(3);
        app.selected_module = 2;
        app.toggle_multi_select(); // anchor = 2
        app.filter = "matches-nothing".to_string();
        app.selected_module = 0;

        app.range_select();
        assert_eq!(app.multi_select, vec![2]);
    }

    #[test]
    fn ready_plan_for_task_requires_current_cache_owner() {
        let mut app = test_app();
        let module_path = app.modules[0].path.clone();

        push_plan_task(&mut app, 1);
        push_plan_task(&mut app, 2);
        let handle = crate::plan_cache::PlanHandle::anonymous().unwrap();
        app.engine.plan_cache.register(
            module_path,
            handle,
            app.engine.tasks[1].id,
            Vec::new(),
            Origin::User,
            None,
        );

        assert!(app.ready_plan_for_task(&app.engine.tasks[0]).is_none());
        assert!(app.ready_plan_for_task(&app.engine.tasks[1]).is_some());
    }

    // ── State explorer grouped rows & module targeting ───────────────────────

    fn explorer_with(addrs: &[&str]) -> StateExplorer {
        let resources = addrs
            .iter()
            .map(|a| crate::state::StateResource {
                address: a.to_string(),
                instance: serde_json::json!({}),
            })
            .collect();
        StateExplorer {
            module_idx: 0,
            module_name: "app".to_string(),
            content: StateContent::Resources(resources),
            selected: 0,
            filter: String::new(),
            filter_active: false,
            detail_view: None,
            multi_select: Vec::new(),
            module_select: Vec::new(),
            op_confirm: None,
            op_targets: Vec::new(),
            pending_op: None,
            op_result: None,
            plan_queued_notice: false,
            load_rx: None,
        }
    }

    #[test]
    fn build_explorer_rows_groups_root_first_and_sorts() {
        let ex = explorer_with(&[
            "aws_vpc.main",
            "module.net.null_resource.a",
            "module.app.null_resource.b",
            "module.net.null_resource.c",
        ]);
        assert_eq!(
            ex.rows(),
            vec![
                ExplorerRow::Resource {
                    res_idx: 0,
                    indent: false
                },
                ExplorerRow::ModuleHeader {
                    prefix: "module.app".into(),
                    count: 1
                },
                ExplorerRow::Resource {
                    res_idx: 2,
                    indent: true
                },
                ExplorerRow::ModuleHeader {
                    prefix: "module.net".into(),
                    count: 2
                },
                ExplorerRow::Resource {
                    res_idx: 1,
                    indent: true
                },
                ExplorerRow::Resource {
                    res_idx: 3,
                    indent: true
                },
            ]
        );
    }

    #[test]
    fn build_explorer_rows_filter_prunes_empty_groups_and_adjusts_count() {
        let mut ex = explorer_with(&[
            "module.net.null_resource.alpha",
            "module.net.null_resource.beta",
            "module.app.null_resource.c",
        ]);
        ex.filter = "alpha".to_string();
        // module.app pruned; module.net count drops to the single match.
        assert_eq!(
            ex.rows(),
            vec![
                ExplorerRow::ModuleHeader {
                    prefix: "module.net".into(),
                    count: 1
                },
                ExplorerRow::Resource {
                    res_idx: 0,
                    indent: true
                },
            ]
        );
    }

    #[test]
    fn header_toggle_drops_covered_member() {
        let mut app = test_app();
        app.state_explorer = Some(explorer_with(&[
            "module.net.null_resource.a",
            "module.net.null_resource.b",
        ]));
        // rows: [Header, Res0, Res1]. Select member Res0 first.
        app.state_explorer.as_mut().unwrap().selected = 1;
        app.state_explorer_toggle_select();
        assert_eq!(app.state_explorer.as_ref().unwrap().multi_select, vec![0]);
        // Now select the header — the covered member is dropped.
        app.state_explorer.as_mut().unwrap().selected = 0;
        app.state_explorer_toggle_select();
        let ex = app.state_explorer.as_ref().unwrap();
        assert!(ex.multi_select.is_empty());
        assert_eq!(ex.module_select, vec!["module.net".to_string()]);
    }

    #[test]
    fn target_addresses_dedups_covered_prefixes_and_members() {
        let mut ex = explorer_with(&[
            "aws_vpc.main",
            "module.a.null_resource.m",
            "module.a.module.b.null_resource.n",
        ]);
        ex.module_select = vec!["module.a".into(), "module.a.module.b".into()];
        ex.multi_select = vec![0, 1];
        assert_eq!(
            ex.target_addresses(),
            vec!["module.a".to_string(), "aws_vpc.main".to_string()]
        );
    }

    #[test]
    fn op_targets_taint_expands_module_skipping_data() {
        let mut ex = explorer_with(&[
            "module.net.null_resource.a",
            "module.net.data.aws_ami.u",
            "module.net.null_resource.b",
        ]);
        ex.module_select = vec!["module.net".into()];
        assert_eq!(
            ex.op_targets_for(ExplorerOpKind::Taint),
            vec![
                "module.net.null_resource.a".to_string(),
                "module.net.null_resource.b".to_string(),
            ]
        );
        // Non-taint ops accept the module address itself.
        assert_eq!(
            ex.op_targets_for(ExplorerOpKind::StateRm),
            vec!["module.net".to_string()]
        );
    }

    #[test]
    fn open_detail_noop_on_header() {
        let mut app = test_app();
        app.state_explorer = Some(explorer_with(&["module.net.null_resource.a"]));
        // rows: [Header, Res0]. Cursor on the header → no detail opens.
        app.state_explorer.as_mut().unwrap().selected = 0;
        app.open_resource_detail();
        assert!(app.state_explorer.as_ref().unwrap().detail_view.is_none());
        // On the resource row it opens.
        app.state_explorer.as_mut().unwrap().selected = 1;
        app.open_resource_detail();
        assert!(app.state_explorer.as_ref().unwrap().detail_view.is_some());
    }

    /// The detail view masks sensitive values by default, `toggle_reveal`
    /// shows them, and reveal never outlives the detail view it was set in.
    #[test]
    fn detail_masks_sensitive_until_revealed_and_resets_on_reopen() {
        let mut app = test_app();
        let mut ex = explorer_with(&["random_password.pw"]);
        ex.content = StateContent::Resources(vec![crate::state::StateResource {
            address: "random_password.pw".to_string(),
            instance: serde_json::json!({
                "attributes": {"result": "s3cret", "length": 16},
                "sensitive_attributes": [[{"type": "get_attr", "value": "result"}]]
            }),
        }]);
        app.state_explorer = Some(ex);
        let body = |app: &App| {
            let detail = app.state_explorer.as_ref().unwrap().detail_view.as_ref();
            detail.unwrap().lines.join("\n")
        };

        app.open_resource_detail();
        assert!(!body(&app).contains("s3cret"));
        assert!(body(&app).contains(crate::state::SENSITIVE_PLACEHOLDER));
        assert_eq!(
            app.state_explorer
                .as_ref()
                .unwrap()
                .detail_view
                .as_ref()
                .unwrap()
                .sensitive_count,
            1
        );

        app.resource_detail_toggle_reveal();
        assert!(body(&app).contains("s3cret"));

        app.close_resource_detail();
        app.open_resource_detail();
        assert!(!body(&app).contains("s3cret"));
    }

    // ── Targeted plan/apply threading ─────────────────────────────────────────

    /// App whose engine spawns `echo` (in a real temp dir) instead of a real
    /// binary. `echo` prints the command line back on stdout, so the `-target=`
    /// args a task was spawned with surface in `Task::output_lines` — the only
    /// way to observe them (`Task` doesn't retain `args`).
    fn echo_app_at(dir: PathBuf) -> App {
        let modules = vec![Module {
            path: dir.clone(),
            display_name: "app".to_string(),
            kind: ModuleKind::Root,
        }];
        let config = Config {
            binary: "echo".to_string(),
            parallelism: 1,
            ignore_dirs: Vec::new(),
            show_library_modules: false,
            ..Default::default()
        };
        App::new(config, dir, modules)
    }

    /// Drive the engine to quiescence (like the engine's own queue test).
    async fn drain_engine(app: &mut App) {
        use std::time::Duration;
        let drain = async {
            while app.engine.has_active_tasks() {
                app.engine.next_update().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("engine did not settle within 10s");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn targeted_plan_threads_target_args_and_plan_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = echo_app_at(tmp.path().to_path_buf());
        // rows: [Header(module.net), Res0]; highlight the header → whole-module
        // target.
        app.state_explorer = Some(explorer_with(&["module.net.null_resource.a"]));
        app.state_explorer.as_mut().unwrap().selected = 0;

        app.enqueue_targeted_plan();

        // Metadata (`targets`) is threaded synchronously at enqueue time.
        let id = app.engine.tasks.iter().max_by_key(|t| t.id).unwrap().id;
        assert_eq!(
            app.engine.task(id).unwrap().targets,
            vec!["module.net".to_string()]
        );

        // The `-target=` CLI arg is observable only via echoed output.
        drain_engine(&mut app).await;
        let task = app.engine.task(id).unwrap();
        assert_eq!(task.command, "plan");
        assert!(task
            .output_lines
            .iter()
            .any(|l| l.contains("-target=module.net")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn targeted_apply_runs_batched_and_keeps_cached_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = echo_app_at(tmp.path().to_path_buf());
        let module_path = app.modules[0].path.clone();

        // Pre-register a cached plan entry; a targeted apply must NOT consume it.
        let handle = crate::plan_cache::PlanHandle::anonymous().unwrap();
        app.engine.plan_cache.register(
            module_path.clone(),
            handle,
            99,
            vec!["null_resource.a".into()],
            Origin::User,
            None,
        );
        let before = app.engine.plan_cache.entry_count();

        // Stage a targeted apply for a whole module.
        let mut explorer = explorer_with(&["module.net.null_resource.a"]);
        explorer.op_confirm = Some(ExplorerOpKind::TargetedApply);
        explorer.op_targets = vec!["module.net".to_string()];
        explorer.module_select = vec!["module.net".to_string()];
        app.state_explorer = Some(explorer);

        app.start_op();

        // A single batched apply task; PendingOp is set and selection cleared.
        let id = app.engine.tasks.iter().max_by_key(|t| t.id).unwrap().id;
        assert_eq!(app.engine.task(id).unwrap().command, "apply");
        let ex = app.state_explorer.as_ref().unwrap();
        assert!(ex.pending_op.is_some());
        assert!(ex.module_select.is_empty());

        // The cached plan entry survives (apply ran -target directly, not from it).
        assert_eq!(app.engine.plan_cache.entry_count(), before);

        // Batched form: `-auto-approve -target=…`, in that order.
        drain_engine(&mut app).await;
        assert!(app
            .engine
            .task(id)
            .unwrap()
            .output_lines
            .iter()
            .any(|l| l.contains("-auto-approve -target=module.net")));
    }

    #[test]
    fn apply_confirm_carries_plan_targets() {
        let mut app = test_app();
        let module_path = app.modules[0].path.clone();
        let handle = crate::plan_cache::PlanHandle::anonymous().unwrap();
        app.engine.plan_cache.register(
            module_path,
            handle,
            7,
            vec!["module.net".into(), "null_resource.a".into()],
            Origin::User,
            None,
        );

        app.request_apply_confirm(&[0]);

        let Some(Modal::Confirm(confirm)) = &app.modal else {
            panic!("apply confirm not staged");
        };
        assert_eq!(confirm.kind, ConfirmKind::Apply);
        assert_eq!(
            confirm.targets[0].plan_targets,
            vec!["module.net".to_string(), "null_resource.a".to_string()]
        );
    }

    // ── Explorer operations ──────────────────────────────────────────────────

    /// An app with the explorer open on `addrs`, whose binary is `sh`: `taint`
    /// runs the script `taint` in the module's directory.
    #[cfg(unix)]
    fn taint_app(dir: &Path, taint: &str, addrs: &[&str]) -> App {
        std::fs::write(dir.join("taint"), taint).unwrap();
        let mut app = echo_app_at(dir.to_path_buf());
        app.engine = TaskEngine::new("sh".to_string(), 1);
        app.state_explorer = Some(explorer_with(addrs));
        app.state_explorer.as_mut().unwrap().multi_select = (0..addrs.len()).collect();
        app.request_op_confirm(ExplorerOpKind::Taint);
        app.start_op();
        app
    }

    /// Run the event loop's part until the operation is over.
    async fn op_entries(app: &mut App) -> Vec<(String, OpOutcome)> {
        let done = async {
            loop {
                app.drain_events();
                let explorer = app.state_explorer.as_mut().unwrap();
                if let Some(result) = explorer.op_result.take() {
                    return result.entries;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), done)
            .await
            .expect("the operation did not end within 10s")
    }

    /// Each address runs as a task of its own and the board shows one earlier
    /// failure at most, so the explorer has to keep the reason of each.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_op_keeps_the_reason_of_every_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let taint = "case $1 in r.a) echo '│ Error: no a' >&2; exit 1;; r.b) exit 1;; esac";
        let mut app = taint_app(tmp.path(), taint, &["r.a", "r.b", "r.c"]);
        assert_eq!(
            op_entries(&mut app).await,
            vec![
                (
                    "r.a".to_string(),
                    OpOutcome::Failed(Some("Error: no a".to_string()))
                ),
                ("r.b".to_string(), OpOutcome::Failed(None)),
                ("r.c".to_string(), OpOutcome::Done),
            ]
        );
    }

    fn pending_op(app: &App) -> Option<&PendingOp> {
        app.state_explorer.as_ref()?.pending_op.as_ref()
    }

    /// Stopping lets the address that is running finish, as terraform would do
    /// anyway, starts no other, and says which ones that leaves.
    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_an_op_reports_what_was_not_done() {
        let tmp = tempfile::tempdir().unwrap();
        let taint = "until [ -e go ]; do sleep 0.01; done";
        let mut app = taint_app(tmp.path(), taint, &["r.a", "r.b", "r.c"]);
        let started = async {
            while app.engine.tasks[0].status != TaskStatus::Running {
                app.drain_events();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let limit = Duration::from_secs(10);
        tokio::time::timeout(limit, started).await.unwrap();

        // Leaving would lose the queue.
        assert!(!app.leave_op() && app.state_explorer.is_some());
        app.stop_op();
        assert!(pending_op(&app).unwrap().can_leave());
        std::fs::write(tmp.path().join("go"), "").unwrap();
        assert_eq!(
            op_entries(&mut app).await,
            vec![
                ("r.a".to_string(), OpOutcome::Done),
                ("r.b".to_string(), OpOutcome::NotDone),
                ("r.c".to_string(), OpOutcome::NotDone),
            ]
        );
        assert_eq!(app.engine.tasks.len(), 1);
    }

    /// A taint that waits behind another task is dropped at once. The engine
    /// sends no event for that, which must not leave the explorer waiting.
    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_an_op_that_waits_its_turn_ends_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _) =
            sh_app_running(tmp.path().to_path_buf(), "echo ready; exec sleep 30").await;
        let mut explorer = explorer_with(&["r.a", "r.b"]);
        explorer.multi_select = vec![0, 1];
        app.state_explorer = Some(explorer);
        app.request_op_confirm(ExplorerOpKind::Taint);
        app.start_op();
        app.stop_op();
        let not_done = |addr: &str| (addr.to_string(), OpOutcome::NotDone);
        assert_eq!(
            op_entries(&mut app).await,
            [not_done("r.a"), not_done("r.b")]
        );
        assert_eq!(app.engine.tasks[0].status, TaskStatus::Running);
    }

    /// A targeted destroy is one command that is on the board: the user can go
    /// there, and it runs on. `C` in the explorer doesn't touch it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_targeted_op_can_be_left_to_the_run_screen() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = echo_multi_app(tmp.path().to_path_buf(), 2);
        app.enqueue_plan(&[0], Origin::User);
        let mut explorer = explorer_with(&["r.a"]);
        explorer.module_idx = 1;
        app.state_explorer = Some(explorer);
        app.request_op_confirm(ExplorerOpKind::TargetedDestroy);
        app.start_op();
        app.stop_op();
        assert!(!pending_op(&app).unwrap().stopped);

        app.follow_op();
        assert!(app.state_explorer.is_none());
        assert_eq!(app.screen, Screen::Run);
        assert_eq!(app.run_cursor_path(), Some(app.modules[1].path.clone()));
        let id = app.run_display_task_id().unwrap();
        assert_eq!(app.engine.task(id).unwrap().command, "destroy");
        drain_engine(&mut app).await;
        assert_eq!(app.engine.task(id).unwrap().status, TaskStatus::Success);
    }

    /// The user starts explorer operations too, so one that need not wait clears
    /// an earlier failure off the row. It is one start however many addresses it
    /// has: a failure of one stays when the next takes the row.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_explorer_op_begins_its_row_anew_once() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_path_buf();
        let mut app = echo_app_at(path.clone());
        app.engine = TaskEngine::new("sh".to_string(), 1);
        app.enter_run();
        // `sh taint r.a` runs the file `taint` in the module's directory.
        std::fs::write(path.join("destroy"), "exit 1").unwrap();
        std::fs::write(path.join("plan"), "until [ -e go ]; do sleep 0.01; done").unwrap();
        std::fs::write(path.join("taint"), "[ $1 != r.a ]").unwrap();
        let failure = |app: &App| {
            let failed = app.earlier_failure(&path);
            failed.map(|t| (t.command.clone(), t.targets.clone()))
        };
        let destroy = ("destroy".to_string(), vec![]);
        let taint = ("taint".to_string(), vec!["r.a".to_string()]);
        let start = |app: &mut App, command: &str, origin: Origin| {
            let ids = app.enqueue_command(command, vec![], &[0], origin);
            app.record_ctl_tasks(&ids);
        };
        let op = |app: &mut App| {
            let mut explorer = explorer_with(&["r.a", "r.b"]);
            explorer.multi_select = vec![0, 1];
            app.state_explorer = Some(explorer);
            app.request_op_confirm(ExplorerOpKind::Taint);
            app.start_op();
        };

        // It waits behind the plan, so the failure from before that stays.
        start(&mut app, "destroy", Origin::Ctl);
        start(&mut app, "plan", Origin::Ctl);
        while app.engine.has_queued(&path) {
            app.drain_events();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(failure(&app), Some(destroy.clone()));
        op(&mut app);
        assert_eq!(failure(&app), Some(destroy.clone()));
        std::fs::write(path.join("go"), "").unwrap();
        op_entries(&mut app).await;
        assert_eq!(failure(&app), Some(taint.clone()), "the later one");

        start(&mut app, "destroy", Origin::Ctl);
        start(&mut app, "plan", Origin::Ctl);
        drain_engine(&mut app).await;
        assert_eq!(failure(&app), Some(destroy));
        op(&mut app);
        assert_eq!(failure(&app), None);
        op_entries(&mut app).await;
        let shown = app.display_task_for(&path).unwrap().0;
        assert_eq!(shown.targets, ["r.b"]);
        assert_eq!(failure(&app), Some(taint));
    }

    // ── Explorer tasks become first-class on the Run board ────────

    /// Multi-module `echo` app; each module lives in a real subdir of `root`.
    fn echo_multi_app(root: PathBuf, n: usize) -> App {
        let modules: Vec<Module> = (0..n)
            .map(|i| {
                let path = root.join(format!("m{i}"));
                std::fs::create_dir_all(&path).unwrap();
                Module {
                    path,
                    display_name: format!("m{i}"),
                    kind: ModuleKind::Root,
                }
            })
            .collect();
        let config = Config {
            binary: "echo".to_string(),
            parallelism: 1,
            ignore_dirs: Vec::new(),
            show_library_modules: false,
            ..Default::default()
        };
        App::new(config, root, modules)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explorer_plan_creates_session_without_switching_screen() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = echo_app_at(tmp.path().to_path_buf());
        assert!(app.session.is_none());
        assert_eq!(app.screen, Screen::Select);

        app.state_explorer = Some(explorer_with(&["module.net.null_resource.a"]));
        app.state_explorer.as_mut().unwrap().selected = 0;
        app.enqueue_targeted_plan();

        // A session was created holding just this module; screen unchanged.
        assert_eq!(app.screen, Screen::Select);
        let path = app.modules[0].path.clone();
        let id = app.engine.tasks.iter().max_by_key(|t| t.id).unwrap().id;
        let session = app.session.as_ref().expect("session created");
        assert_eq!(session.modules.len(), 1);
        assert_eq!(session.modules[0].path, path);
        assert_eq!(app.display_task_for(&path).map(|(t, _)| t.id), Some(id));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explorer_apply_appends_module_and_records_latest() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = echo_multi_app(tmp.path().to_path_buf(), 2);

        // Existing session holding only module 0, with board state set.
        let mut session = RunSession::new(vec![SessionModule {
            module_idx: 0,
            path: app.modules[0].path.clone(),
            name: app.modules[0].display_name.clone(),
            guest: false,
        }]);
        session.cursor = 0;
        session.selected = vec![0];
        app.session = Some(session);

        // Targeted apply on module 1 via the explorer.
        let stage_apply = |app: &mut App| {
            let mut explorer = explorer_with(&["null_resource.a"]);
            explorer.module_idx = 1;
            explorer.op_confirm = Some(ExplorerOpKind::TargetedApply);
            explorer.op_targets = vec!["null_resource.a".to_string()];
            app.state_explorer = Some(explorer);
            app.start_op();
        };
        stage_apply(&mut app);

        let m1 = app.modules[1].path.clone();
        let id = app.engine.tasks.iter().max_by_key(|t| t.id).unwrap().id;
        {
            let session = app.session.as_ref().unwrap();
            assert_eq!(session.modules.len(), 2, "module 1 appended");
            assert_eq!(session.modules[1].path, m1);
            // Earlier cursor/selection indices remain valid after the append.
            assert_eq!(session.cursor, 0);
            assert_eq!(session.selected, vec![0]);
            let shown = app.display_task_for(&m1);
            assert_eq!(shown.map(|(t, prev)| (t.id, prev)), Some((id, false)));
        }

        // Running an op on a module already in the session: no duplicate row,
        // and the new task shows once it is its turn.
        stage_apply(&mut app);
        let id2 = app.engine.tasks.iter().max_by_key(|t| t.id).unwrap().id;
        let session = app.session.as_ref().unwrap();
        assert_eq!(session.modules.len(), 2, "module 1 not duplicated");
        assert_eq!(app.display_task_for(&m1).map(|(t, _)| t.id), Some(id));
        drain_engine(&mut app).await;
        assert_eq!(app.display_task_for(&m1).map(|(t, _)| t.id), Some(id2));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn targeted_ops_carry_targets_full_plan_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = echo_app_at(tmp.path().to_path_buf());

        // Full (untargeted) plan carries an empty target list.
        let ids = app.enqueue_plan(&[0], Origin::User);
        assert!(app.engine.task(ids[0]).unwrap().targets.is_empty());

        // Targeted destroy via the explorer carries the `-target=` addresses.
        let mut explorer = explorer_with(&["module.net.null_resource.a"]);
        explorer.op_confirm = Some(ExplorerOpKind::TargetedDestroy);
        explorer.op_targets = vec!["module.net".to_string()];
        app.state_explorer = Some(explorer);
        app.start_op();
        let id = app.engine.tasks.iter().max_by_key(|t| t.id).unwrap().id;
        assert_eq!(app.engine.task(id).unwrap().command, "destroy");
        assert_eq!(
            app.engine.task(id).unwrap().targets,
            vec!["module.net".to_string()]
        );
    }

    // ── Drag-only output selection ─────────────────────────────────────────

    /// A Run session over `n` modules with some running output attached to
    /// module 0 (the initial cursor), so `run_display_task_id()` resolves.
    fn selection_test_app(n: usize) -> App {
        let mut app = multi_module_app(n);
        app.multi_select = (0..n).collect();
        app.enter_run();
        let path = app.session.as_ref().unwrap().modules[0].path.clone();
        let id = app.engine.tasks.len();
        app.engine.tasks.push(Task {
            id,
            module_path: path.clone(),
            module_name: "m0".to_string(),
            command: "apply".to_string(),
            status: TaskStatus::Running,
            output_lines: vec!["hello world".to_string(), "second line".to_string()],
            started_at: Some(Instant::now()),
            finished_at: None,
            plan_output: None,
            targets: Vec::new(),
            apply_plan: None,
            resource_counts: None,
            cancel_handle: None,
            origin: Origin::User,
        });
        app.session.as_mut().unwrap().first_task.insert(path, id);
        app
    }

    #[test]
    fn click_arms_but_does_not_select() {
        let mut app = selection_test_app(1);
        let pos = SelPos { line: 0, ch: 0 };

        app.run_selection_arm(pos);
        let session = app.session.as_ref().unwrap();
        assert!(session.selection.is_none(), "a plain press must not select");
        assert!(
            session.pending_sel.is_some(),
            "press should arm a pending anchor"
        );

        assert!(app.run_discard_pending_sel(), "pending anchor existed");
        assert!(app.session.as_ref().unwrap().pending_sel.is_none());
    }

    #[test]
    fn drag_materializes_selection() {
        let mut app = selection_test_app(1);
        let pos = SelPos { line: 0, ch: 0 };
        let pos2 = SelPos { line: 0, ch: 3 };

        app.run_selection_arm(pos);
        assert!(app.run_selection_begin_from_pending());
        {
            let sel = app
                .session
                .as_ref()
                .unwrap()
                .selection
                .expect("selection created");
            assert!(sel.dragging);
            assert_eq!(sel.anchor, pos);
            assert_eq!(sel.head, pos);
        }
        assert!(app.session.as_ref().unwrap().pending_sel.is_none());

        app.run_selection_drag(pos2);
        app.run_selection_end();

        let sel = app
            .session
            .as_ref()
            .unwrap()
            .selection
            .expect("non-empty drag retains its selection");
        assert!(!sel.dragging);
        assert_eq!(sel.head, pos2);
    }

    #[test]
    fn click_deselects_existing() {
        let mut app = selection_test_app(1);
        let pos = SelPos { line: 0, ch: 0 };
        let pos2 = SelPos { line: 0, ch: 3 };

        app.run_selection_arm(pos);
        app.run_selection_begin_from_pending();
        app.run_selection_drag(pos2);
        app.run_selection_end();
        assert!(app.session.as_ref().unwrap().selection.is_some());

        // A fresh press elsewhere clears the old selection outright.
        app.run_selection_arm(SelPos { line: 1, ch: 0 });
        assert!(app.session.as_ref().unwrap().selection.is_none());
        assert!(app.session.as_ref().unwrap().pending_sel.is_some());
    }

    #[test]
    fn empty_drag_drops_selection() {
        let mut app = selection_test_app(1);
        let pos = SelPos { line: 0, ch: 0 };

        app.run_selection_arm(pos);
        assert!(app.run_selection_begin_from_pending());
        // No `run_selection_drag` call: the release lands right where it began.
        app.run_selection_end();

        assert!(
            app.session.as_ref().unwrap().selection.is_none(),
            "a zero-length drag must not leave a lingering selection"
        );
    }

    #[test]
    fn cursor_move_clears_pending() {
        let mut app = selection_test_app(2);
        app.run_selection_arm(SelPos { line: 0, ch: 0 });
        assert!(app.session.as_ref().unwrap().pending_sel.is_some());

        assert!(app.run_move_cursor(1));
        assert!(app.session.as_ref().unwrap().pending_sel.is_none());
    }

    #[test]
    fn stale_task_pending() {
        let mut app = selection_test_app(1);
        app.run_selection_arm(SelPos { line: 0, ch: 0 });

        // Simulate the display task changing out from under the pending
        // anchor without going through a cleanup path that would already
        // discard it — `run_selection_begin_from_pending` itself must refuse.
        app.session
            .as_mut()
            .unwrap()
            .pending_sel
            .as_mut()
            .unwrap()
            .task = Some(999_999);

        assert!(!app.run_selection_begin_from_pending());
        assert!(app.session.as_ref().unwrap().selection.is_none());
    }

    // ── Quit and shutdown ──────────────────────────────────────────────────

    /// App whose engine spawns `sh`, with one `sh -c <script>` task pushed
    /// and already past its `echo ready` (so its traps are installed).
    #[cfg(unix)]
    async fn sh_app_running(dir: PathBuf, script: &str) -> (App, usize) {
        let mut app = echo_app_at(dir.clone());
        app.engine = TaskEngine::new("sh".to_string(), 1);
        let id = app.engine.push_task(TaskSpec {
            module_path: dir,
            module_name: "app".to_string(),
            command: "-c".to_string(),
            args: vec![script.to_string()],
            plan_output: None,
            targets: Vec::new(),
            apply_plan: None,
            origin: Origin::User,
        });
        let ready = async {
            while !app
                .engine
                .task(id)
                .unwrap()
                .output_lines
                .iter()
                .any(|l| l == "ready")
            {
                app.engine.next_update().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), ready)
            .await
            .expect("child did not start within 10s");
        (app, id)
    }

    /// Let the engine process events for `window` without expecting it to
    /// settle; used to show a task is *still* in a given state.
    #[cfg(unix)]
    async fn pump(app: &mut App, window: Duration) {
        let _ = tokio::time::timeout(window, async {
            loop {
                app.engine.next_update().await;
            }
        })
        .await;
    }

    /// A refresh can come from `rug ctl` while the user is in the middle of
    /// something: marks, cursor, dialog and explorer stay on their modules
    /// although every index moves.
    #[test]
    fn a_refresh_keeps_everything_on_its_module() {
        let mut app = multi_module_app(4);
        let all = app.modules.clone();
        app.modules = all[1..].to_vec();
        app.multi_select = vec![0, 2];
        app.selected_module = 1;
        app.multi_select_anchor = Some(2);
        app.stage_module_confirm(ConfirmKind::Destroy, &[2]);

        // `m0` appears in front and `m1`, which is marked, goes.
        let new = vec![all[0].clone(), all[2].clone(), all[3].clone()];
        let changes = app.replace_modules(new).unwrap();
        assert_eq!(changes.added, ["m0"]);
        assert_eq!(changes.removed, ["m1"]);
        assert_eq!(app.multi_select, [2]);
        assert_eq!(app.selected_module, 1);
        assert_eq!(app.multi_select_anchor, Some(2));

        app.replace_modules(all).unwrap();
        assert_eq!(app.multi_select, [3]);
        assert_eq!(app.selected_module, 2);
        let Some(Modal::Confirm(confirm)) = &app.modal else {
            panic!("the dialog went away");
        };
        assert_eq!(confirm.targets[0].module_name, "m3");
        assert_eq!(confirm.targets[0].module_idx, 3);
    }

    /// Nothing the user is about to answer disappears from under them: the
    /// refresh is refused and the list stays as it was.
    #[test]
    fn a_refresh_never_takes_away_an_open_dialog_or_explorer() {
        let mut app = multi_module_app(2);
        let in_use = Err(RefreshError::InUse("m1".to_string()));
        let without_m1 = vec![app.modules[0].clone()];

        app.stage_module_confirm(ConfirmKind::Destroy, &[1]);
        assert_eq!(app.replace_modules(without_m1.clone()), in_use);
        assert_eq!(app.modules.len(), 2);
        app.modal = None;

        app.open_state_explorer(1);
        assert_eq!(app.replace_modules(without_m1.clone()), in_use);
        let without_m0 = vec![app.modules[1].clone()];
        app.replace_modules(without_m0).unwrap();
        assert_eq!(app.state_explorer.as_ref().unwrap().module_idx, 0);
    }

    /// Guest rows: lowercase keys pass them by unless marked; refreshing away
    /// every row of the user's leaves them as the session, which `p` reaches.
    #[test]
    fn guests_are_out_of_scope_until_nothing_else_is_left() {
        let mut app = multi_module_app(3);
        app.multi_select = vec![0];
        app.enter_run();
        app.join_session(1, true);
        app.join_session(2, true);
        assert_eq!(app.run_scope_indices(), [0]);
        app.run_board_toggle_all();
        assert_eq!(app.run_scope_indices(), [0, 1, 2]);
        app.run_board_clear();

        app.modules.remove(0);
        app.remap_session();
        let session = app.session.as_ref().unwrap();
        assert!(session.modules.iter().all(|m| !m.guest));
        assert_eq!(app.run_scope_indices(), [0, 1]);
    }

    /// `C` on a guest row stops that row's tasks and no others. From a row of
    /// the user's it leaves guests alone, and marks decide as for any key.
    #[test]
    fn cancel_reaches_the_guest_row_under_the_cursor() {
        let mut app = multi_module_app(3);
        app.multi_select = vec![0, 1];
        app.enter_run();
        app.join_session(2, true);
        assert_eq!(app.run_cancel_indices(), [0, 1]);
        app.run_set_cursor(2);
        assert_eq!(app.run_cancel_indices(), [2]);
        assert_eq!(app.run_scope_indices(), [0, 1]);

        app.session.as_mut().unwrap().selected = vec![1];
        assert_eq!(app.run_cancel_indices(), [1]);
    }

    /// With nothing active, a quit key leaves at once and opens no modal.
    #[test]
    fn quit_with_nothing_active_leaves_immediately() {
        let mut app = echo_app_at(PathBuf::from("/tmp/app"));
        assert!(app.quit_step());
        assert!(app.modal.is_none());
        assert!(!app.engine.is_shutting_down());
    }

    /// The three quit-key presses with a task running, in order and with none
    /// skipped: the first only asks (the task keeps running), the second
    /// interrupts, and only the third SIGKILLs a task that ignored the
    /// interrupt. rug leaves when the task is gone.
    #[cfg(unix)]
    #[tokio::test]
    async fn quit_asks_then_interrupts_then_kills() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, id) = sh_app_running(
            tmp.path().to_path_buf(),
            "trap '' INT; echo ready; sleep 30",
        )
        .await;

        assert!(!app.quit_step());
        assert!(matches!(app.modal, Some(Modal::Quit)));
        assert_eq!(app.engine.task(id).unwrap().status, TaskStatus::Running);
        assert!(!app.shutdown_tick(Instant::now()));

        assert!(!app.quit_step());
        pump(&mut app, Duration::from_millis(300)).await;
        assert_eq!(app.engine.task(id).unwrap().status, TaskStatus::Cancelling);
        // A keyboard quit has no deadline: it waits for the user.
        assert!(app.shutdown_deadline.is_none());
        assert!(!app.shutdown_tick(Instant::now() + SIGNAL_GRACE + KILL_GRACE));
        assert_eq!(app.engine.task(id).unwrap().status, TaskStatus::Cancelling);

        assert!(!app.quit_step());
        drain_engine(&mut app).await;
        assert_eq!(app.engine.task(id).unwrap().status, TaskStatus::Cancelled);
        assert!(app.shutdown_tick(Instant::now()));
    }

    /// Backing out of the Quit modal before confirming leaves the task
    /// untouched and rug running.
    #[cfg(unix)]
    #[tokio::test]
    async fn dismissing_the_quit_modal_cancels_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, id) =
            sh_app_running(tmp.path().to_path_buf(), "echo ready; exec sleep 30").await;

        assert!(!app.quit_step());
        app.modal = None; // Esc
        assert_eq!(app.engine.task(id).unwrap().status, TaskStatus::Running);
        assert!(!app.engine.is_shutting_down());
        assert!(!app.shutdown_tick(Instant::now()));

        app.engine.cancel_task(id);
        drain_engine(&mut app).await;
    }

    /// A signal's shutdown interrupts without asking and is bounded: nothing
    /// is killed before the deadline, a task that ignored the interrupt is
    /// SIGKILLed at it, and `KILL_GRACE` later rug stops waiting regardless.
    #[cfg(unix)]
    #[tokio::test]
    async fn signal_shutdown_kills_at_the_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, id) = sh_app_running(
            tmp.path().to_path_buf(),
            "trap '' INT; echo ready; sleep 30",
        )
        .await;
        let now = Instant::now();
        let deadline = now + SIGNAL_GRACE;

        app.begin_shutdown(deadline);
        assert!(matches!(app.modal, Some(Modal::Quit)));
        assert!(!app.shutdown_tick(now));
        pump(&mut app, Duration::from_millis(300)).await;
        assert_eq!(app.engine.task(id).unwrap().status, TaskStatus::Cancelling);

        // Just short of the deadline: still waiting, still not killed.
        assert!(!app.shutdown_tick(deadline - Duration::from_millis(1)));
        pump(&mut app, Duration::from_millis(300)).await;
        assert_eq!(app.engine.task(id).unwrap().status, TaskStatus::Cancelling);

        // A later signal cannot push the deadline back.
        app.begin_shutdown(deadline + Duration::from_secs(60));
        assert_eq!(app.shutdown_deadline, Some(deadline));

        // Past the deadline but with the task not yet reaped: the kill goes
        // out, and only once KILL_GRACE is also up does rug give up on it.
        assert!(!app.shutdown_tick(deadline));
        assert!(app.shutdown_tick(deadline + KILL_GRACE));

        drain_engine(&mut app).await;
        assert_eq!(app.engine.task(id).unwrap().status, TaskStatus::Cancelled);
        assert!(app.shutdown_tick(now));
    }

    /// A shutdown ends an explorer operation's chain: the address that would
    /// have run next is recorded as cancelled instead of spawning a task
    /// that outlives the quit.
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_stops_a_chained_explorer_op() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut app, _id) =
            sh_app_running(tmp.path().to_path_buf(), "echo ready; exec sleep 30").await;

        app.begin_shutdown(Instant::now() + SIGNAL_GRACE);
        let late = app.push_task_for(
            0,
            "taint",
            vec!["a.b".to_string()],
            None,
            vec![],
            None,
            Origin::User,
        );
        assert_eq!(app.engine.task(late).unwrap().status, TaskStatus::Cancelled);

        drain_engine(&mut app).await;
        assert!(app.shutdown_tick(Instant::now()));
    }

    #[test]
    fn folding_keeps_the_highlight_actionable() {
        let mut app = multi_module_app(2);
        app.modules[0].display_name = "root".into();
        app.modules[1].display_name = "root/nested".into();
        app.selected_module = 1;
        app.decrease_depth();
        assert_eq!(app.target_indices(), vec![0]);
    }

    /// An apply runs the plan its dialog showed or nothing. A plan that
    /// finishes while the dialog is up puts a new dialog up instead — whether
    /// it replaces the shown plan, or there was none — and so does a shown plan
    /// that is gone.
    #[cfg(unix)]
    #[tokio::test]
    async fn apply_confirm_restages_when_the_cached_plan_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        for shown in [Some(vec!["null_resource.x".to_string()]), None] {
            let mut app = echo_app_at(path.clone());
            if let Some(targets) = shown.clone() {
                let handle = PlanHandle::anonymous().unwrap();
                app.engine.plan_cache.register(
                    path.clone(),
                    handle,
                    900,
                    targets,
                    Origin::User,
                    None,
                );
            }
            let plan_id = app.enqueue_plan(&[0], Origin::User)[0];
            app.request_apply_confirm(&[0]);
            drain_engine(&mut app).await;

            app.confirm_execute();
            let Some(Modal::Confirm(c)) = &app.modal else {
                panic!("a changed plan must not be applied unseen ({shown:?})");
            };
            assert!(c.plans_changed);
            assert_eq!(c.targets[0].plan_task, Some(plan_id));
            assert!(c.targets[0].plan_targets.is_empty());
            assert!(app.engine.tasks.iter().all(|t| t.command == "plan"));

            // Confirming what the new dialog shows applies it.
            app.confirm_execute();
            assert!(app.modal.is_none());
            drain_engine(&mut app).await;
            let apply = app.engine.tasks.last().unwrap();
            assert!(apply.output_lines[0].starts_with("apply /dev/fd/"));
        }

        // Shown, then gone: never fall back to an unplanned -auto-approve.
        let mut app = echo_app_at(path.clone());
        app.enqueue_plan(&[0], Origin::User);
        drain_engine(&mut app).await;
        app.request_apply_confirm(&[0]);
        app.engine.plan_cache.clear();
        app.confirm_execute();
        let Some(Modal::Confirm(c)) = &app.modal else {
            panic!("a vanished plan must not become an unplanned apply");
        };
        assert!(c.plans_changed && c.targets[0].plan_task.is_none());
        assert_eq!(app.engine.tasks.len(), 1);
    }

    /// An app whose binary is `sh`: `plan` and `apply` run the files of those
    /// names in the module's directory.
    #[cfg(unix)]
    fn script_app(dir: &Path, plan: &str) -> App {
        std::fs::write(dir.join("plan"), plan).unwrap();
        std::fs::write(dir.join("apply"), "echo applied").unwrap();
        std::fs::write(dir.join("main.tf"), "planned").unwrap();
        let mut app = echo_app_at(dir.to_path_buf());
        app.engine = TaskEngine::new("sh".to_string(), 1);
        app
    }

    #[cfg(unix)]
    fn confirm_dialog(app: &App) -> &PendingConfirm {
        match &app.modal {
            Some(Modal::Confirm(confirm)) => confirm,
            _ => panic!("no confirm dialog"),
        }
    }

    /// A plan has read the files as they are when it starts: an edit while it
    /// waits its turn is in it, one while it runs may not be.
    #[cfg(unix)]
    #[tokio::test]
    async fn files_are_compared_with_those_the_plan_started_from() {
        for (plan, changed) in [("true", false), ("echo edited > main.tf", true)] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = script_app(dir.path(), plan);
            app.enqueue_command("-c", vec!["true".to_string()], &[0], Origin::User);
            app.enqueue_plan(&[0], Origin::User);
            std::fs::write(dir.path().join("main.tf"), "while queued").unwrap();
            drain_engine(&mut app).await;
            app.request_apply_confirm(&[0]);
            assert_eq!(confirm_dialog(&app).targets[0].files_changed, changed);
        }
    }

    /// An edit while the dialog is up brings it back with the warning, once.
    /// The plan stays, and applies whatever happens to the files.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_edit_warns_and_never_blocks_an_apply() {
        for from_ctl in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = script_app(dir.path(), "true");
            app.enqueue_plan(&[0], Origin::User);
            drain_engine(&mut app).await;
            if from_ctl {
                let target = app.request_target(&ConfirmKind::Apply, 0).unwrap();
                app.add_request(ConfirmKind::Apply, vec![target]);
                app.open_oldest_request();
            } else {
                app.request_apply_confirm(&[0]);
            }
            assert!(!confirm_dialog(&app).targets[0].files_changed);

            let config = dir.path().join("main.tf");
            std::fs::write(&config, "edited").unwrap();
            app.confirm_execute();
            let confirm = confirm_dialog(&app);
            assert!(confirm.targets[0].files_changed && !confirm.plans_changed);
            assert_eq!(confirm.request.is_some(), from_ctl);
            assert_eq!(app.engine.tasks.len(), 1, "applied without the warning");

            std::fs::remove_file(&config).unwrap();
            app.confirm_execute();
            assert!(app.modal.is_none());
            drain_engine(&mut app).await;
            let apply = app.engine.tasks.last().unwrap();
            assert_eq!(apply.output_lines, ["applied"]);
            let approved = |r: &Request| matches!(r.state, RequestState::Approved(_));
            assert!(app.requests.iter().all(approved));
        }
    }

    /// `C` escalates to a kill only when nothing else in scope is left to
    /// interrupt, and then through a dialog of its own.
    #[cfg(unix)]
    #[tokio::test]
    async fn second_cancel_spares_cancelling_tasks_until_only_they_remain() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = echo_multi_app(dir.path().to_path_buf(), 2);
        app.engine = TaskEngine::new("sh".to_string(), 2);
        app.multi_select = vec![0, 1];
        app.enter_run();
        let script = "trap '' INT; echo ready; while :; do sleep 0.05; done";
        let ids = app.enqueue_command("-c", vec![script.to_string()], &[0, 1], Origin::User);
        app.record_session_tasks(&ids);
        let ready = async {
            while app.engine.tasks.iter().any(|t| t.output_lines.is_empty()) {
                app.engine.next_update().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), ready)
            .await
            .expect("children did not start within 10s");
        let status = |app: &App, i: usize| app.engine.task(ids[i]).unwrap().status.clone();

        app.request_cancel_run_scope(&[0]);
        app.cancel_staged_tasks();
        assert_eq!(status(&app, 0), TaskStatus::Cancelling);

        // The whole scope: only the untouched task is staged, and task 0
        // outlives the confirmation.
        app.request_cancel_run_scope(&[0, 1]);
        assert!(matches!(&app.modal, Some(Modal::CancelTasks(v)) if *v == vec![ids[1]]));
        app.cancel_staged_tasks();
        pump(&mut app, Duration::from_millis(300)).await;
        assert_eq!(status(&app, 0), TaskStatus::Cancelling);
        assert_eq!(status(&app, 1), TaskStatus::Cancelling);

        // Nothing left to interrupt: the kill dialog, and only then the kill.
        app.request_cancel_run_scope(&[0, 1]);
        assert!(matches!(&app.modal, Some(Modal::KillTasks(v)) if *v == ids));
        app.cancel_staged_tasks();
        drain_engine(&mut app).await;
        assert_eq!(status(&app, 0), TaskStatus::Cancelled);
        assert_eq!(status(&app, 1), TaskStatus::Cancelled);
    }

    /// A queued task waits behind the running one on the row too, and `C`
    /// reaches both. One cancelled before its turn leaves no trace on the row.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_queued_task_never_hides_the_running_one() {
        let dir = tempfile::tempdir().unwrap();
        let trap = "trap 'exit 1' INT; echo ready; while :; do sleep 0.05; done";
        let (mut app, running) = sh_app_running(dir.path().to_path_buf(), trap).await;
        app.multi_select = vec![0];
        app.enter_run();
        let path = app.modules[0].path.clone();
        let shown = |app: &App| app.display_task_for(&path).map(|(t, prev)| (t.id, prev));
        let push = |app: &mut App, script: &str| {
            let ids = app.enqueue_command("-c", vec![script.to_string()], &[0], Origin::User);
            app.record_session_tasks(&ids);
            ids[0]
        };
        assert_eq!(shown(&app), Some((running, true)));

        let queued = push(&mut app, "echo two");
        assert_eq!(shown(&app), Some((running, true)));
        assert_eq!(app.engine.queued_task(&path).map(|t| t.id), Some(queued));

        // Only the queued one goes: the running one is still there to cancel.
        app.engine.cancel_task(queued);
        assert_eq!(shown(&app), Some((running, true)));
        let queued = push(&mut app, "echo three");
        app.request_cancel_run_scope(&[0]);
        assert!(matches!(&app.modal, Some(Modal::CancelTasks(v)) if *v == [running, queued]));
        app.cancel_staged_tasks();
        drain_engine(&mut app).await;
        // What ran stays on the row, even though it is from before the session.
        assert_eq!(shown(&app), Some((running, true)));
        assert_eq!(
            app.engine.task(queued).unwrap().status,
            TaskStatus::Cancelled
        );

        let next = push(&mut app, "echo four");
        assert_eq!(shown(&app), Some((next, false)));
        drain_engine(&mut app).await;
        assert_eq!(shown(&app), Some((next, false)));
    }

    /// A failed task is noted on its row once another has taken it over, until
    /// its command finishes there again or the user moves on.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_earlier_failure_stays_on_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = echo_multi_app(dir.path().to_path_buf(), 2);
        app.engine = TaskEngine::new("sh".to_string(), 1);
        app.multi_select = vec![0, 1];
        app.enter_run();
        let path = app.modules[0].path.clone();
        let script = |name: &str, body: &str| std::fs::write(path.join(name), body).unwrap();
        script("destroy", "echo boom; exit 1");
        script("plan", "echo planned");
        // `sh plan` runs the file `plan` in the module's directory.
        let user = |app: &mut App, command: &str| {
            let ids = app.enqueue_command(command, vec![], &[0], Origin::User);
            app.record_session_tasks(&ids);
            ids[0]
        };
        let ctl = |app: &mut App, command: &str| {
            let ids = app.enqueue_command(command, vec![], &[0], Origin::Ctl);
            app.record_ctl_tasks(&ids);
            ids[0]
        };
        let failure = |app: &App| app.earlier_failure(&path).map(|t| t.id);

        let destroy = user(&mut app, "destroy");
        let plan = ctl(&mut app, "plan");
        drain_engine(&mut app).await;
        assert_eq!(app.run_display_task_id(), Some(plan));
        assert_eq!(failure(&app), Some(destroy));
        assert_eq!(app.run_failed_rows(), [0]);

        // The pane turns to it and back, and not on another row.
        app.run_toggle_failed_output();
        assert_eq!(app.run_display_task_id(), Some(destroy));
        assert_eq!(app.run_output_lines(), ["boom"]);
        app.run_toggle_failed_output();
        assert_eq!(app.run_output_lines(), ["planned"]);
        app.run_toggle_failed_output();
        app.run_move_cursor(1);
        app.run_toggle_failed_output();
        assert_eq!(app.run_display_task_id(), None);
        app.run_move_cursor(-1);
        assert_eq!(app.run_display_task_id(), Some(plan));

        // Other commands leave it. The same one, failed or not, replaces it.
        ctl(&mut app, "plan");
        drain_engine(&mut app).await;
        assert_eq!(failure(&app), Some(destroy));
        let again = ctl(&mut app, "destroy");
        drain_engine(&mut app).await;
        assert_eq!(
            (app.run_display_task_id(), failure(&app)),
            (Some(again), None)
        );
        ctl(&mut app, "plan");
        drain_engine(&mut app).await;
        assert_eq!(failure(&app), Some(again));

        // The user starts something having seen it. Queueing is not that.
        user(&mut app, "plan");
        assert_eq!(failure(&app), None);
        let destroy = user(&mut app, "destroy");
        user(&mut app, "plan");
        drain_engine(&mut app).await;
        let destroys = app.engine.task(destroy).unwrap().status.clone();
        assert_eq!(destroys, TaskStatus::Cancelled, "displaced");
        let destroy = user(&mut app, "destroy");
        user(&mut app, "plan");
        drain_engine(&mut app).await;
        assert_eq!(failure(&app), Some(destroy));
        app.clear_completed_tasks();
        assert_eq!(failure(&app), None);
    }

    /// A task cancelled some other way while the dialog was up must not be
    /// killed by a confirmation that only offered to interrupt it.
    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_confirmation_never_escalates() {
        let dir = tempfile::tempdir().unwrap();
        let script = "trap '' INT; echo ready; while :; do sleep 0.05; done";
        let (mut app, id) = sh_app_running(dir.path().to_path_buf(), script).await;
        app.modal = Some(Modal::CancelTasks(vec![id]));
        app.engine.cancel_task(id);
        app.cancel_staged_tasks();
        pump(&mut app, Duration::from_millis(300)).await;
        assert_eq!(app.engine.task(id).unwrap().status, TaskStatus::Cancelling);
        app.engine.force_shutdown();
        drain_engine(&mut app).await;
    }

    /// The count a confirm dialog shows ignores the filter and reaches into
    /// nested modules and keyed instances; a resource has none.
    #[test]
    fn module_coverage_counts_everything_an_operation_reaches() {
        let mut ex = explorer_with(&[
            "aws_vpc.main",
            "module.net.null_resource.alpha",
            "module.net.null_resource.beta",
            "module.net.module.db.null_resource.c",
            "module.net[\"a\"].null_resource.d",
            "module.net2.null_resource.e",
        ]);
        ex.filter = "alpha".to_string();
        assert_eq!(ex.module_coverage("module.net"), Some(4));
        assert_eq!(ex.module_coverage("module.net.module.db"), Some(1));
        assert_eq!(ex.module_coverage("aws_vpc.main"), None);
    }

    /// Members scattered through the state still group under one sorted
    /// header each, in their original order.
    #[test]
    fn build_explorer_rows_groups_interleaved_members() {
        let ex = explorer_with(&[
            "module.b.null_resource.x",
            "module.a.module.n.null_resource.y",
            "module.b.null_resource.a",
            "aws_vpc.main",
            "module.a.null_resource.z",
        ]);
        let rows: Vec<String> = ex
            .rows()
            .iter()
            .map(|row| match row {
                ExplorerRow::ModuleHeader { prefix, count } => format!("{prefix}={count}"),
                ExplorerRow::Resource { res_idx, .. } => res_idx.to_string(),
            })
            .collect();
        let expected = [
            "3",
            "module.a=1",
            "4",
            "module.a.module.n=1",
            "1",
            "module.b=2",
            "0",
            "2",
        ];
        assert_eq!(rows, expected);
    }

    /// `f` / `F` and `!` see what the board shows as failed: not a module that
    /// failed and is running again.
    #[test]
    fn failed_rows_are_visited_and_marked() {
        let mut app = multi_module_app(5);
        app.multi_select = (0..5).collect();
        app.enter_run();
        // Nothing failed: nothing moves, and no mark is lost.
        app.run_board_toggle();
        app.run_move_to_failed(false);
        app.run_board_mark_failed();
        let s = app.session.as_ref().unwrap();
        assert_eq!((s.cursor, s.selected.clone()), (0, vec![0]));

        let statuses = [
            TaskStatus::Success,
            TaskStatus::Failed,
            TaskStatus::Running,
            TaskStatus::Failed,
            TaskStatus::Cancelled,
        ];
        for (id, status) in statuses.into_iter().enumerate() {
            push_plan_task(&mut app, id);
            let path = app.modules[id].path.clone();
            app.engine.tasks[id].module_path = path;
            app.engine.tasks[id].status = status;
        }
        app.record_session_tasks(&[0, 1, 2, 3, 4]);

        let mut visit = |back| {
            app.run_move_to_failed(back);
            app.session.as_ref().unwrap().cursor
        };
        assert_eq!([visit(false), visit(false), visit(false)], [1, 3, 1]);
        assert_eq!([visit(true), visit(true)], [3, 1]);

        app.run_board_mark_failed();
        let marked = |app: &App| app.session.as_ref().unwrap().selected.clone();
        assert_eq!(marked(&app), [1, 3], "replaces the earlier mark");
        assert_eq!(app.run_scope_indices(), [1, 3]);
        app.run_board_mark_failed();
        assert!(marked(&app).is_empty(), "again to unmark, like `*`");
    }

    /// Pasted text only ever reaches an active filter, without its controls.
    #[test]
    fn paste_goes_to_an_active_filter_only() {
        let mut app = multi_module_app(3);
        app.paste("dy\r");
        assert!(app.filter.is_empty() && app.modal.is_none());

        app.filter_active = true;
        app.paste("m\x1b[2\r\n");
        assert_eq!(app.filter, "m[2");

        app.filter_active = false;
        app.state_explorer = Some(explorer_with(&["null_resource.a"]));
        app.paste("x");
        assert!(app.state_explorer.as_ref().unwrap().filter.is_empty());
        app.state_explorer.as_mut().unwrap().filter_active = true;
        app.paste("null\n");
        assert_eq!(app.state_explorer.as_ref().unwrap().filter, "null");
        assert_eq!(app.filter, "m[2");

        app.state_explorer = None;

        // The output search takes it only while its field is open.
        app.filter.clear();
        app.enter_run();
        app.paste("p");
        assert!(app.session.as_ref().unwrap().search.is_none());
        app.run_search_open();
        app.paste("er\nr\x1b");
        app.run_search_keep();
        app.paste("or");
        let search = app.session.as_ref().unwrap().search.as_ref();
        assert_eq!(search.unwrap().query, "err");
    }

    #[test]
    fn explorer_esc_clears_the_filter_before_closing() {
        let mut app = test_app();
        let mut explorer = explorer_with(&["null_resource.a", "null_resource.b"]);
        explorer.filter = "b".to_string();
        app.state_explorer = Some(explorer);

        app.state_explorer_back();
        assert_eq!(app.state_explorer.as_ref().unwrap().row_count(), 2);
        app.state_explorer_back();
        assert!(app.state_explorer.is_none());
    }

    /// `x` clears the plan's row, not the plan, so its counts stay on Select.
    #[test]
    fn cached_plan_counts_outlive_the_task_row() {
        let mut app = test_app();
        push_plan_task(&mut app, 1);
        let path = app.modules[0].path.clone();
        app.engine.plan_cache.register(
            path.clone(),
            PlanHandle::anonymous().unwrap(),
            1,
            Vec::new(),
            Origin::User,
            crate::task::parse_counts_from_line("Plan: 0 to add, 0 to change, 2 to destroy."),
        );
        app.clear_completed_tasks();
        assert_eq!(app.ready_plan_counts(&path).unwrap().destroy, 2);
    }

    /// A lock read from old output is offered until something shows it is
    /// gone, and a lock met after that counts again.
    #[test]
    fn a_lock_that_is_gone_is_not_offered_again() {
        let mut app = test_app();
        let start = Instant::now();
        let finish = |app: &mut App, command: &str, status: TaskStatus, lock: Option<&str>| {
            let id = app.engine.tasks.len();
            push_plan_task(app, id);
            let task = app.engine.tasks.last_mut().unwrap();
            task.command = command.to_string();
            task.status = status;
            task.finished_at = Some(start + Duration::from_secs(id as u64));
            if let Some(lock) = lock {
                task.output_lines = vec!["Lock Info:".to_string(), format!("  ID: {lock}")];
            }
            app.detect_lock_from_tasks(0).map(|l| l.id)
        };
        use TaskStatus::{Failed, Success};
        let one = Some("one".to_string());
        assert_eq!(finish(&mut app, "apply", Failed, Some("one")), one);
        // A plan may not have taken the lock, and a failed unlock removed none.
        assert_eq!(finish(&mut app, "plan", Success, None), one);
        assert_eq!(finish(&mut app, "force-unlock", Failed, None), one);
        assert_eq!(finish(&mut app, "force-unlock", Success, None), None);
        let two = Some("two".to_string());
        assert_eq!(finish(&mut app, "plan", Failed, Some("two")), two);
        assert_eq!(finish(&mut app, "apply", Success, None), None);
    }

    /// `U` always answers: with the locks it knows of and how many modules
    /// have none, or by saying that it knows of none.
    #[test]
    fn unlock_says_which_modules_have_no_known_lock() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = echo_multi_app(dir.path().to_path_buf(), 2);
        crate::state::tests::record_backend(&app.modules[0].path, "s3");
        app.request_force_unlock_confirm(&[0, 1]);
        let Some(Modal::NoLock {
            modules,
            local_gone,
        }) = &app.modal
        else {
            panic!("no answer");
        };
        assert_eq!(*modules, ["m0", "m1"]);
        assert!(!local_gone);

        app.modal = None;
        push_plan_task(&mut app, 0);
        let path = app.modules[0].path.clone();
        let task = app.engine.tasks.last_mut().unwrap();
        task.module_path = path;
        task.status = TaskStatus::Failed;
        task.output_lines = vec!["Lock Info:".to_string(), "  ID: one".to_string()];
        app.request_force_unlock_confirm(&[0, 1]);
        let Some(Modal::Confirm(confirm)) = &app.modal else {
            panic!("no unlock dialog");
        };
        assert_eq!((confirm.targets.len(), confirm.without_lock), (1, 1));
        assert_eq!(confirm.targets[0].lock.as_ref().unwrap().id, "one");
    }

    /// `force-unlock` always fails on a local lock, so it is never offered: not
    /// while the lock is held, nor from a plan's output once it is gone, and
    /// that with or without a `backend` block.
    #[cfg(unix)]
    #[test]
    fn a_local_lock_is_shown_but_not_offered() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = echo_multi_app(dir.path().to_path_buf(), 3);
        crate::state::tests::record_backend(&app.modules[2].path, "s3");
        let blocked = |app: &mut App, idx: usize| {
            push_plan_task(app, idx);
            let path = app.modules[idx].path.clone();
            let task = app.engine.tasks.last_mut().unwrap();
            task.module_path = path;
            task.status = TaskStatus::Failed;
            task.output_lines = vec!["Lock Info:".to_string(), "  ID: seen".to_string()];
        };
        blocked(&mut app, 0);
        let path = app.modules[0].path.clone();
        let holder = crate::lock::tests::Holder::lock(&path);

        app.request_force_unlock_confirm(&[0, 1]);
        let Some(Modal::HeldLock { held, without_lock }) = app.modal.take() else {
            panic!("no local lock dialog");
        };
        assert_eq!((held.len(), without_lock), (1, 1));
        assert!(matches!(&held[0].1, HeldLock::Local(lock) if lock.id == "local-1"));

        // Next to a lock that can be removed, it is counted.
        blocked(&mut app, 2);
        app.request_force_unlock_confirm(&[0, 1, 2]);
        let Some(Modal::Confirm(confirm)) = app.modal.take() else {
            panic!("no unlock dialog");
        };
        assert_eq!(confirm.targets.len(), 1);
        assert_eq!(confirm.targets[0].module_idx, 2);
        assert_eq!((confirm.without_lock, confirm.held_locks), (1, 1));

        drop(holder);
        for block in [false, true] {
            if block {
                crate::state::tests::record_backend(&path, "local");
            }
            app.request_force_unlock_confirm(&[0]);
            let modal = app.modal.take();
            assert!(
                matches!(
                    modal,
                    Some(Modal::NoLock {
                        local_gone: true,
                        ..
                    })
                ),
                "backend block: {block}"
            );
        }
    }

    /// A Postgres lock belongs to its holder's session: `force-unlock` says it
    /// worked, and the lock is still there. So it is shown, never offered, and
    /// only while the module's last task is the one that met it.
    #[test]
    fn a_postgres_lock_is_shown_but_not_offered() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = echo_multi_app(dir.path().to_path_buf(), 2);
        let path = app.modules[0].path.clone();
        crate::state::tests::record_backend(&path, "pg");
        let start = Instant::now();
        let finish = |app: &mut App, status: TaskStatus, output: &[&str]| {
            let id = app.engine.tasks.len();
            push_plan_task(app, 0);
            let task = app.engine.tasks.last_mut().unwrap();
            task.id = id;
            task.module_path = path.clone();
            task.status = status;
            task.finished_at = Some(start + Duration::from_secs(id as u64));
            task.output_lines = output.iter().map(|l| l.to_string()).collect();
        };

        finish(&mut app, TaskStatus::Failed, &["Lock Info:", "  ID: mine"]);
        app.request_force_unlock_confirm(&[0, 1]);
        let Some(Modal::HeldLock { held, without_lock }) = app.modal.take() else {
            panic!("no dialog for a lock that can't be removed");
        };
        assert!(matches!(held[..], [(_, HeldLock::Postgres)]));
        assert_eq!(without_lock, 1);

        finish(&mut app, TaskStatus::Success, &["No changes."]);
        app.request_force_unlock_confirm(&[0]);
        let modal = app.modal.take();
        assert!(matches!(
            modal,
            Some(Modal::NoLock {
                local_gone: false,
                ..
            })
        ));
    }
}
