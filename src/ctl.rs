//! `rug ctl`: talk to a rug that is open in another terminal.
//!
//! Meant for agents and scripts, so what a command prints is the answer and
//! nothing else: text by default, one JSON value on stdout with `--json`. The
//! exit code says how it went (`Exit`).

use clap::{Parser, Subcommand};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use crate::control::{
    CancelInfo, Command, ModulesInfo, OutputInfo, OutputOf, PlanInfo, RefreshInfo, Refusal,
    RequestInfo, RequestStatus, RequestedInfo, ShowInfo, StartedInfo, StatusInfo, TaskInfo,
    WaitInfo,
};
use crate::control_socket::{self, Instance};
use crate::task::{Origin, TaskStatus};
use crate::{emit, format_counts, format_duration, warn};

/// How long to wait for an answer rug can give at once. Generous: its event
/// loop also re-runs discovery, which takes a while in a big tree.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// How often `ready` looks again.
const READY_POLL: Duration = Duration::from_millis(100);

#[derive(Parser, Debug)]
pub struct CtlArgs {
    /// Print the answer as JSON.
    #[arg(long, global = true)]
    json: bool,

    /// Talk to the rug with this process id, when several match.
    #[arg(long, global = true)]
    pid: Option<u32>,

    #[command(subcommand)]
    command: CtlCommand,
}

#[derive(Subcommand, Debug)]
enum CtlCommand {
    /// Wait until a rug for this project is open and answering.
    Ready {
        /// Give up after this many seconds.
        #[arg(long, value_name = "SECONDS", default_value_t = 10)]
        timeout: u64,
    },
    /// Show the active tasks, cached plans and open requests.
    Status,
    /// List the modules, each with its latest task and cached plan.
    Modules,
    /// Look for modules again, after adding or removing one.
    Refresh,
    /// Print a task's output.
    Output {
        /// A module name, for its latest task, or a task id. Write a module
        /// whose name is a number as `./123`.
        #[arg(value_name = "MODULE|TASK")]
        of: String,

        /// Only print the last N lines.
        #[arg(long, value_name = "N", default_value_t = 200)]
        tail: usize,

        /// Print every line.
        #[arg(long, conflicts_with = "tail")]
        all: bool,
    },
    /// Wait for tasks to finish, or for the user to answer requests. An
    /// approved request is waited for until its tasks finish.
    Wait {
        /// Task ids, or request ids such as r3.
        #[arg(required = true, value_name = "ID", value_parser = parse_id)]
        ids: Vec<Id>,

        /// Stop waiting after this many seconds. Tasks keep running and
        /// requests stay open.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
    },
    /// Plan modules. Each plan is cached for a later apply.
    Plan {
        /// Module names, as `rug ctl modules` prints them.
        #[arg(required = true, value_name = "MODULE")]
        modules: Vec<String>,

        /// Replace a cached plan the user made. Ask them first.
        #[arg(long)]
        replace: bool,

        #[command(flatten)]
        started: StartedArgs,
    },
    /// Run `init` in modules.
    Init {
        /// Module names, as `rug ctl modules` prints them.
        #[arg(required = true, value_name = "MODULE")]
        modules: Vec<String>,

        /// Run `init -upgrade`. The user has to approve it in rug.
        #[arg(long, conflicts_with = "show")]
        upgrade: bool,

        #[command(flatten)]
        started: StartedArgs,
    },
    /// Ask the user to apply cached plans. They approve it in rug.
    Apply {
        /// Plan ids, as `rug ctl status` prints them. Exactly these plans are
        /// applied, or nothing is.
        #[arg(required = true, value_name = "PLAN", value_parser = parse_plan_id)]
        plans: Vec<usize>,

        #[command(flatten)]
        wait: WaitArgs,
    },
    /// Ask the user to destroy modules. They approve it in rug.
    Destroy {
        /// Module names, as `rug ctl modules` prints them.
        #[arg(required = true, value_name = "MODULE")]
        modules: Vec<String>,

        #[command(flatten)]
        wait: WaitArgs,
    },
    /// Ask the user to force-unlock modules. They approve it in rug.
    Unlock {
        /// Module names, as `rug ctl modules` prints them.
        #[arg(required = true, value_name = "MODULE")]
        modules: Vec<String>,

        #[command(flatten)]
        wait: WaitArgs,
    },
    /// Interrupt tasks started through `rug ctl`, or take back requests.
    /// Tasks the user started are theirs to cancel.
    Cancel {
        /// Task ids, or request ids such as r3.
        #[arg(required = true, value_name = "ID", value_parser = parse_id)]
        ids: Vec<Id>,
    },
    /// Put a module's output on the user's screen, unless they are busy.
    Show {
        /// A module name, as `rug ctl modules` prints it.
        module: String,
    },
}

