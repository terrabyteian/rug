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
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{mpsc, oneshot};

use crate::app::{
    App, ConfirmKind, RefreshError, Request, RequestEnd, RequestState, RequestTarget,
};
use crate::control_socket::Server;
use crate::lock::HeldLock;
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
    /// Look for modules again, as `r` does.
    Refresh,
    Output {
        of: OutputOf,
        /// Only the last this many lines; all of them if `None`.
        tail: Option<usize>,
    },
    Wait {
        /// Tasks.
        ids: Vec<usize>,
        /// Requests: wait for the user's answer, and if that is yes, for the
        /// tasks it starts.
        #[serde(default)]
        requests: Vec<usize>,
        /// Answer with whatever state things are in after this long.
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
    /// `init` modules. Never `-upgrade`: that is `InitUpgrade`, which needs
    /// the user's `y`. A command of its own and not a field here, because a
    /// rug that doesn't know a field ignores it and would run a plain `init`.
    Init {
        modules: Vec<String>,
        show: bool,
    },
    /// Ask the user to apply these cached plans, named by the tasks that made
    /// them. Like the three below, this only makes a request.
    Apply {
        plans: Vec<usize>,
    },
    /// Ask the user to destroy modules.
    Destroy {
        modules: Vec<String>,
    },
    /// Ask the user to run `init -upgrade`.
    InitUpgrade {
        modules: Vec<String>,
    },
    /// Ask the user to force-unlock modules.
    Unlock {
        modules: Vec<String>,
    },
    /// Interrupt tasks started through `rug ctl`, and take back requests.
    /// Never kills.
    Cancel {
        ids: Vec<usize>,
        #[serde(default)]
        requests: Vec<usize>,
    },
    /// Put a module's output on the screen.
    Show {
        module: String,
    },
}

/// Whose output to return: a task's, or that of the one a module is at
/// (`ModuleInfo::task`).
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
    /// The answer: `StatusInfo`, `ModulesInfo`, `RefreshInfo`, `OutputInfo`,
    /// `WaitInfo`, `StartedInfo`, `RequestedInfo`, `CancelInfo` or `ShowInfo`,
    /// matching the command.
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
    /// Requests the user has not answered, oldest first.
    #[serde(default)]
    pub requests: Vec<RequestInfo>,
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
    /// The task running in the module, or else the last one that ran.
    pub task: Option<TaskInfo>,
    /// The task waiting for `task` to finish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued: Option<TaskInfo>,
    /// The task that failed before `task`, as the Run board notes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<TaskInfo>,
    /// The cached plan the next apply would use.
    pub plan: Option<PlanInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RefreshInfo {
    /// How many modules there are now.
    pub modules: usize,
    /// Names of the modules that were not in the list before.
    pub added: Vec<String>,
    /// Names of the modules that are not in the list any more.
    pub removed: Vec<String>,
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
    /// The timeout passed with a task still active or a request still open.
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<RequestInfo>,
    /// The tasks waited for, then those the approved requests started.
    pub tasks: Vec<TaskInfo>,
}

/// Something only the user can start, and what became of it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestInfo {
    /// `r3`: what `wait` and `cancel` take.
    pub id: String,
    /// The command it would run: `apply`, `destroy`, `init -upgrade` or
    /// `force-unlock`.
    pub command: String,
    pub modules: Vec<String>,
    /// For an apply: the plan for each of `modules`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plans: Vec<usize>,
    pub state: RequestStatus,
    /// Once approved: the tasks that started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<usize>,
    /// Why it ended without an answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Refusal>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestStatus {
    Open,
    Approved,
    Declined,
    Ended,
}

