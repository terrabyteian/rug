//! Agent control: what `rug ctl` can ask a running TUI, and the answers.
//!
//! Requests arrive on a channel from the socket listener (`control_socket`)
//! and are answered here, on the event loop's thread, so `App` still has a
//! single owner and needs no lock. The channel is separate from the keyboard's
//! on purpose: the event loop stops reading input once the terminal is gone,
//! and a client waiting on a task has to hear how a shutdown ended.
//!
//! The wire format is one JSON line each way per connection: an `Envelope`
//! around a `Command`, answered by a `Reply`. Only the outer fields of the two
//! are fixed across `PROTOCOL` versions; they are what lets a `rug ctl` that
//! was upgraded under an open TUI say so instead of failing to parse.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

use crate::app::App;
use crate::control_socket::Server;
use crate::plan_cache::PlanEntry;
use crate::task::{Origin, ResourceCounts, Task, TaskStatus};
use crate::util::strip_ansi;

/// Bumped when a change to `Command` or an answer would be misread by the
/// other side.
pub const PROTOCOL: u32 = 1;

/// How many lines of a failed task's output come with the answer to a wait.
const FAILURE_TAIL: usize = 20;

// ── Wire types ───────────────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
pub struct Envelope {
    pub protocol: u32,
    pub command: Command,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    /// Who is there? Answered by the listener itself, so finding the right rug
    /// never waits for an event loop.
    Hello,
    Status,
    Modules,
    Output {
        of: OutputOf,
        /// Only the last this many lines; all of them if `None`.
        tail: Option<usize>,
    },
    Wait {
        ids: Vec<usize>,
        /// Answer with whatever state the tasks are in after this long.
        timeout_secs: Option<u64>,
    },
    /// Plan modules, caching each plan for a later apply.
    Plan {
        modules: Vec<String>,
        /// Also replace a cached plan the user made.
        replace: bool,
        /// Put the first module's output on the screen.
        show: bool,
    },
    /// `init` modules. Never `-upgrade`: that needs the user's `y`.
    Init {
        modules: Vec<String>,
        show: bool,
    },
    /// Interrupt tasks started through `rug ctl`. Never kills.
    Cancel {
        ids: Vec<usize>,
    },
    /// Put a module's output on the screen.
    Show {
        module: String,
    },
}

/// Whose output to return: a task's, or a module's newest task's.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputOf {
    Task(usize),
    Module(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Reply {
    pub protocol: u32,
    pub pid: u32,
    pub version: String,
    pub root: String,
    /// The answer: `StatusInfo`, `ModulesInfo`, `OutputInfo`, `WaitInfo`,
    /// `StartedInfo`, `CancelInfo` or `ShowInfo`, matching the command.
    /// Absent when `error` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Refusal>,
}

/// Why rug did not do what it was asked. `code` is stable, for programs;
/// `message` is for people.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub code: String,
    pub message: String,
}