/// What `plan` and `init` share.
#[derive(clap::Args, Debug)]
struct StartedArgs {
    /// Also put the first module's output on the user's screen, unless they
    /// are busy.
    #[arg(long)]
    show: bool,

    #[command(flatten)]
    wait: WaitArgs,
}

#[derive(clap::Args, Debug)]
struct WaitArgs {
    /// Wait until it is done, and exit as `rug ctl wait` would.
    #[arg(long)]
    wait: bool,

    /// With --wait, stop waiting after this many seconds. Tasks keep running
    /// and requests stay open.
    #[arg(long, value_name = "SECONDS", requires = "wait")]
    timeout: Option<u64>,
}

/// What `wait` and `cancel` take: `12` is a task, `r3` a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Id {
    Task(usize),
    Request(usize),
}

fn parse_id(id: &str) -> Result<Id, String> {
    let parsed = match id.strip_prefix('r') {
        Some(request) => request.parse().map(Id::Request),
        None => id.parse().map(Id::Task),
    };
    parsed.map_err(|_| "not a task id such as 12, or a request id such as r3".to_string())
}

fn parse_plan_id(id: &str) -> Result<usize, String> {
    id.parse()
        .map_err(|_| "not a plan id; `rug ctl status` lists the cached plans".to_string())
}

/// Task ids and request ids, apart.
fn split_ids(ids: &[Id]) -> (Vec<usize>, Vec<usize>) {
    let (mut tasks, mut requests) = (Vec::new(), Vec::new());
    for id in ids {
        match id {
            Id::Task(id) => tasks.push(*id),
            Id::Request(id) => requests.push(*id),
        }
    }
    (tasks, requests)
}

/// What the exit code tells the caller. `2`, a bad command line, is clap's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exit {
    Ok = 0,
    /// A task did not succeed, a request ended unanswered, or rug refused.
    Failed = 1,
    /// No rug to talk to, or no telling which.
    NoRug = 3,
    /// The user said no.
    Declined = 4,
    /// Stopped waiting; tasks run on and requests stay open.
    TimedOut = 5,
}

/// Run one `rug ctl` command for the project at `dir`.
pub fn run(dir: &Path, args: CtlArgs) -> ExitCode {
    let exit = execute(dir, &args).unwrap_or_else(|(exit, refusal)| {
        if args.json {
            emit(&json!({ "error": refusal }).to_string());
        } else {
            warn(&format!("rug ctl: {}", refusal.message));
        }
        exit
    });
    ExitCode::from(exit as u8)
}