/// The answer to `apply`, `destroy`, `init --upgrade` and `unlock`: nothing
/// has started yet.
#[derive(Debug, Serialize, Deserialize)]
pub struct RequestedInfo {
    pub request: RequestInfo,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<RequestInfo>,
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

/// A client waiting for tasks to finish, or for the user to answer requests.
struct Waiter {
    requests: Vec<usize>,
    /// Those of `requests` still open when last looked at. An approved one
    /// adds its tasks to `tasks`.
    unanswered: Vec<usize>,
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
        // Nothing starts any more, so nobody can say yes.
        if app.engine.is_shutting_down() {
            app.end_open_requests(RequestEnd::Quit);
        }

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
                Command::Refresh => refresh(app).and_then(|info| to_answer(&info)),
                Command::Output { of, tail } => {
                    output(app, &of, tail).and_then(|out| to_answer(&out))
                }
                Command::Wait {
                    ids,
                    requests,
                    timeout_secs,
                } => match wait_tasks(app, &ids, &requests) {
                    Ok(tasks) => {
                        let waiter = Waiter {
                            unanswered: requests.clone(),
                            requests,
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
                Command::Apply { plans } => {
                    request_apply(app, &plans).and_then(|info| to_answer(&info))
                }
                Command::Destroy { modules } => {
                    request(app, ConfirmKind::Destroy, &modules).and_then(|info| to_answer(&info))
                }
                Command::InitUpgrade { modules } => {
                    request(app, ConfirmKind::InitUpgrade, &modules)
                        .and_then(|info| to_answer(&info))
                }
                Command::Unlock { modules } => request(app, ConfirmKind::ForceUnlock, &modules)
                    .and_then(|info| to_answer(&info)),
                Command::Cancel { ids, requests } => {
                    cancel(app, &ids, &requests).and_then(|info| to_answer(&info))
                }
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
        // Nothing is active by now. This makes the last tick refuse what it
        // would have started, and end the open requests with the reason.
        app.engine.shutdown();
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
        let mut started = Vec::new();
        self.unanswered.retain(|&id| {
            let state = app.request(id).map(|r| &r.state);
            if let Some(RequestState::Approved(ids)) = state {
                started.extend(ids);
            }
            state == Some(&RequestState::Open)
        });
        for id in started {
            if self.tasks.iter().any(|t| t.id == id) {
                continue;
            }
            match app.engine.task(id) {
                Some(task) => self.tasks.push(finished_info(task)),
                // Approved a while ago, and cleared since: how it went is
                // not known, so don't let it pass for a success.
                None => {
                    let _ = self.answer.send(Err(unknown_task(id)));
                    return None;
                }
            }
        }
        for seen in self.tasks.iter_mut().filter(|t| !t.status.is_terminal()) {
            match app.engine.task(seen.id) {
                Some(task) => *seen = finished_info(task),
                // `R` cancels queued tasks and clears their rows in one go.
                None => seen.status = TaskStatus::Cancelled,
            }
        }
        let done = self.unanswered.is_empty() && self.tasks.iter().all(|t| t.status.is_terminal());
        let timed_out = !done && self.deadline.is_some_and(|d| now >= d);
        if !done && !timed_out {
            return Some(self);
        }
        let _ = self.answer.send(to_answer(&WaitInfo {
            timed_out,
            requests: request_infos(app, &self.requests),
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
        requests: app.open_requests().map(request_info).collect(),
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
                task: app.engine.module_task(&m.path, 0).map(task_info),
                queued: app.engine.queued_task(&m.path).map(task_info),
                failed: app.earlier_failure(&m.path).map(task_info),
                plan: plan_info(app, &m.path, &m.display_name),
            })
            .collect(),
    }
}

fn refresh(app: &mut App) -> Result<RefreshInfo, Refusal> {
    let changes = app.refresh_modules().map_err(|e| match e {
        RefreshError::Discovery(why) => Refusal::new(
            "discovery_failed",
            format!("kept the old module list: {why}"),
        ),
        RefreshError::InUse(name) => Refusal::new(
            "view_busy",
            format!(
                "kept the old module list: {name} is gone, but the user has a dialog or \
                 the state explorer open on it; try again once they have closed it"
            ),
        ),
    })?;
    Ok(RefreshInfo {
        modules: app.modules.len(),
        added: changes.added,
        removed: changes.removed,
    })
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
            app.engine
                .module_task(&module.path, 0)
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
        refuse_if_queued(app, idx)?;
        let module = &app.modules[idx];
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

/// Ask the user to apply cached plans. Each id has to be the plan its module's
/// next apply would use, so what the user is asked is what the agent saw.
fn request_apply(app: &mut App, plans: &[usize]) -> Result<RequestedInfo, Refusal> {
    refuse_if_shutting_down(app)?;
    if plans.is_empty() {
        return Err(Refusal::new("bad_request", "no plans given"));
    }
    let mut targets = Vec::new();
    for &id in plans {
        let idx = app.modules.iter().position(|m| {
            let cached = app.engine.plan_cache.get(&m.path);
            cached.is_some_and(|entry| entry.task_id == id)
        });
        let idx = idx.ok_or_else(|| not_cached(app, id))?;
        if !targets.contains(&idx) {
            targets.push(idx);
        }
    }
    add_request(app, ConfirmKind::Apply, &targets)
}

/// Why there is no cached plan with this id.
fn not_cached(app: &App, id: usize) -> Refusal {
    match app.engine.task(id) {
        Some(t) if t.command == "plan" && !t.status.is_terminal() => Refusal::new(
            "plan_running",
            format!("plan {id} has not finished; `rug ctl wait {id}` first"),
        ),
        Some(t) if t.command == "plan" && t.status == TaskStatus::Success => Refusal::new(
            "plan_changed",
            format!(
                "plan {id} is not the cached plan for {} any more; plan it again",
                t.module_name
            ),
        ),
        _ => Refusal::new(
            "unknown_plan",
            format!("no cached plan {id}; `rug ctl status` lists the cached plans"),
        ),
    }
}

/// Ask the user to run `kind` in every named module, or in none of them.
fn request(app: &mut App, kind: ConfirmKind, names: &[String]) -> Result<RequestedInfo, Refusal> {
    refuse_if_shutting_down(app)?;
    let targets = resolve(app, names)?;
    add_request(app, kind, &targets)
}

fn add_request(
    app: &mut App,
    kind: ConfirmKind,
    modules: &[usize],
) -> Result<RequestedInfo, Refusal> {
    let mut targets: Vec<RequestTarget> = Vec::new();
    for &idx in modules {
        refuse_if_queued(app, idx)?;
        if kind == ConfirmKind::ForceUnlock {
            if let Some(lock) = app.held_lock(idx) {
                return Err(held_lock(&app.modules[idx].display_name, &lock));
            }
        }
        targets.push(app.request_target(&kind, idx).ok_or_else(|| {
            let name = &app.modules[idx].display_name;
            Refusal::new(
                "no_lock",
                format!(
                    "rug knows of no state lock on {name}; if there is one, \
                     a plan that fails on it shows it"
                ),
            )
        })?);
    }
    let id = app.add_request(kind, targets);
    let request = app.request(id).map(request_info);
    let request = request.ok_or_else(|| Refusal::new("internal", "the request went away"))?;
    Ok(RequestedInfo { request })
}

fn held_lock(module: &str, lock: &HeldLock) -> Refusal {
    let lock = match lock {
        HeldLock::Local(lock) => lock,
        HeldLock::Postgres => {
            return Refusal::new(
                "postgres_lock",
                format!(
                    "the state of {module} is locked in Postgres, which doesn't say by whom; \
                     force-unlock can't remove that lock, which goes away when the process that \
                     holds it exits"
                ),
            )
        }
    };
    let mut holder = Vec::new();
    let held = lock.held_for(SystemTime::now());
    if !held.is_empty() {
        holder.push(held);
    }
    if !lock.who.is_empty() {
        holder.push(format!("by {}", lock.who));
    }
    let holder = holder.join(" ");
    Refusal::new(
        "local_lock",
        format!(
            "the state of {module} is locked on this machine ({holder}); force-unlock can't \
             remove a local lock, which goes away when the process that holds it exits"
        ),
    )
}

/// Interrupt the tasks and take back the requests, all of them or none. Each
/// task must be one `rug ctl` started. One already being interrupted, or
/// already done, is left alone: a second cancel would SIGKILL it, and only the
/// user does that. A request the user said yes to can't be taken back, and
/// saying so beats leaving the caller to think it was.
fn cancel(app: &mut App, ids: &[usize], requests: &[usize]) -> Result<CancelInfo, Refusal> {
    for &id in ids {
        let task = app.engine.task(id).ok_or_else(|| unknown_task(id))?;
        if task.origin != Origin::Ctl {
            return Err(Refusal::new(
                "not_ctl",
                format!("task {id} was started in the TUI; only the user can cancel it"),
            ));
        }
    }
    for &id in requests {
        let request = app.request(id).ok_or_else(|| unknown_request(id))?;
        if let RequestState::Approved(_) = request.state {
            return Err(Refusal::new(
                "already_approved",
                format!("the user already approved r{id}; cancel its tasks instead"),
            ));
        }
    }
    for &id in requests {
        app.withdraw_request(id);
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
        requests: request_infos(app, requests),
    })
}

fn show_module(app: &mut App, name: &str, now: Instant) -> Result<ShowInfo, Refusal> {
    let idx = resolve(app, std::slice::from_ref(&name.to_string()))?[0];
    let path = app.modules[idx].path.clone();
    if app.engine.module_task(&path, 0).is_none() {
        return Err(Refusal::new(
            "no_task",
            format!("nothing has run in {name}, so there is no output to show"),
        ));
    }
    if let Some(why) = app.view_busy(now) {
        return Err(view_busy(why));
    }
    app.show_module(idx);
    let shown = app.display_task_for(&path);
    let task = shown
        .map(|(t, _)| task_info(t))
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

/// Pushing a task displaces the one queued, which may be the user's.
fn refuse_if_queued(app: &App, idx: usize) -> Result<(), Refusal> {
    let module = &app.modules[idx];
    if app.engine.has_queued(&module.path) {
        return Err(Refusal::new(
            "busy",
            format!(
                "{} already has a task waiting to run; wait for it to start",
                module.display_name
            ),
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
fn wait_tasks(app: &App, ids: &[usize], requests: &[usize]) -> Result<Vec<TaskInfo>, Refusal> {
    for &id in requests {
        app.request(id).ok_or_else(|| unknown_request(id))?;
    }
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

fn unknown_request(id: usize) -> Refusal {
    Refusal::new("unknown_request", format!("no request r{id} in this rug"))
}

fn unknown_module(name: &str) -> Refusal {
    Refusal::new(
        "unknown_module",
        format!(
            "no module named {name}; names are as `rug ctl modules` prints them, and \
             `rug ctl refresh` picks up new ones"
        ),
    )
}

fn plan_info(app: &App, path: &Path, name: &str) -> Option<PlanInfo> {
    let entry: &PlanEntry = app.engine.plan_cache.get(path)?;
    Some(PlanInfo {
        id: entry.task_id,
        module: name.to_string(),
        origin: entry.origin,
        age_seconds: entry.created_at.elapsed().as_secs(),
        changes: entry.changes.clone(),
        targets: entry.targets.clone(),
    })
}

fn request_infos(app: &App, ids: &[usize]) -> Vec<RequestInfo> {
    let requests = ids.iter().filter_map(|&id| app.request(id));
    requests.map(request_info).collect()
}

fn request_info(request: &Request) -> RequestInfo {
    let command = match request.kind {
        ConfirmKind::Apply => "apply",
        ConfirmKind::Destroy => "destroy",
        ConfirmKind::InitUpgrade => "init -upgrade",
        ConfirmKind::ForceUnlock => "force-unlock",
    };
    let (state, tasks, reason) = match &request.state {
        RequestState::Open => (RequestStatus::Open, Vec::new(), None),
        RequestState::Approved(ids) => (RequestStatus::Approved, ids.clone(), None),
        RequestState::Declined => (RequestStatus::Declined, Vec::new(), None),
        RequestState::Ended(end) => (RequestStatus::Ended, Vec::new(), Some(end_reason(end))),
    };
    RequestInfo {
        id: format!("r{}", request.id),
        command: command.to_string(),
        modules: request.targets.iter().map(|t| t.name.clone()).collect(),
        plans: request.targets.iter().filter_map(|t| t.plan_task).collect(),
        state,
        tasks,
        reason,
    }
}

/// What the client hears about a request that ended unanswered.
fn end_reason(end: &RequestEnd) -> Refusal {
    match end {
        RequestEnd::PlanChanged(module) => Refusal::new(
            "plan_changed",
            format!("the cached plan for {module} is not the requested one any more; plan again"),
        ),
        RequestEnd::LockChanged(module) => Refusal::new(
            "lock_changed",
            format!("the lock on {module} is gone, or is another one now"),
        ),
        RequestEnd::ModuleGone(module) => unknown_module(module),
        RequestEnd::Withdrawn => Refusal::new("withdrawn", "taken back with `rug ctl cancel`"),
        RequestEnd::Reset => Refusal::new("reset", "the user reset the session"),
        RequestEnd::Quit => {
            Refusal::new("shutting_down", "rug was closed before the user answered")
        }
    }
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
            requests: Vec::new(),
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
    fn refresh_says_what_changed_and_keeps_the_list_on_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        let add = |name: &str| {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("main.tf"), "").unwrap();
            std::fs::write(dir.join(".terraform.lock.hcl"), "").unwrap();
        };
        let mut app = App::new(Config::default(), root.clone(), Vec::new());
        let mut refresh = || -> Result<RefreshInfo, Refusal> {
            ask(&mut app, Command::Refresh).map(|info| serde_json::from_value(info).unwrap())
        };
        add("a");
        assert_eq!(refresh().unwrap().added, ["a"]);

        add("b");
        std::fs::remove_dir_all(root.join("a")).unwrap();
        let info = refresh().unwrap();
        assert_eq!(info.modules, 1);
        assert_eq!(info.added, ["b"]);
        assert_eq!(info.removed, ["a"]);

        // A project that can't be read is not one without modules.
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(refresh().unwrap_err().code, "discovery_failed");
        assert_eq!(app.modules.len(), 1);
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
        let counts =
            crate::task::parse_counts_from_line("Plan: 1 to add, 0 to change, 0 to destroy.");
        let running = push(&mut app, "b", TaskStatus::Running, &[]);
        let path = app.root.join("a");
        app.engine.plan_cache.register(
            path,
            PlanHandle::anonymous().unwrap(),
            planned,
            Vec::new(),
            Origin::User,
            counts,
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

        // Clearing the row loses neither the plan nor what it would change.
        app.clear_completed_tasks();
        let info: StatusInfo =
            serde_json::from_value(ask(&mut app, Command::Status).unwrap()).unwrap();
        assert_eq!(info.plans[0].changes.as_ref().unwrap().add, 1);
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

    /// An app over real module directories in `dir`, run by `sh`: each command
    /// is a script in each module, so `sh plan -out /dev/fd/N` runs it.
    fn sh_app(dir: &Path, names: &[&str], script: &str) -> App {
        let modules = names
            .iter()
            .map(|n| {
                let path = dir.join(n);
                std::fs::create_dir_all(&path).unwrap();
                for command in ["plan", "init", "apply", "destroy", "force-unlock"] {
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
        let shown = app.display_task_for(&app.modules[0].path);
        assert_eq!(shown.map(|(t, _)| t.id), Some(info.tasks[1].id));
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
        let cancel = |ids: &[usize]| Command::Cancel {
            ids: ids.to_vec(),
            requests: Vec::new(),
        };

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
        let cancel = Command::Cancel {
            ids: vec![queued],
            requests: Vec::new(),
        };
        let info: CancelInfo = serde_json::from_value(ask(&mut app, cancel).unwrap()).unwrap();
        assert_eq!(info.tasks[0].status, TaskStatus::Cancelled);
        settle(&mut app).await;
    }

    /// A module is at the task that runs in it, and the one behind it is listed
    /// beside it, not in its place.
    #[cfg(unix)]
    #[tokio::test]
    async fn modules_list_the_running_and_the_queued_task() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a"], "echo planned");
        let first = started(ask(&mut app, plan(&["a"]))).tasks[0].id;
        let second = started(ask(&mut app, plan(&["a"]))).tasks[0].id;
        let state = |app: &mut App| {
            let answer = ask(app, Command::Modules).unwrap();
            let info: ModulesInfo = serde_json::from_value(answer).unwrap();
            let id = |t: &Option<TaskInfo>| t.as_ref().map(|t| t.id);
            (id(&info.modules[0].task), id(&info.modules[0].queued))
        };
        assert_eq!(state(&mut app), (Some(first), Some(second)));
        settle(&mut app).await;
        assert_eq!(state(&mut app), (Some(second), None));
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
        app.modal = Some(crate::app::Modal::Help(0));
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

        // The search field counts while it takes keys, a kept query doesn't.
        app.run_search_open();
        app.run_search_edit(|query| query.push('d'));
        assert_eq!(ask(&mut app, show("b")).unwrap_err().code, "view_busy");
        app.run_search_keep();
        assert!(ask(&mut app, show("b")).is_ok());

        app.session.as_mut().unwrap().fullscreen = true;
        assert_eq!(ask(&mut app, show("b")).unwrap_err().code, "view_busy");
    }

    /// The task `show` answers with is the one on the screen, also for a module
    /// that is on the board but last ran before the session began.
    #[test]
    fn show_says_what_is_on_the_screen() {
        let mut app = app(&["a", "b"]);
        let id = push(&mut app, "b", TaskStatus::Success, &["done"]);
        app.multi_select = vec![0, 1];
        app.enter_run();
        assert!(app.display_task_for(&app.modules[1].path).is_none());

        let show = Command::Show { module: "b".into() };
        let info: ShowInfo = serde_json::from_value(ask(&mut app, show).unwrap()).unwrap();
        assert_eq!(info.task.id, id);
        assert_eq!(app.run_display_task_id(), Some(id));
        assert_eq!(app.run_output_lines(), ["done"]);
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

    // ── Requests ─────────────────────────────────────────────────────────────

    use crate::app::Modal;

    /// Prints the command line it was run with, and a plan summary.
    const ECHO_SCRIPT: &str = r#"echo "$0 $*"; echo "Plan: 2 to add, 0 to change, 1 to destroy.""#;

    fn requested(answer: Answer) -> RequestInfo {
        let info: RequestedInfo = serde_json::from_value(answer.unwrap()).unwrap();
        info.request
    }

    fn apply(plans: &[usize]) -> Command {
        Command::Apply {
            plans: plans.to_vec(),
        }
    }

    fn wait_request(id: usize) -> Command {
        Command::Wait {
            ids: Vec::new(),
            requests: vec![id],
            timeout_secs: None,
        }
    }

    fn withdraw(id: usize) -> Command {
        Command::Cancel {
            ids: Vec::new(),
            requests: vec![id],
        }
    }

    /// Plan `modules` as the agent, and return the plan ids once cached.
    async fn planned(app: &mut App, modules: &[&str]) -> Vec<usize> {
        let ids = ids(&started(ask(app, plan(modules))));
        settle(app).await;
        ids
    }

    fn commands(app: &App) -> Vec<&str> {
        app.engine
            .tasks
            .iter()
            .map(|t| t.command.as_str())
            .collect()
    }

    /// Asking starts nothing and pops nothing up. The user's `y` applies the
    /// very plan that was asked for, and the waiting client gets that apply.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_approved_request_applies_the_plan_it_named() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a", "b"], ECHO_SCRIPT);
        let plans = planned(&mut app, &["a", "b"]).await;

        let request = requested(ask(&mut app, apply(&[plans[1]])));
        assert_eq!(
            (request.id.as_str(), request.state),
            ("r1", RequestStatus::Open)
        );
        assert_eq!(
            (request.modules, request.plans),
            (names(&["b"]), vec![plans[1]])
        );
        assert!(app.modal.is_none());
        assert_eq!(commands(&app), ["plan", "plan"]);

        let (mut control, tx) = control();
        let mut rx = send(&tx, wait_request(1));
        control.tick(&mut app, Instant::now());
        assert!(rx.try_recv().is_err());

        // Clearing the plan's row must not leave the dialog without its counts.
        app.clear_completed_tasks();
        app.open_oldest_request();
        let Some(Modal::Confirm(confirm)) = &app.modal else {
            panic!("no dialog for the request");
        };
        assert_eq!(confirm.request, Some(1));
        let changes = confirm.targets[0].plan_changes.as_ref().unwrap();
        assert_eq!((changes.add, changes.destroy), (2, 1));

        app.confirm_execute();
        assert!(app.modal.is_none());
        control.tick(&mut app, Instant::now());
        assert!(rx.try_recv().is_err(), "approved, but still running");
        settle(&mut app).await;
        control.tick(&mut app, Instant::now());
        let info = wait_info(&mut rx);
        assert_eq!(info.requests[0].state, RequestStatus::Approved);
        assert_eq!(info.requests[0].tasks, [info.tasks[0].id]);
        assert_eq!(info.tasks[0].status, TaskStatus::Success);
        assert_eq!(info.tasks[0].origin, Origin::Ctl);

        let task = app.engine.task(info.tasks[0].id).unwrap();
        assert!(
            task.output_lines[0].starts_with("apply /dev/fd/"),
            "{task:?}",
            task = task.output_lines
        );
        assert_eq!(task.module_name, "b");
        // Only the plan that was named is used up.
        assert!(app.engine.plan_cache.get(&app.modules[0].path).is_some());
        assert!(app.engine.plan_cache.get(&app.modules[1].path).is_none());
    }

    /// The other kinds run what the user's own key would, in every module.
    #[cfg(unix)]
    #[tokio::test]
    async fn approved_requests_run_the_command_they_named() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a"], ECHO_SCRIPT);
        let modules = || names(&["a"]);
        for (command, shown, line) in [
            (
                Command::Destroy { modules: modules() },
                "destroy",
                "destroy -auto-approve",
            ),
            (
                Command::InitUpgrade { modules: modules() },
                "init -upgrade",
                "init -upgrade",
            ),
            (
                Command::Unlock { modules: modules() },
                "force-unlock",
                "force-unlock -force lock-1",
            ),
        ] {
            crate::state::tests::record_backend(&app.modules[0].path, "s3");
            // After the destroy, which would show the lock to be gone. The id
            // is out of the way of the engine's own.
            push(
                &mut app,
                "a",
                TaskStatus::Failed,
                &["Lock Info:", "ID: lock-1"],
            );
            app.engine.tasks.last_mut().unwrap().id += 1000;
            assert_eq!(requested(ask(&mut app, command)).command, shown);
            app.open_oldest_request();
            app.confirm_execute();
            settle(&mut app).await;
            let task = app.engine.tasks.last().unwrap();
            assert_eq!(task.output_lines[0], line);
            assert_eq!(task.origin, Origin::Ctl);
        }
    }

    /// A request is for the plan the agent saw. Another one in its place ends
    /// it, whether that is noticed when asking, when opening or at the `y`,
    /// and nothing is applied.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_changed_plan_ends_the_request() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a"], ECHO_SCRIPT);
        let first = planned(&mut app, &["a"]).await[0];
        let second = planned(&mut app, &["a"]).await[0];
        assert_eq!(
            ask(&mut app, apply(&[first])).unwrap_err().code,
            "plan_changed"
        );
        assert!(app.requests.is_empty());

        for changed_under_dialog in [false, true] {
            let current = app
                .engine
                .plan_cache
                .get(&app.modules[0].path)
                .unwrap()
                .task_id;
            assert!(current >= second);
            requested(ask(&mut app, apply(&[current])));
            if changed_under_dialog {
                app.open_oldest_request();
                assert!(matches!(app.modal, Some(Modal::Confirm(_))));
            }
            planned(&mut app, &["a"]).await;
            if changed_under_dialog {
                app.confirm_execute();
            } else {
                app.open_oldest_request();
            }
            let id = app.requests.last().unwrap().id;
            assert!(matches!(app.modal, Some(Modal::RequestEnded(shown)) if shown == id));
            app.modal = None;

            let (mut control, tx) = control();
            let mut rx = send(&tx, wait_request(id));
            control.tick(&mut app, Instant::now());
            let info = wait_info(&mut rx);
            assert_eq!(info.requests[0].state, RequestStatus::Ended);
            assert_eq!(
                info.requests[0].reason.as_ref().unwrap().code,
                "plan_changed"
            );
            assert!(info.tasks.is_empty());
        }
        assert!(commands(&app).iter().all(|c| *c == "plan"));
    }

    /// A lock someone else took in the meantime is not the one to remove.
    #[test]
    fn a_changed_lock_ends_the_request() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a"], "");
        let unlock = || Command::Unlock {
            modules: names(&["a"]),
        };
        assert_eq!(ask(&mut app, unlock()).unwrap_err().code, "no_lock");

        crate::state::tests::record_backend(&app.modules[0].path, "s3");
        let lock = |app: &mut App, id: &str| {
            let id = format!("ID: {id}");
            push(app, "a", TaskStatus::Failed, &["Lock Info:", &id]);
        };
        lock(&mut app, "one");
        requested(ask(&mut app, unlock()));
        lock(&mut app, "two");
        app.open_oldest_request();
        let ended = RequestState::Ended(RequestEnd::LockChanged("a".to_string()));
        assert_eq!(app.requests[0].state, ended);
        assert_eq!(app.engine.tasks.len(), 2);

        // One on local state can't be removed at all.
        crate::state::tests::record_backend(&app.modules[0].path, "local");
        let _holder = crate::lock::tests::Holder::lock(&app.modules[0].path);
        let refusal = ask(&mut app, unlock()).unwrap_err();
        assert_eq!(refusal.code, "local_lock");
        assert!(refusal.message.contains("(apply by me@host)"));
    }

    /// What can't be asked for is refused at once, and asks for nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn requests_are_refused_like_other_commands() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a", "b"], "echo ready; sleep 0.3");
        let destroy = |m: &[&str]| Command::Destroy { modules: names(m) };
        let code = |answer: Answer| answer.unwrap_err().code;

        assert_eq!(
            code(ask(&mut app, destroy(&["a", "nope"]))),
            "unknown_module"
        );
        assert_eq!(code(ask(&mut app, apply(&[7]))), "unknown_plan");
        assert_eq!(code(ask(&mut app, wait_request(1))), "unknown_request");
        assert_eq!(code(ask(&mut app, withdraw(1))), "unknown_request");

        let running = ids(&started(ask(&mut app, plan(&["a"]))))[0];
        assert_eq!(code(ask(&mut app, apply(&[running]))), "plan_running");
        app.enqueue_command("init", Vec::new(), &[0], Origin::User);
        assert_eq!(code(ask(&mut app, destroy(&["b", "a"]))), "busy");
        assert!(app.requests.is_empty());

        app.engine.shutdown();
        assert_eq!(code(ask(&mut app, destroy(&["b"]))), "shutting_down");
        settle(&mut app).await;
    }

    /// A client that was cut off and asks again gets the request it already
    /// has. Once that is answered, asking again is a new one.
    #[test]
    fn asking_twice_is_one_request() {
        let mut app = app(&["a", "b"]);
        let destroy = |m: &str| Command::Destroy {
            modules: names(&[m]),
        };
        assert_eq!(requested(ask(&mut app, destroy("a"))).id, "r1");
        assert_eq!(requested(ask(&mut app, destroy("a"))).id, "r1");
        assert_eq!(requested(ask(&mut app, destroy("b"))).id, "r2");
        let info: StatusInfo =
            serde_json::from_value(ask(&mut app, Command::Status).unwrap()).unwrap();
        assert_eq!(info.requests.len(), 2);

        app.open_oldest_request();
        app.decline_request();
        assert_eq!(requested(ask(&mut app, destroy("a"))).id, "r3");
        app.open_oldest_request();
        assert!(matches!(&app.modal, Some(Modal::Confirm(c)) if c.request == Some(2)));
    }

    /// A withdrawn request can't be approved by a `y` on its way: the dialog
    /// is gone. One the user approved can't be withdrawn.
    #[cfg(unix)]
    #[tokio::test]
    async fn withdrawing_takes_the_dialog_down() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a"], "echo done");
        let destroy = || Command::Destroy {
            modules: names(&["a"]),
        };
        requested(ask(&mut app, destroy()));
        app.open_oldest_request();
        let info: CancelInfo = serde_json::from_value(ask(&mut app, withdraw(1)).unwrap()).unwrap();
        assert_eq!(info.requests[0].reason.as_ref().unwrap().code, "withdrawn");
        assert!(matches!(app.modal, Some(Modal::RequestEnded(1))));
        app.confirm_execute();
        assert!(app.engine.tasks.is_empty());
        app.modal = None;

        requested(ask(&mut app, destroy()));
        app.open_oldest_request();
        app.confirm_execute();
        assert_eq!(
            ask(&mut app, withdraw(2)).unwrap_err().code,
            "already_approved"
        );
        settle(&mut app).await;
        assert_eq!(app.engine.tasks[0].status, TaskStatus::Success);
    }

    /// `R` and leaving rug end what is open, and a waiting client hears which.
    #[test]
    fn reset_and_quit_end_open_requests_with_a_reason() {
        let destroy = || Command::Destroy {
            modules: names(&["a"]),
        };
        for (quit, code) in [(false, "reset"), (true, "shutting_down")] {
            let mut app = app(&["a"]);
            requested(ask(&mut app, destroy()));
            let (mut control, tx) = control();
            let mut rx = send(&tx, wait_request(1));
            control.tick(&mut app, Instant::now());
            assert!(rx.try_recv().is_err());
            if quit {
                control.close(&mut app);
            } else {
                app.reset_session();
                control.tick(&mut app, Instant::now());
            }
            let info = wait_info(&mut rx);
            assert_eq!(info.requests[0].reason.as_ref().unwrap().code, code);
        }
    }

    /// A wait that starts after the approved task's row was cleared can't say
    /// how it went, so it must not look like a success.
    #[cfg(unix)]
    #[tokio::test]
    async fn waiting_for_a_cleared_approval_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a"], "exit 1");
        let modules = names(&["a"]);
        requested(ask(&mut app, Command::Destroy { modules }));
        app.open_oldest_request();
        app.confirm_execute();
        settle(&mut app).await;
        app.clear_completed_tasks();
        assert_eq!(
            ask(&mut app, wait_request(1)).unwrap_err().code,
            "unknown_task"
        );
    }

    /// An approved request joins the user's session as a guest, like anything
    /// else the agent starts.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_approved_module_joins_as_a_guest() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sh_app(dir.path(), &["a", "b"], "echo done");
        app.multi_select = vec![0];
        app.enter_run();
        let modules = names(&["b"]);
        requested(ask(&mut app, Command::Destroy { modules }));
        assert_eq!(rows(&app).len(), 1);
        app.open_oldest_request();
        app.confirm_execute();
        assert_eq!(
            rows(&app),
            [("a".to_string(), false), ("b".to_string(), true)]
        );
        settle(&mut app).await;
    }
}