impl Refusal {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StatusInfo {
    pub binary: String,
    pub modules: usize,
    /// Tasks that have not finished, oldest first.
    pub active: Vec<TaskInfo>,
    /// Cached plans, by module name.
    pub plans: Vec<PlanInfo>,
    /// rug is on its way out and starts nothing new.
    pub shutting_down: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ModulesInfo {
    pub modules: Vec<ModuleInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ModuleInfo {
    pub name: String,
    pub path: String,
    /// The module's newest task, if it has one.
    pub task: Option<TaskInfo>,
    /// The cached plan the next apply would use.
    pub plan: Option<PlanInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskInfo {
    pub id: usize,
    pub module: String,
    pub command: String,
    pub status: TaskStatus,
    /// Who started it: only `ctl` tasks can be cancelled through `rug ctl`.
    pub origin: Origin,
    /// Run time so far, or in total; `None` until the task starts.
    pub seconds: Option<f64>,
    pub changes: Option<ResourceCounts>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<String>,
    /// The end of the output, for a failed task in the answer to a wait.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_tail: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PlanInfo {
    /// Id of the task that made the plan.
    pub id: usize,
    pub module: String,
    /// Who made it: replacing a `user` plan takes `--replace`.
    pub origin: Origin,
    pub age_seconds: u64,
    pub changes: Option<ResourceCounts>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OutputInfo {
    pub task: TaskInfo,
    /// How many lines the task has printed; `lines` may be only the last ones.
    pub total_lines: usize,
    pub lines: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WaitInfo {
    /// The timeout passed with at least one task still active.
    pub timed_out: bool,
    pub tasks: Vec<TaskInfo>,
}

/// The answer to `plan` and `init`.
#[derive(Debug, Serialize, Deserialize)]
pub struct StartedInfo {
    /// One task per module, in the order the modules were given.
    pub tasks: Vec<TaskInfo>,
    /// Why the screen was left alone, when showing was asked for and the user
    /// was busy. The tasks started anyway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_shown: Option<Refusal>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CancelInfo {
    /// Each task as it is after the cancel: `cancelling` until it has stopped.
    pub tasks: Vec<TaskInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ShowInfo {
    /// The task now on the screen.
    pub task: TaskInfo,
}

pub type Answer = Result<Value, Refusal>;

/// One request on its way to the event loop, and where its answer goes.
pub struct Incoming {
    pub command: Command,
    pub answer: oneshot::Sender<Answer>,
}

// ── The event loop's side ────────────────────────────────────────────────────

/// Whether `rug ctl` can reach this TUI, for the help overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlStatus {
    On,
    /// Off, and why.
    Off(String),
}

/// Answers requests for as long as the TUI runs. `None` fields mean control is
/// off, which costs the event loop nothing and never stops rug from starting.
pub struct Control {
    incoming: Option<mpsc::UnboundedReceiver<Incoming>>,
    waiters: Vec<Waiter>,
    server: Option<Server>,
}

/// A client waiting for tasks to finish.
struct Waiter {
    /// The last seen state of each task. A finished one is kept as it was:
    /// `x` can clear its row while the others are still running.
    tasks: Vec<TaskInfo>,
    deadline: Option<Instant>,
    answer: oneshot::Sender<Answer>,
}

impl Control {
    /// Open the socket and start listening, unless the config says not to.
    /// Must run inside the tokio runtime.
    pub fn start(app: &mut App) -> Self {
        let (server, incoming, status) = if app.config.control {
            match Server::start(&app.root) {
                Ok((server, incoming)) => (Some(server), Some(incoming), ControlStatus::On),
                Err(e) => (None, None, ControlStatus::Off(format!("{e:#}"))),
            }
        } else {
            let why = "control = false in rug.toml".to_string();
            (None, None, ControlStatus::Off(why))
        };
        app.control_status = status;
        Self {
            incoming,
            waiters: Vec::new(),
            server,
        }
    }

    /// Answer what has arrived and every wait that is over. Call once per
    /// event-loop pass, right after `App::drain_events` and before any key is
    /// handled: a task that just finished has to be noted here before `x` can
    /// clear it.
    pub fn tick(&mut self, app: &mut App, now: Instant) {
        // Waits first, so one that arrives in this pass is looked at once.
        let mut still_waiting = Vec::new();
        for waiter in self.waiters.drain(..) {
            still_waiting.extend(waiter.poll(app, now));
        }
        self.waiters = still_waiting;

        let Some(incoming) = &mut self.incoming else {
            return;
        };
        while let Ok(Incoming { command, answer }) = incoming.try_recv() {
            let reply = match command {
                Command::Hello => Ok(Value::Null),
                Command::Status => to_answer(&status(app)),
                Command::Modules => to_answer(&modules(app)),
                Command::Output { of, tail } => {
                    output(app, &of, tail).and_then(|out| to_answer(&out))
                }
                Command::Wait { ids, timeout_secs } => match wait_tasks(app, &ids) {
                    Ok(tasks) => {
                        let waiter = Waiter {
                            tasks,
                            // A timeout too long to add is no timeout.
                            deadline: timeout_secs
                                .and_then(|s| now.checked_add(Duration::from_secs(s))),
                            answer,
                        };
                        self.waiters.extend(waiter.poll(app, now));
                        continue;
                    }
                    Err(refusal) => Err(refusal),
                },
                Command::Plan {
                    modules,
                    replace,
                    show,
                } => {
                    let run = Run::Plan { replace };
                    start(app, run, &modules, show, now).and_then(|info| to_answer(&info))
                }
                Command::Init { modules, show } => {
                    start(app, Run::Init, &modules, show, now).and_then(|info| to_answer(&info))
                }
                Command::Cancel { ids } => cancel(app, &ids).and_then(|info| to_answer(&info)),
                Command::Show { module } => {
                    show_module(app, &module, now).and_then(|info| to_answer(&info))
                }
            };
            // The client may have given up; that is its business.
            let _ = answer.send(reply);
        }
    }

    /// Stop listening, once the event loop is done. The last tasks may have
    /// ended after the last `tick`, and process exit would cut off answers
    /// still being written, so this settles both.
    pub fn close(mut self, app: &mut App) {
        self.tick(app, Instant::now());
        // Dropping a waiter tells its client that rug is gone.
        self.waiters.clear();
        self.incoming = None;
        if let Some(server) = self.server.take() {
            server.close();
        }
    }
}

impl Waiter {
    /// Bring the task states up to date; answer and return `None` if the wait
    /// is over, or if nobody is waiting any more.
    fn poll(mut self, app: &App, now: Instant) -> Option<Self> {
        if self.answer.is_closed() {
            return None;
        }
        for seen in self.tasks.iter_mut().filter(|t| !t.status.is_terminal()) {
            match app.engine.task(seen.id) {
                Some(task) => *seen = finished_info(task),
                // `R` cancels queued tasks and clears their rows in one go.
                None => seen.status = TaskStatus::Cancelled,
            }
        }
        let done = self.tasks.iter().all(|t| t.status.is_terminal());
        let timed_out = !done && self.deadline.is_some_and(|d| now >= d);
        if !done && !timed_out {
            return Some(self);
        }
        let _ = self.answer.send(to_answer(&WaitInfo {
            timed_out,
            tasks: self.tasks,
        }));
        None
    }
}

fn to_answer<T: Serialize>(info: &T) -> Answer {
    serde_json::to_value(info).map_err(|e| Refusal::new("internal", e.to_string()))
}

// ── Answers ──────────────────────────────────────────────────────────────────

fn status(app: &App) -> StatusInfo {
    StatusInfo {
        binary: app.config.binary.clone(),
        modules: app.modules.len(),
        active: app.active_tasks().into_iter().map(task_info).collect(),
        plans: app
            .modules
            .iter()
            .filter_map(|m| plan_info(app, &m.path, &m.display_name))
            .collect(),
        shutting_down: app.engine.is_shutting_down(),
    }
}

fn modules(app: &App) -> ModulesInfo {
    ModulesInfo {
        modules: app
            .modules
            .iter()
            .map(|m| ModuleInfo {
                name: m.display_name.clone(),
                path: m.path.to_string_lossy().into_owned(),
                task: newest_task(app, &m.path).map(task_info),
                plan: plan_info(app, &m.path, &m.display_name),
            })
            .collect(),
    }
}

fn output(app: &App, of: &OutputOf, tail: Option<usize>) -> Result<OutputInfo, Refusal> {
    let task = match of {
        OutputOf::Task(id) => app.engine.task(*id).ok_or_else(|| unknown_task(*id))?,
        OutputOf::Module(name) => {
            let module = app
                .modules
                .iter()
                .find(|m| m.display_name == *name)
                .ok_or_else(|| unknown_module(name))?;
            newest_task(app, &module.path)
                .ok_or_else(|| Refusal::new("no_task", format!("nothing has run in {name}")))?
        }
    };
    Ok(OutputInfo {
        task: task_info(task),
        total_lines: task.output_lines.len(),
        lines: last_lines(task, tail.unwrap_or(usize::MAX)),
    })
}

/// What `start` runs.
#[derive(Debug, Clone, Copy)]
enum Run {
    Plan { replace: bool },
    Init,
}

/// Start `plan` or `init` in every named module, or in none of them: any name
/// that is unknown, or any module that cannot take the task, refuses the
/// whole command.
fn start(
    app: &mut App,
    run: Run,
    names: &[String],
    show: bool,
    now: Instant,
) -> Result<StartedInfo, Refusal> {
    refuse_if_shutting_down(app)?;
    let targets = resolve(app, names)?;
    for &idx in &targets {
        let module = &app.modules[idx];
        // Pushing a task displaces the one queued, which may be the user's.
        if app.engine.has_queued(&module.path) {
            return Err(Refusal::new(
                "busy",
                format!(
                    "{} already has a task waiting to run; wait for it to start",
                    module.display_name
                ),
            ));
        }
        if matches!(run, Run::Plan { replace: false }) && user_plan(app, &module.path) {
            return Err(Refusal::new(
                "user_plan",
                format!(
                    "the plan for {} is the user's; ask them before replacing it, \
                     then plan again with --replace",
                    module.display_name
                ),
            ));
        }
    }

    let ids = match run {
        Run::Plan { .. } => app.enqueue_plan(&targets, Origin::Ctl),
        Run::Init => app.enqueue_command("init", Vec::new(), &targets, Origin::Ctl),
    };
    app.record_ctl_tasks(&ids);

    let mut not_shown = None;
    if show {
        match app.view_busy(now) {
            Some(why) => not_shown = Some(view_busy(why)),
            None => app.show_module(targets[0]),
        }
    }
    Ok(StartedInfo {
        tasks: ids
            .iter()
            .filter_map(|&id| app.engine.task(id))
            .map(task_info)
            .collect(),
        not_shown,
    })
}

/// Whether the plan cached for a module, or one still being made for it,
/// came from the user. A plan of theirs that is running counts: it would be
/// replaced as surely, just later.
fn user_plan(app: &App, path: &Path) -> bool {
    let cached = app.engine.plan_cache.get(path);
    cached.is_some_and(|entry| entry.origin == Origin::User)
        || app.engine.tasks.iter().any(|t| {
            t.module_path == path
                && t.command == "plan"
                && t.origin == Origin::User
                && !t.status.is_terminal()
        })
}

/// Interrupt the tasks, all of them or none: each must be one `rug ctl`
/// started. A task already being interrupted, or already done, is left alone:
/// a second cancel would SIGKILL it, and only the user does that.
fn cancel(app: &mut App, ids: &[usize]) -> Result<CancelInfo, Refusal> {
    for &id in ids {
        let task = app.engine.task(id).ok_or_else(|| unknown_task(id))?;
        if task.origin != Origin::Ctl {
            return Err(Refusal::new(
                "not_ctl",
                format!("task {id} was started in the TUI; only the user can cancel it"),
            ));
        }
    }
    for &id in ids {
        let active = app
            .engine
            .task(id)
            .is_some_and(|t| !t.status.is_terminal() && t.status != TaskStatus::Cancelling);
        if active {
            app.engine.cancel_task(id);
        }
    }
    Ok(CancelInfo {
        tasks: ids
            .iter()
            .filter_map(|&id| app.engine.task(id))
            .map(task_info)
            .collect(),
    })
}

fn show_module(app: &mut App, name: &str, now: Instant) -> Result<ShowInfo, Refusal> {
    let idx = resolve(app, std::slice::from_ref(&name.to_string()))?[0];
    let path = app.modules[idx].path.clone();
    if newest_task(app, &path).is_none() {
        return Err(Refusal::new(
            "no_task",
            format!("nothing has run in {name}, so there is no output to show"),
        ));
    }
    if let Some(why) = app.view_busy(now) {
        return Err(view_busy(why));
    }
    app.show_module(idx);
    let shown = app.display_task_for(&path).map(|(t, _)| t);
    let task = shown
        .or_else(|| newest_task(app, &path))
        .map(task_info)
        .ok_or_else(|| Refusal::new("internal", "the task went away"))?;
    Ok(ShowInfo { task })
}

fn view_busy(why: &str) -> Refusal {
    Refusal::new(
        "view_busy",
        format!("left the screen alone: {why}; try again shortly"),
    )
}

fn refuse_if_shutting_down(app: &App) -> Result<(), Refusal> {
    if app.engine.is_shutting_down() {
        return Err(Refusal::new(
            "shutting_down",
            "rug is shutting down and starts nothing new",
        ));
    }
    Ok(())
}

/// Indices into `app.modules` for exact names, in the order given and without
/// repeats. Resolved per request: indices shift when the list is refreshed.
fn resolve(app: &App, names: &[String]) -> Result<Vec<usize>, Refusal> {
    if names.is_empty() {
        return Err(Refusal::new("bad_request", "no modules given"));
    }
    let mut targets = Vec::new();
    for name in names {
        let idx = app
            .modules
            .iter()
            .position(|m| m.display_name == *name)
            .ok_or_else(|| unknown_module(name))?;
        if !targets.contains(&idx) {
            targets.push(idx);
        }
    }
    Ok(targets)
}

/// The tasks a wait is for, or why it cannot start.
fn wait_tasks(app: &App, ids: &[usize]) -> Result<Vec<TaskInfo>, Refusal> {
    ids.iter()
        .map(|&id| {
            let task = app.engine.task(id).ok_or_else(|| unknown_task(id))?;
            Ok(finished_info(task))
        })
        .collect()
}

fn unknown_task(id: usize) -> Refusal {
    Refusal::new(
        "unknown_task",
        format!("no task {id}: it never existed, or was cleared in the TUI"),
    )
}

fn unknown_module(name: &str) -> Refusal {
    Refusal::new(
        "unknown_module",
        format!("no module named {name}; names are as `rug ctl modules` prints them"),
    )
}

/// The latest task for a module, whichever session it belongs to. Ids only
/// ever go up.
fn newest_task<'a>(app: &'a App, path: &Path) -> Option<&'a Task> {
    app.engine
        .tasks
        .iter()
        .filter(|t| t.module_path == path)
        .max_by_key(|t| t.id)
}

fn plan_info(app: &App, path: &Path, name: &str) -> Option<PlanInfo> {
    let entry: &PlanEntry = app.engine.plan_cache.get(path)?;
    Some(PlanInfo {
        id: entry.task_id,
        module: name.to_string(),
        origin: entry.origin,
        age_seconds: entry.created_at.elapsed().as_secs(),
        // Gone if the task's row was cleared; the plan is still good.
        changes: app.engine.task(entry.task_id).and_then(changes),
        targets: entry.targets.clone(),
    })
}

fn changes(task: &Task) -> Option<ResourceCounts> {
    task.resource_counts.clone().filter(|c| c.has_summary)
}

fn task_info(task: &Task) -> TaskInfo {
    TaskInfo {
        id: task.id,
        module: task.module_name.clone(),
        command: task.command.clone(),
        status: task.status.clone(),
        origin: task.origin,
        seconds: task.elapsed().map(|d| d.as_secs_f64()),
        changes: changes(task),
        targets: task.targets.clone(),
        output_tail: Vec::new(),
    }
}

/// `task_info`, with the end of the output if the task failed.
fn finished_info(task: &Task) -> TaskInfo {
    let mut info = task_info(task);
    if task.status == TaskStatus::Failed {
        info.output_tail = last_lines(task, FAILURE_TAIL);
    }
    info
}

/// The last `n` lines of a task's output as plain text: what a provider prints
/// must not reach the client's terminal as escape sequences.
fn last_lines(task: &Task, n: usize) -> Vec<String> {
    let skip = task.output_lines.len().saturating_sub(n);
    task.output_lines[skip..]
        .iter()
        .map(|l| strip_ansi(l))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::module::{Module, ModuleKind};
    use std::path::PathBuf;

    /// A `Control` with a channel instead of a socket behind it.
    fn control() -> (Control, mpsc::UnboundedSender<Incoming>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let control = Control {
            incoming: Some(rx),
            waiters: Vec::new(),
            server: None,
        };
        (control, tx)
    }

    fn app(names: &[&str]) -> App {
        let root = PathBuf::from("/r");
        let modules = names
            .iter()
            .map(|n| Module {
                path: root.join(n),
                display_name: n.to_string(),
                kind: ModuleKind::Root,
            })
            .collect();
        App::new(Config::default(), root, modules)
    }

    fn push(app: &mut App, module: &str, status: TaskStatus, lines: &[&str]) -> usize {
        let id = app.engine.tasks.len();
        let done = status.is_terminal();
        app.engine.tasks.push(Task {
            id,
            module_path: app.root.join(module),
            module_name: module.to_string(),
            command: "plan".to_string(),
            status,
            output_lines: lines.iter().map(|l| l.to_string()).collect(),
            started_at: Some(Instant::now()),
            finished_at: done.then(Instant::now),
            plan_output: None,
            targets: Vec::new(),
            apply_plan: None,
            resource_counts: None,
            cancel_handle: None,
            origin: Origin::User,
        });
        id
    }

    fn send(tx: &mpsc::UnboundedSender<Incoming>, command: Command) -> oneshot::Receiver<Answer> {
        let (answer, rx) = oneshot::channel();
        assert!(tx.send(Incoming { command, answer }).is_ok());
        rx
    }

    fn ask(app: &mut App, command: Command) -> Answer {
        let (mut control, tx) = control();
        let mut rx = send(&tx, command);
        control.tick(app, Instant::now());
        rx.try_recv().expect("answered in one tick")
    }

    fn wait(ids: &[usize], timeout_secs: Option<u64>) -> Command {
        Command::Wait {
            ids: ids.to_vec(),
            timeout_secs,
        }
    }

    fn wait_info(rx: &mut oneshot::Receiver<Answer>) -> WaitInfo {
        serde_json::from_value(rx.try_recv().unwrap().unwrap()).unwrap()
    }

    #[test]
    fn modules_show_their_newest_task() {
        let mut app = app(&["a", "b"]);
        push(&mut app, "a", TaskStatus::Success, &[]);
        let newest = push(&mut app, "a", TaskStatus::Failed, &[]);

        let answer = ask(&mut app, Command::Modules).unwrap();
        let info: ModulesInfo = serde_json::from_value(answer).unwrap();
        assert_eq!(info.modules[0].task.as_ref().unwrap().id, newest);
        assert_eq!(info.modules[0].path, "/r/a");
        assert!(info.modules[1].task.is_none());
    }

    #[test]
    fn status_lists_active_tasks_and_cached_plans() {
        use crate::plan_cache::PlanHandle;

        let mut app = app(&["a", "b"]);
        let planned = push(
            &mut app,
            "a",
            TaskStatus::Success,
            &["Plan: 1 to add, 0 to change, 0 to destroy."],
        );
        app.engine.tasks[planned].resource_counts =
            crate::task::parse_counts_from_line("Plan: 1 to add, 0 to change, 0 to destroy.");
        let running = push(&mut app, "b", TaskStatus::Running, &[]);
        let path = app.root.join("a");
        app.engine.plan_cache.register(
            path,
            PlanHandle::anonymous().unwrap(),
            planned,
            Vec::new(),
            Origin::User,
        );

        let info: StatusInfo =
            serde_json::from_value(ask(&mut app, Command::Status).unwrap()).unwrap();
        assert_eq!(info.active.len(), 1);
        assert_eq!(info.active[0].id, running);
        assert_eq!(info.plans.len(), 1);
        assert_eq!(
            (info.plans[0].id, info.plans[0].module.as_str()),
            (planned, "a")
        );
        assert_eq!(info.plans[0].changes.as_ref().unwrap().add, 1);

        // Clearing the row loses the counts, not the plan.
        app.clear_completed_tasks();
        let info: StatusInfo =
            serde_json::from_value(ask(&mut app, Command::Status).unwrap()).unwrap();
        assert!(info.plans[0].changes.is_none());
    }

    /// Output reaches the client as plain text, cut from the front.
    #[test]
    fn output_is_plain_text_and_tailed() {
        let mut app = app(&["a"]);
        let lines = ["one", "\x1b[32mtwo\x1b[0m", "th\x1b]52;c;aGk=\x07ree"];
        let id = push(&mut app, "a", TaskStatus::Success, &lines);

        for of in [OutputOf::Task(id), OutputOf::Module("a".into())] {
            let answer = ask(&mut app, Command::Output { of, tail: Some(2) }).unwrap();
            let info: OutputInfo = serde_json::from_value(answer).unwrap();
            assert_eq!(info.lines, ["two", "three"]);
            assert_eq!(info.total_lines, 3);
        }
    }

    #[test]
    fn unknown_names_are_refused_with_a_code() {
        let mut app = app(&["apps/api"]);
        let output = |of| Command::Output { of, tail: None };
        let mut code = |command| ask(&mut app, command).unwrap_err().code;

        // A name is matched whole, never as a substring.
        assert_eq!(
            code(output(OutputOf::Module("api".into()))),
            "unknown_module"
        );
        assert_eq!(code(output(OutputOf::Module("apps/api".into()))), "no_task");
        assert_eq!(code(output(OutputOf::Task(7))), "unknown_task");
        assert_eq!(code(wait(&[7], None)), "unknown_task");
    }

    #[test]
    fn wait_answers_once_every_task_is_done() {
        let mut app = app(&["a", "b"]);
        let a = push(&mut app, "a", TaskStatus::Running, &[]);
        let b = push(&mut app, "b", TaskStatus::Running, &["boom"]);
        let (mut control, tx) = control();
        let mut rx = send(&tx, wait(&[a, b], None));

        control.tick(&mut app, Instant::now());
        assert!(rx.try_recv().is_err());

        // `x` clears a finished row while the other task still runs: the wait
        // keeps what it saw.
        app.engine.tasks[a].status = TaskStatus::Success;
        control.tick(&mut app, Instant::now());
        app.clear_completed_tasks();
        assert!(rx.try_recv().is_err());

        app.engine.tasks[0].status = TaskStatus::Failed;
        control.tick(&mut app, Instant::now());
        let info = wait_info(&mut rx);
        assert!(!info.timed_out);
        assert_eq!(info.tasks[0].status, TaskStatus::Success);
        assert_eq!(info.tasks[1].status, TaskStatus::Failed);
        assert_eq!(info.tasks[1].output_tail, ["boom"]);
    }

    /// `R` cancels a queued task and removes its row before the next tick.
    #[test]
    fn a_task_reset_away_counts_as_cancelled() {
        let mut app = app(&["a"]);
        let id = push(&mut app, "a", TaskStatus::Pending, &[]);
        let (mut control, tx) = control();
        let mut rx = send(&tx, wait(&[id], None));
        control.tick(&mut app, Instant::now());
        app.engine.tasks.clear();
        control.tick(&mut app, Instant::now());
        assert_eq!(wait_info(&mut rx).tasks[0].status, TaskStatus::Cancelled);
    }

    #[test]
    fn wait_times_out_with_the_current_state() {
        let mut app = app(&["a"]);
        let id = push(&mut app, "a", TaskStatus::Running, &[]);
        let (mut control, tx) = control();
        let start = Instant::now();
        let mut rx = send(&tx, wait(&[id], Some(5)));

        control.tick(&mut app, start);
        control.tick(&mut app, start + Duration::from_secs(4));
        assert!(rx.try_recv().is_err());
        control.tick(&mut app, start + Duration::from_secs(5));
        let info = wait_info(&mut rx);
        assert!(info.timed_out);
        assert_eq!(info.tasks[0].status, TaskStatus::Running);
    }

    #[test]
    fn a_wait_nobody_reads_is_dropped() {
        let mut app = app(&["a"]);
        let id = push(&mut app, "a", TaskStatus::Running, &[]);
        let (mut control, tx) = control();
        let rx = send(&tx, wait(&[id], None));
        control.tick(&mut app, Instant::now());
        assert_eq!(control.waiters.len(), 1);
        drop(rx);
        control.tick(&mut app, Instant::now());
        assert!(control.waiters.is_empty());
    }

    /// Leaving answers the waits whose tasks ended with it.
    #[test]
    fn closing_settles_finished_waits() {
        let mut app = app(&["a", "b"]);
        let a = push(&mut app, "a", TaskStatus::Running, &[]);
        let b = push(&mut app, "b", TaskStatus::Running, &[]);
        let (mut control, tx) = control();
        let mut done = send(&tx, wait(&[a], None));
        let mut cut_off = send(&tx, wait(&[b], None));
        control.tick(&mut app, Instant::now());
        app.engine.tasks[a].status = TaskStatus::Cancelled;
        control.close(&mut app);
        assert_eq!(wait_info(&mut done).tasks[0].status, TaskStatus::Cancelled);
        assert_eq!(
            cut_off.try_recv().unwrap_err(),
            oneshot::error::TryRecvError::Closed
        );
    }

    // ── Starting, cancelling and showing ─────────────────────────────────────

    /// Waits on the engine, so every pass of these tests has a deadline.
    const SETTLE: Duration = Duration::from_secs(10);

    /// An app over real module directories in `dir`, run by `sh`: `plan` and
    /// `init` are scripts in each module, so `sh plan -out /dev/fd/N` runs it.
    fn sh_app(dir: &Path, names: &[&str], script: &str) -> App {
        let modules = names
            .iter()
            .map(|n| {
                let path = dir.join(n);
                std::fs::create_dir_all(&path).unwrap();
                for command in ["plan", "init"] {
                    std::fs::write(path.join(command), script).unwrap();
                }
                Module {
                    path,
                    display_name: n.to_string(),
                    kind: ModuleKind::Root,
                }
            })
            .collect();
        let config = Config {
            binary: "sh".to_string(),
            parallelism: 4,
            ..Default::default()
        };
        App::new(config, dir.to_path_buf(), modules)
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn plan(modules: &[&str]) -> Command {
        Command::Plan {
            modules: names(modules),
            replace: false,
            show: false,
        }
    }

    fn started(answer: Answer) -> StartedInfo {
        serde_json::from_value(answer.unwrap()).unwrap()
    }

    fn ids(info: &StartedInfo) -> Vec<usize> {
        info.tasks.iter().map(|t| t.id).collect()
    }

    async fn settle(app: &mut App) {
        let drain = async {
            while app.engine.has_active_tasks() {
                app.engine.next_update().await;
            }
        };
        tokio::time::timeout(SETTLE, drain)
            .await
            .expect("engine did not settle");
    }

    /// Until every task has printed its first line: a trap is in place.
    async fn until_ready(app: &mut App) {
        let ready = async {
            while app.engine.tasks.iter().any(|t| t.output_lines.is_empty()) {
                app.engine.next_update().await;
            }
        };
        tokio::time::timeout(SETTLE, ready)
            .await
            .expect("children did not start");
    }

    /// Drain the engine for `window`, whatever happens in it.
    async fn pump(app: &mut App, window: Duration) {
        let _ = tokio::time::timeout(window, async {
            loop {
                app.engine.next_update().await;
            }
        })
        .await;
    }

    fn rows(app: &App) -> Vec<(String, bool)> {
        let session = app.session.as_ref().expect("a session");
        let rows = session.modules.iter();
        rows.map(|m| (m.name.clone(), m.guest)).collect()
    }

    /// With no session the agent's modules become one, with normal rows, and
    /// the screen stays where it was. Its plans are cached as its own.
    #[cfg(unix)]
    #[tokio::test]
    async fn plan_makes_a_session_when_there_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a", "b"], "echo planned");
        let info = started(ask(&mut app, plan(&["a", "b"])));
        assert!(info.tasks.iter().all(|t| t.origin == Origin::Ctl));
        assert_eq!(
            rows(&app),
            [("a".to_string(), false), ("b".to_string(), false)]
        );
        assert_eq!(app.screen, crate::app::Screen::Select);
        assert_eq!(app.run_scope_indices(), [0, 1]);

        settle(&mut app).await;
        let cached = app.engine.plan_cache.get(&app.modules[0].path).unwrap();
        assert_eq!(
            (cached.task_id, cached.origin),
            (info.tasks[0].id, Origin::Ctl)
        );
    }

    /// In the user's session the agent's module is a guest: lowercase keys
    /// pass it by until it is marked, and it doesn't stop `Enter` resuming.
    #[cfg(unix)]
    #[tokio::test]
    async fn ctl_modules_join_a_users_session_as_guests() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a", "b", "c"], "echo planned");
        app.multi_select = vec![0, 2];
        app.enter_run();
        app.screen = crate::app::Screen::Select;

        let info = started(ask(&mut app, plan(&["b", "a"])));
        let a_row = ("a".to_string(), false);
        let c_row = ("c".to_string(), false);
        let b_guest = ("b".to_string(), true);
        assert_eq!(rows(&app), [a_row, c_row, b_guest]);
        // `a` was already the user's: it stays a normal row, showing the
        // agent's task.
        let session = app.session.as_ref().unwrap();
        assert_eq!(session.latest_task[&app.modules[0].path], info.tasks[1].id);
        assert_eq!(app.run_scope_indices(), [0, 2]);

        // Marked, it is in scope like any other row.
        app.session.as_mut().unwrap().selected = vec![2];
        assert_eq!(app.run_scope_indices(), [1]);
        app.session.as_mut().unwrap().selected.clear();

        app.enter_run();
        assert_eq!(app.screen, crate::app::Screen::Run);
        assert_eq!(rows(&app).len(), 3, "resumed, guest and all");
        settle(&mut app).await;
    }

    /// One bad name, or one module that can't take a task, starts nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_module_refuses_the_whole_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a", "b"], "echo ready; sleep 1");
        let code = |answer: Answer| answer.unwrap_err().code;

        assert_eq!(code(ask(&mut app, plan(&["b", "nope"]))), "unknown_module");
        assert!(app.engine.tasks.is_empty());
        assert!(app.session.is_none());

        // One running in `a` and one waiting behind it: another would
        // displace the one waiting.
        app.enqueue_command("init", Vec::new(), &[0, 0], Origin::User);
        assert!(app.engine.has_queued(&app.modules[0].path));
        assert_eq!(code(ask(&mut app, plan(&["b", "a"]))), "busy");
        let init = Command::Init {
            modules: names(&["a"]),
            show: false,
        };
        assert_eq!(code(ask(&mut app, init)), "busy");
        assert_eq!(app.engine.tasks.len(), 2);

        app.engine.shutdown();
        assert_eq!(code(ask(&mut app, plan(&["b"]))), "shutting_down");
        settle(&mut app).await;
    }

    /// The user's plan, cached or still running, is replaced only on
    /// `--replace`. The agent's own plan needs no such thing.
    #[cfg(unix)]
    #[tokio::test]
    async fn replacing_the_users_plan_takes_replace() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a"], "echo planned");
        let code = |answer: Answer| answer.unwrap_err().code;
        let replace = Command::Plan {
            modules: names(&["a"]),
            replace: true,
            show: false,
        };

        app.enqueue_plan(&[0], Origin::User);
        assert_eq!(code(ask(&mut app, plan(&["a"]))), "user_plan");
        settle(&mut app).await;
        assert_eq!(code(ask(&mut app, plan(&["a"]))), "user_plan");
        assert_eq!(app.engine.tasks.len(), 1);

        started(ask(&mut app, replace));
        settle(&mut app).await;
        let cached = app.engine.plan_cache.get(&app.modules[0].path).unwrap();
        assert_eq!(cached.origin, Origin::Ctl);
        started(ask(&mut app, plan(&["a"])));
        settle(&mut app).await;
    }