fn execute(dir: &Path, args: &CtlArgs) -> Result<Exit, (Exit, Refusal)> {
    let failed = |refusal| (Exit::Failed, refusal);
    let no_rug = |refusal| (Exit::NoRug, refusal);

    if let CtlCommand::Ready { timeout } = args.command {
        let rug = wait_ready(dir, args.pid, Duration::from_secs(timeout)).map_err(no_rug)?;
        if args.json {
            let rug = json!({ "pid": rug.pid, "root": rug.root, "version": rug.version });
            emit(&rug.to_string());
        } else {
            emit(&format!("rug {} is open in {}", rug.version, rug.root));
        }
        return Ok(Exit::Ok);
    }

    let rug = locate(dir, args.pid).map_err(no_rug)?;
    let ask = |command| {
        control_socket::call(&rug, command, Some(ANSWER_TIMEOUT))
            .map_err(|refusal| failed(explain_old_rug(&rug, refusal)))
    };
    match &args.command {
        CtlCommand::Ready { .. } => Ok(Exit::Ok),
        CtlCommand::Status => {
            let mut answer = ask(Command::Status)?;
            if args.json {
                // Which rug answered, for a caller that will want to say.
                answer["pid"] = rug.pid.into();
                answer["root"] = rug.root.as_str().into();
                answer["version"] = rug.version.as_str().into();
                emit(&answer.to_string());
            } else {
                emit(&format!("rug {} in {}", rug.version, rug.root));
                print_lines(status_lines(&parse(answer).map_err(failed)?));
            }
            Ok(Exit::Ok)
        }
        CtlCommand::Modules => {
            let answer = ask(Command::Modules)?;
            if args.json {
                emit(&answer.to_string());
            } else {
                print_lines(module_lines(&parse(answer).map_err(failed)?));
            }
            Ok(Exit::Ok)
        }
        CtlCommand::Refresh => {
            let answer = ask(Command::Refresh)?;
            if args.json {
                emit(&answer.to_string());
            } else {
                print_lines(refresh_lines(&parse(answer).map_err(failed)?));
            }
            Ok(Exit::Ok)
        }
        CtlCommand::Output { of, tail, all } => {
            let answer = ask(Command::Output {
                of: parse_output_of(of),
                tail: (!all).then_some(*tail),
            })?;
            if args.json {
                emit(&answer.to_string());
                return Ok(Exit::Ok);
            }
            let info: OutputInfo = parse(answer).map_err(failed)?;
            // On stderr, so stdout is the task's output and nothing else.
            warn(&output_header(&info));
            print_lines(info.lines);
            Ok(Exit::Ok)
        }
        CtlCommand::Wait { ids, timeout } => {
            let (tasks, requests) = split_ids(ids);
            let (answer, info) = wait_for(&rug, tasks, requests, *timeout).map_err(failed)?;
            if args.json {
                emit(&answer.to_string());
            } else {
                print_lines(wait_lines(&info));
            }
            Ok(wait_exit(&info))
        }
        CtlCommand::Plan {
            modules,
            replace,
            started,
        } => {
            let command = Command::Plan {
                modules: module_names(modules),
                replace: *replace,
                show: started.show,
            };
            started_tasks(&rug, ask(command)?, started, args.json)
        }
        CtlCommand::Init {
            modules,
            upgrade: true,
            started,
        } => {
            let modules = module_names(modules);
            let answer = ask(Command::InitUpgrade { modules })?;
            requested(&rug, answer, &started.wait, args.json)
        }
        CtlCommand::Init {
            modules,
            upgrade: false,
            started,
        } => {
            let command = Command::Init {
                modules: module_names(modules),
                show: started.show,
            };
            started_tasks(&rug, ask(command)?, started, args.json)
        }
        CtlCommand::Apply { plans, wait } => {
            let plans = plans.clone();
            let answer = ask(Command::Apply { plans })?;
            requested(&rug, answer, wait, args.json)
        }
        CtlCommand::Destroy { modules, wait } => {
            let modules = module_names(modules);
            let answer = ask(Command::Destroy { modules })?;
            requested(&rug, answer, wait, args.json)
        }
        CtlCommand::Unlock { modules, wait } => {
            let modules = module_names(modules);
            let answer = ask(Command::Unlock { modules })?;
            requested(&rug, answer, wait, args.json)
        }
        CtlCommand::Cancel { ids } => {
            let (ids, requests) = split_ids(ids);
            let answer = ask(Command::Cancel { ids, requests })?;
            if args.json {
                emit(&answer.to_string());
            } else {
                let info: CancelInfo = parse(answer).map_err(failed)?;
                print_lines(request_lines(&info.requests));
                print_lines(task_lines(&info.tasks));
            }
            Ok(Exit::Ok)
        }
        CtlCommand::Show { module } => {
            let module = module_names(std::slice::from_ref(module)).remove(0);
            let answer = ask(Command::Show { module })?;
            if args.json {
                emit(&answer.to_string());
            } else {
                let info: ShowInfo = parse(answer).map_err(failed)?;
                let task = &info.task;
                emit(&format!("showing {}: {}", task.module, describe_task(task)));
            }
            Ok(Exit::Ok)
        }
    }
}

/// Wait in rug for tasks and requests: the answer as it came, and as read.
fn wait_for(
    rug: &Instance,
    ids: Vec<usize>,
    requests: Vec<usize>,
    timeout: Option<u64>,
) -> Result<(Value, WaitInfo), Refusal> {
    let command = Command::Wait {
        ids,
        requests,
        timeout_secs: timeout,
    };
    // rug keeps the time, so that it can say how far the tasks got.
    let limit = timeout.map(|s| Duration::from_secs(s).saturating_add(ANSWER_TIMEOUT));
    let answer = control_socket::call(rug, command, limit)?;
    let info = parse(answer.clone())?;
    Ok((answer, info))
}

/// Report the tasks `plan` or `init` started, and wait for them if asked.
fn started_tasks(
    rug: &Instance,
    answer: Value,
    args: &StartedArgs,
    json: bool,
) -> Result<Exit, (Exit, Refusal)> {
    let failed = |refusal| (Exit::Failed, refusal);
    let info: StartedInfo = parse(answer.clone()).map_err(failed)?;
    if let Some(refusal) = &info.not_shown {
        if !json {
            warn(&format!("rug ctl: not shown: {}", refusal.message));
        }
    }
    if !args.wait.wait {
        if json {
            emit(&answer.to_string());
        } else {
            print_lines(task_lines(&info.tasks));
        }
        return Ok(Exit::Ok);
    }

    let ids = info.tasks.iter().map(|t| t.id).collect();
    let (mut waited, done) = wait_for(rug, ids, Vec::new(), args.wait.timeout).map_err(failed)?;
    if json {
        // One value, so the screen not moving is not lost by waiting.
        if let Some(refusal) = info.not_shown {
            waited["not_shown"] = json!(refusal);
        }
        emit(&waited.to_string());
    } else {
        print_lines(wait_lines(&done));
    }
    Ok(wait_exit(&done))
}

/// Report a request, and wait for the user's answer and what it starts if
/// asked.
fn requested(
    rug: &Instance,
    answer: Value,
    args: &WaitArgs,
    json: bool,
) -> Result<Exit, (Exit, Refusal)> {
    let failed = |refusal| (Exit::Failed, refusal);
    let RequestedInfo { request } = parse(answer.clone()).map_err(failed)?;
    if !args.wait {
        if json {
            emit(&answer.to_string());
        } else {
            print_lines(request_lines(&[request]));
        }
        return Ok(Exit::Ok);
    }

    // Said before the wait, with --json too: a caller that is cut off needs
    // the id to pick the wait up again.
    let id = &request.id;
    warn(&format!("rug ctl: {id} {WAITING_FOR_USER}"));
    let requests = match parse_id(id) {
        Ok(Id::Request(id)) => vec![id],
        _ => return Err(failed(Refusal::new("bad_answer", format!("request {id}")))),
    };
    let (waited, done) = wait_for(rug, Vec::new(), requests, args.timeout).map_err(failed)?;
    if json {
        emit(&waited.to_string());
    } else {
        print_lines(wait_lines(&done));
    }
    Ok(wait_exit(&done))
}

/// Module names as given, with a leading `./` dropped as `output` drops it.
fn module_names(names: &[String]) -> Vec<String> {
    let names = names.iter();
    names
        .map(|name| match parse_output_of(name) {
            OutputOf::Module(name) => name,
            // A name that is all digits is still a name here.
            OutputOf::Task(_) => name.clone(),
        })
        .collect()
}

/// A command this `rug ctl` has and the open rug does not comes back as a
/// request it could not read. Say why, instead of what failed to parse.
fn explain_old_rug(rug: &Instance, refusal: Refusal) -> Refusal {
    let ours = env!("CARGO_PKG_VERSION");
    if refusal.code != "bad_request" || rug.version == ours {
        return refusal;
    }
    Refusal::new(
        "version_mismatch",
        format!(
            "the open rug ({}) is older than this `rug ctl` ({ours}) and may not know \
             this command; restart rug to use the one installed now",
            rug.version
        ),
    )
}

fn print_lines(lines: Vec<String>) {
    for line in lines {
        emit(&line);
    }
}

fn parse<T: DeserializeOwned>(answer: Value) -> Result<T, Refusal> {
    serde_json::from_value(answer).map_err(|e| Refusal::new("bad_answer", e.to_string()))
}

/// All digits is a task id; anything else is a module name. `./` in front of a
/// name is dropped, which is also how to name a module that is all digits.
fn parse_output_of(of: &str) -> OutputOf {
    match of.parse() {
        Ok(id) => OutputOf::Task(id),
        Err(_) => {
            let name = of.strip_prefix("./").filter(|rest| !rest.is_empty());
            OutputOf::Module(name.unwrap_or(of).to_string())
        }
    }
}

// ── Finding the right rug ────────────────────────────────────────────────────

fn locate(dir: &Path, pid: Option<u32>) -> Result<Instance, Refusal> {
    let open = control_socket::find().map_err(|e| Refusal::new("no_access", format!("{e:#}")))?;
    pick(&open, dir, pid)
}

/// `locate`, looking again while there is no rug yet.
fn wait_ready(dir: &Path, pid: Option<u32>, timeout: Duration) -> Result<Instance, Refusal> {
    let start = Instant::now();
    loop {
        match locate(dir, pid) {
            Err(refusal) if refusal.code == "no_rug" && start.elapsed() < timeout => {
                std::thread::sleep(READY_POLL);
            }
            result => return result,
        }
    }
}