    /// An agent interrupts its own tasks, never the user's, and never kills:
    /// asking twice does nothing the second time.
    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_interrupts_only_ctl_tasks_and_never_kills() {
        let dir = tempfile::tempdir().unwrap();
        let script = "trap '' INT; echo ready; while :; do sleep 0.05; done";
        let mut app = sh_app(dir.path(), &["a", "b"], script);
        let ctl = ids(&started(ask(&mut app, plan(&["a"]))))[0];
        let user = app.enqueue_command("init", Vec::new(), &[1], Origin::User)[0];
        until_ready(&mut app).await;
        let status = |app: &App, id| app.engine.task(id).unwrap().status.clone();
        let cancel = |ids: &[usize]| Command::Cancel { ids: ids.to_vec() };

        let refused = ask(&mut app, cancel(&[ctl, user])).unwrap_err();
        assert_eq!(refused.code, "not_ctl");
        assert_eq!(
            ask(&mut app, cancel(&[9])).unwrap_err().code,
            "unknown_task"
        );
        assert_eq!(status(&app, ctl), TaskStatus::Running);

        let info: CancelInfo =
            serde_json::from_value(ask(&mut app, cancel(&[ctl])).unwrap()).unwrap();
        assert_eq!(info.tasks[0].status, TaskStatus::Cancelling);
        // The child ignores SIGINT, so only a SIGKILL would end it.
        ask(&mut app, cancel(&[ctl])).unwrap();
        pump(&mut app, Duration::from_millis(300)).await;
        assert_eq!(status(&app, ctl), TaskStatus::Cancelling);
        assert_eq!(status(&app, user), TaskStatus::Running);

        app.engine.cancel_task(ctl);
        app.engine.cancel_task(user);
        app.engine.cancel_task(user);
        settle(&mut app).await;
    }