/// The open rug that `dir` means. One started in exactly that directory wins;
/// failing that, one started above or below it. More than one is an error, not
/// a guess.
fn pick(open: &[Instance], dir: &Path, pid: Option<u32>) -> Result<Instance, Refusal> {
    if let Some(pid) = pid {
        return open
            .iter()
            .find(|i| i.pid == pid)
            .cloned()
            .ok_or_else(|| no_rug(format!("no rug with pid {pid} is open"), open));
    }
    // `Instance::root` went through the same conversion.
    let dir = dir.to_string_lossy();
    let dir = Path::new(dir.as_ref());
    let matching = |test: &dyn Fn(&Path) -> bool| -> Vec<&Instance> {
        open.iter().filter(|i| test(Path::new(&i.root))).collect()
    };
    let mut found = matching(&|root| root == dir);
    if found.is_empty() {
        found = matching(&|root| dir.starts_with(root) || root.starts_with(dir));
    }
    match found[..] {
        [one] => Ok(one.clone()),
        [] => Err(no_rug(
            format!("no rug is open for {}", dir.display()),
            open,
        )),
        _ => {
            let several = "several rugs match; choose one with --pid:";
            Err(Refusal::new(
                "several_rugs",
                format!("{several}{}", instance_list(found)),
            ))
        }
    }
}

fn no_rug(mut message: String, open: &[Instance]) -> Refusal {
    if !open.is_empty() {
        message.push_str(&format!("; open elsewhere:{}", instance_list(open)));
    }
    Refusal::new("no_rug", message)
}

fn instance_list<'a>(instances: impl IntoIterator<Item = &'a Instance>) -> String {
    instances
        .into_iter()
        .map(|i| format!("\n  pid {}  {}", i.pid, i.root))
        .collect()
}

// ── Text output ──────────────────────────────────────────────────────────────

/// The status as the JSON spells it. Unlike the headless summary, this can be
/// about a task that is still being cancelled, and says so.
fn status_word(status: &TaskStatus) -> &'static str {
    match status {
        TaskStatus::Pending => "pending",
        TaskStatus::Running => "running",
        TaskStatus::Cancelling => "cancelling",
        TaskStatus::Success => "success",
        TaskStatus::Failed => "failed",
        TaskStatus::Cancelled => "cancelled",
    }
}

/// `task 3  plan  success  0.4s  +1 ~0 -0  ·ctl`, without the module.
fn describe_task(task: &TaskInfo) -> String {
    let elapsed = task
        .seconds
        .and_then(|s| Duration::try_from_secs_f64(s).ok());
    let mut command = task.command.clone();
    if !task.targets.is_empty() {
        command.push_str(&format!(" ({} targets)", task.targets.len()));
    }
    let mut line = format!(
        "task {}  {command}  {}  {}",
        task.id,
        status_word(&task.status),
        format_duration(elapsed)
    );
    let counts = format_counts(task.changes.as_ref());
    if !counts.is_empty() {
        line.push_str(&format!("  {counts}"));
    }
    line.push_str(origin_tag(task.origin));
    line
}

/// `  ·ctl` for what `rug ctl` started, as the board marks it. Everything else
/// is the user's.
fn origin_tag(origin: Origin) -> &'static str {
    match origin {
        Origin::Ctl => "  ·ctl",
        Origin::User => "",
    }
}

/// `plan 3  12s old  +1 ~0 -0  ·ctl`, without the module.
fn describe_plan(plan: &PlanInfo) -> String {
    let age = match plan.age_seconds {
        secs @ 0..=59 => format!("{secs}s"),
        secs @ 60..=3599 => format!("{}m", secs / 60),
        secs => format!("{}h", secs / 3600),
    };
    let mut line = format!("plan {}  {age} old", plan.id);
    let counts = format_counts(plan.changes.as_ref());
    if !counts.is_empty() {
        line.push_str(&format!("  {counts}"));
    }
    if !plan.targets.is_empty() {
        line.push_str(&format!("  only {}", plan.targets.join(", ")));
    }
    line.push_str(origin_tag(plan.origin));
    line
}

/// `name  rest` rows with the names padded to one width.
fn aligned(rows: Vec<(&str, String)>) -> Vec<String> {
    let width = rows
        .iter()
        .map(|(name, _)| name.chars().count())
        .max()
        .unwrap_or(0);
    rows.into_iter()
        .map(|(name, rest)| format!("  {name:<width$}  {rest}").trim_end().to_string())
        .collect()
}

fn status_lines(info: &StatusInfo) -> Vec<String> {
    let mut lines = Vec::new();
    if info.shutting_down {
        lines.push("shutting down".to_string());
    }
    lines.push(format!("modules: {}", info.modules));

    lines.push(format!("active tasks: {}", info.active.len()));
    let tasks = info.active.iter();
    lines.extend(aligned(
        tasks
            .map(|t| (t.module.as_str(), describe_task(t)))
            .collect(),
    ));

    lines.push(format!("cached plans: {}", info.plans.len()));
    let plans = info.plans.iter();
    lines.extend(aligned(
        plans
            .map(|p| (p.module.as_str(), describe_plan(p)))
            .collect(),
    ));

    if !info.requests.is_empty() {
        lines.push(format!("open requests: {}", info.requests.len()));
        lines.extend(request_lines(&info.requests));
    }
    lines
}

/// What an open request needs, for whoever reads the output.
const WAITING_FOR_USER: &str = "is waiting for the user: `o` in rug opens it";

/// `  request r3  apply  open  apps/api (plan 5)`, and under it what there is
/// to say about its state.
fn request_lines(requests: &[RequestInfo]) -> Vec<String> {
    let mut lines = Vec::new();
    for request in requests {
        let modules: Vec<String> = request
            .modules
            .iter()
            .enumerate()
            .map(|(i, name)| match request.plans.get(i) {
                Some(plan) => format!("{name} (plan {plan})"),
                None => name.clone(),
            })
            .collect();
        let state = match request.state {
            RequestStatus::Open => "open",
            RequestStatus::Approved => "approved",
            RequestStatus::Declined => "declined",
            RequestStatus::Ended => "ended",
        };
        lines.push(format!(
            "  request {}  {}  {state}  {}",
            request.id,
            request.command,
            modules.join(", ")
        ));
        if request.state == RequestStatus::Open {
            lines.push(format!("      {} {WAITING_FOR_USER}", request.id));
        }
        if let Some(reason) = &request.reason {
            lines.push(format!("      {}: {}", reason.code, reason.message));
        }
    }
    lines
}

fn module_lines(info: &ModulesInfo) -> Vec<String> {
    let rows = info.modules.iter().map(|m| {
        let mut parts = Vec::new();
        parts.extend(m.task.as_ref().map(describe_task));
        let queued = m.queued.as_ref();
        parts.extend(queued.map(|t| format!("[then {}]", describe_task(t))));
        let failed = m.failed.as_ref();
        parts.extend(failed.map(|t| format!("[earlier {}]", describe_task(t))));
        parts.extend(
            m.plan
                .as_ref()
                .map(|p| format!("[cached {}]", describe_plan(p))),
        );
        (m.name.as_str(), parts.join("  "))
    });
    // No indent: a line that is only a name can be used as one.
    aligned(rows.collect())
        .into_iter()
        .map(|line| line.trim_start().to_string())
        .collect()
}

fn refresh_lines(info: &RefreshInfo) -> Vec<String> {
    let mut lines = Vec::new();
    lines.extend(info.added.iter().map(|name| format!("added {name}")));
    lines.extend(info.removed.iter().map(|name| format!("removed {name}")));
    if lines.is_empty() {
        lines.push("nothing added or removed".to_string());
    }
    lines.push(format!("modules: {}", info.modules));
    lines
}

fn output_header(info: &OutputInfo) -> String {
    let shown = if info.lines.len() < info.total_lines {
        format!("last {} of {} lines", info.lines.len(), info.total_lines)
    } else {
        format!("{} lines", info.total_lines)
    };
    format!(
        "rug: {}: {} ({shown})",
        info.task.module,
        describe_task(&info.task)
    )
}

/// One aligned row per task: `  module  task 3  plan  pending`.
fn task_lines(tasks: &[TaskInfo]) -> Vec<String> {
    let rows = tasks.iter().map(|t| (t.module.as_str(), describe_task(t)));
    aligned(rows.collect())
}