    /// A task still waiting for its module is simply dropped.
    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_a_queued_ctl_task_drops_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a"], "echo ready; sleep 0.3");
        app.enqueue_command("init", Vec::new(), &[0], Origin::User);
        let queued = ids(&started(ask(&mut app, plan(&["a"]))))[0];
        let cancel = Command::Cancel { ids: vec![queued] };
        let info: CancelInfo = serde_json::from_value(ask(&mut app, cancel).unwrap()).unwrap();
        assert_eq!(info.tasks[0].status, TaskStatus::Cancelled);
        settle(&mut app).await;
    }

    /// `show` moves the screen only when the user isn't in the middle of
    /// something.
    #[test]
    fn show_leaves_a_busy_user_alone() {
        let mut app = app(&["a", "b"]);
        let show = |m: &str| Command::Show { module: m.into() };
        let id = push(&mut app, "b", TaskStatus::Success, &["done"]);
        assert_eq!(ask(&mut app, show("a")).unwrap_err().code, "no_task");
        assert_eq!(ask(&mut app, show("c")).unwrap_err().code, "unknown_module");

        app.last_input = Some(Instant::now());
        assert_eq!(ask(&mut app, show("b")).unwrap_err().code, "view_busy");
        app.last_input = Instant::now().checked_sub(crate::app::VIEW_QUIET);
        app.modal = Some(crate::app::Modal::Help);
        assert_eq!(ask(&mut app, show("b")).unwrap_err().code, "view_busy");
        app.modal = None;
        app.filter_active = true;
        assert_eq!(ask(&mut app, show("b")).unwrap_err().code, "view_busy");
        app.filter_active = false;
        assert_eq!(app.screen, crate::app::Screen::Select);

        let info: ShowInfo = serde_json::from_value(ask(&mut app, show("b")).unwrap()).unwrap();
        assert_eq!(info.task.id, id);
        assert_eq!(app.screen, crate::app::Screen::Run);
        assert_eq!(app.run_display_task_id(), Some(id));

        app.session.as_mut().unwrap().fullscreen = true;
        assert_eq!(ask(&mut app, show("b")).unwrap_err().code, "view_busy");
    }

    /// `--show` with the user busy still starts the plan, and says the
    /// screen was left alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn plan_show_starts_even_when_the_screen_stays() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a", "b"], "echo planned");
        let plan_show = |m: &str| Command::Plan {
            modules: names(&[m]),
            replace: false,
            show: true,
        };

        app.last_input = Some(Instant::now());
        let info = started(ask(&mut app, plan_show("a")));
        assert_eq!(info.not_shown.unwrap().code, "view_busy");
        assert_eq!(info.tasks.len(), 1);
        assert_eq!(app.screen, crate::app::Screen::Select);

        app.last_input = None;
        let info = started(ask(&mut app, plan_show("b")));
        assert!(info.not_shown.is_none());
        assert_eq!(app.screen, crate::app::Screen::Run);
        assert_eq!(app.run_display_task_id(), Some(info.tasks[0].id));
        settle(&mut app).await;
    }
}