fn wait_lines(info: &WaitInfo) -> Vec<String> {
    let rows = info.tasks.iter();
    let rows = aligned(
        rows.map(|t| (t.module.as_str(), describe_task(t)))
            .collect(),
    );
    let mut lines = request_lines(&info.requests);
    for (task, row) in info.tasks.iter().zip(rows) {
        lines.push(row);
        lines.extend(task.output_tail.iter().map(|l| format!("      {l}")));
    }
    if info.timed_out {
        let rest = "unfinished tasks keep running and open requests stay open";
        lines.push(format!("timed out; {rest}"));
    }
    lines
}

fn wait_exit(info: &WaitInfo) -> Exit {
    let any = |state| info.requests.iter().any(|r| r.state == state);
    if info.timed_out {
        Exit::TimedOut
    } else if any(RequestStatus::Declined) {
        Exit::Declined
    } else if any(RequestStatus::Ended) {
        Exit::Failed
    } else if info.tasks.iter().all(|t| t.status == TaskStatus::Success) {
        Exit::Ok
    } else {
        Exit::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::ResourceCounts;
    use std::path::PathBuf;

    fn open(roots: &[&str]) -> Vec<Instance> {
        let rugs = roots.iter().enumerate();
        rugs.map(|(i, root)| Instance {
            pid: i as u32 + 1,
            root: root.to_string(),
            version: "0".to_string(),
            socket: PathBuf::new(),
        })
        .collect()
    }

    fn picked(roots: &[&str], dir: &str, pid: Option<u32>) -> Result<u32, String> {
        pick(&open(roots), Path::new(dir), pid)
            .map(|i| i.pid)
            .map_err(|refusal| refusal.code)
    }

    #[test]
    fn picks_the_rug_for_this_directory() {
        // The same directory, one above it, and one below it.
        assert_eq!(picked(&["/a", "/b"], "/b", None), Ok(2));
        assert_eq!(picked(&["/a", "/b"], "/b/x/y", None), Ok(2));
        assert_eq!(picked(&["/a", "/b/infra"], "/b", None), Ok(2));
        // An exact match beats a rug that merely contains the directory.
        assert_eq!(picked(&["/a", "/a/x"], "/a/x", None), Ok(2));
        // Whole path components only.
        assert_eq!(picked(&["/a"], "/ab", None), Err("no_rug".into()));
        assert_eq!(picked(&[], "/a", None), Err("no_rug".into()));
    }

    #[test]
    fn never_guesses_between_rugs() {
        assert_eq!(
            picked(&["/a", "/a"], "/a", None),
            Err("several_rugs".into())
        );
        assert_eq!(
            picked(&["/a/x", "/a/y"], "/a", None),
            Err("several_rugs".into())
        );
        assert_eq!(picked(&["/a", "/a"], "/a", Some(2)), Ok(2));
        assert_eq!(picked(&["/a"], "/a", Some(9)), Err("no_rug".into()));
    }

    #[test]
    fn numbers_are_tasks_and_everything_else_is_a_module() {
        let module = |of| match parse_output_of(of) {
            OutputOf::Module(name) => name,
            OutputOf::Task(id) => panic!("{of} read as task {id}"),
        };
        assert!(matches!(parse_output_of("12"), OutputOf::Task(12)));
        assert_eq!(module("./12"), "12");
        assert_eq!(module("./apps/api"), "apps/api");
        assert_eq!(module("apps/api"), "apps/api");
        assert_eq!(module("."), ".");
        assert_eq!(module("./"), "./");
    }

    fn task(id: usize, status: TaskStatus) -> TaskInfo {
        TaskInfo {
            id,
            module: format!("m{id}"),
            command: "plan".to_string(),
            status,
            origin: Origin::User,
            seconds: Some(0.4),
            changes: None,
            targets: Vec::new(),
            output_tail: Vec::new(),
        }
    }

    #[test]
    fn wait_exit_codes() {
        let exit = |timed_out, statuses: &[TaskStatus]| {
            let tasks = statuses.iter().map(|s| task(1, s.clone())).collect();
            wait_exit(&WaitInfo {
                timed_out,
                requests: Vec::new(),
                tasks,
            })
        };
        use TaskStatus::*;
        assert_eq!(exit(false, &[Success, Success]), Exit::Ok);
        assert_eq!(exit(false, &[Success, Failed]), Exit::Failed);
        assert_eq!(exit(false, &[Cancelled]), Exit::Failed);
        // Says "still going" even if something has failed already.
        assert_eq!(exit(true, &[Failed, Running]), Exit::TimedOut);
    }

    /// Counts survive the trip through JSON as something `format_counts` shows.
    #[test]
    fn text_shows_counts_and_failure_output() {
        let mut planned = task(3, TaskStatus::Success);
        planned.changes = Some(ResourceCounts {
            add: 2,
            has_summary: true,
            ..Default::default()
        });
        let mut failed = task(12, TaskStatus::Failed);
        failed.output_tail = vec!["Error: nope".to_string()];
        let info = WaitInfo {
            timed_out: false,
            requests: Vec::new(),
            tasks: vec![planned, failed],
        };
        let info: WaitInfo = parse(serde_json::to_value(&info).unwrap()).unwrap();
        assert_eq!(
            wait_lines(&info),
            [
                "  m3   task 3  plan  success  0.4s  +2 ~0 -0",
                "  m12  task 12  plan  failed  0.4s",
                "      Error: nope",
            ]
        );
    }

    #[test]
    fn module_names_are_names_even_when_numbers() {
        let given = ["./12", "12", "apps/api", "./apps/api"].map(String::from);
        assert_eq!(module_names(&given), ["12", "12", "apps/api", "apps/api"]);
    }

    /// A rug from before a command existed can't read it; say so plainly.
    #[test]
    fn an_older_rug_is_named_as_the_reason() {
        let rug = |version: &str| Instance {
            version: version.to_string(),
            ..open(&["/a"]).remove(0)
        };
        let bad = || Refusal::new("bad_request", "unknown variant `plan`");
        let older = explain_old_rug(&rug("0.0.1"), bad());
        assert_eq!(older.code, "version_mismatch");
        assert!(older.message.contains("0.0.1"));
        let same = explain_old_rug(&rug(env!("CARGO_PKG_VERSION")), bad());
        assert_eq!(same.code, "bad_request");
    }

    #[test]
    fn ctl_tasks_carry_the_boards_tag() {
        let mut mine = task(4, TaskStatus::Pending);
        mine.origin = Origin::Ctl;
        mine.seconds = None;
        assert_eq!(
            task_lines(&[mine, task(5, TaskStatus::Running)]),
            [
                "  m4  task 4  plan  pending  -  ·ctl",
                "  m5  task 5  plan  running  0.4s",
            ]
        );
    }

    fn request(state: RequestStatus) -> RequestInfo {
        RequestInfo {
            id: "r3".to_string(),
            command: "apply".to_string(),
            modules: vec!["apps/api".to_string()],
            plans: vec![5],
            state,
            tasks: Vec::new(),
            reason: None,
        }
    }

    #[test]
    fn request_answers_have_their_own_exit_codes() {
        let exit = |timed_out, state, statuses: &[TaskStatus]| {
            wait_exit(&WaitInfo {
                timed_out,
                requests: vec![request(state)],
                tasks: statuses.iter().map(|s| task(1, s.clone())).collect(),
            })
        };
        use RequestStatus::*;
        assert_eq!(exit(false, Approved, &[TaskStatus::Success]), Exit::Ok);
        assert_eq!(exit(false, Approved, &[TaskStatus::Failed]), Exit::Failed);
        assert_eq!(exit(false, Declined, &[]), Exit::Declined);
        assert_eq!(exit(false, Ended, &[]), Exit::Failed);
        assert_eq!(exit(true, Open, &[]), Exit::TimedOut);
    }

    #[test]
    fn request_lines_say_what_happens_next() {
        assert_eq!(
            request_lines(&[request(RequestStatus::Open)]),
            [
                "  request r3  apply  open  apps/api (plan 5)",
                "      r3 is waiting for the user: `o` in rug opens it",
            ]
        );
        let mut ended = request(RequestStatus::Ended);
        ended.reason = Some(Refusal::new("reset", "why"));
        assert_eq!(request_lines(&[ended])[1], "      reset: why");
    }

    #[test]
    fn ids_and_flags_parse() {
        assert_eq!(parse_id("12"), Ok(Id::Task(12)));
        assert_eq!(parse_id("r3"), Ok(Id::Request(3)));
        for bad in ["", "r", "3r", "rr3", "apps/api"] {
            assert!(parse_id(bad).is_err(), "{bad:?}");
        }
        let ok = |line: &str| CtlArgs::try_parse_from(line.split(' ')).is_ok();
        assert!(ok("ctl apply 1 2 --wait --timeout 5"));
        assert!(!ok("ctl apply apps/api"), "a plan, not a module");
        assert!(ok("ctl init a --upgrade --wait"));
        assert!(!ok("ctl init a --upgrade --show"), "nothing to show yet");
    }
}
