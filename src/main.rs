mod app;
mod config;
mod control;
mod control_socket;
mod ctl;
mod discovery;
mod engine;
mod lock;
mod module;
mod plan_cache;
mod runner;
mod signals;
mod skill;
mod state;
mod task;
mod ui;
mod util;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::ffi::OsStr;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use app::App;
use config::Config;
use task::{Origin, ResourceCounts, Task, TaskStatus};

#[derive(Parser, Debug)]
#[command(
    name = "rug",
    version,
    about = "Terraform/tofu CLI multiplexer across a module tree",
    long_about = None,
)]
struct Cli {
    /// Root directory to discover modules from (default: current directory).
    #[arg(short, long, default_value = ".")]
    dir: PathBuf,

    /// Also list library modules (those without backend/state signals) in `rug list`.
    #[arg(long)]
    show_library: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run `init` on matching modules.
    Init(RunArgs),
    /// Run `plan` on matching modules.
    Plan(RunArgs),
    /// Run `apply -auto-approve` on matching modules.
    Apply(RunArgs),
    /// Run `destroy -auto-approve` on matching modules.
    Destroy(RunArgs),
    /// Run an arbitrary terraform subcommand on matching modules.
    Exec(ExecArgs),
    /// List discovered modules and exit.
    List,
    /// Talk to a rug that is open in another terminal.
    Ctl(ctl::CtlArgs),
    /// Teach coding agents to use rug.
    Skill(skill::SkillArgs),
}

#[derive(Parser, Debug)]
struct RunArgs {
    /// Run on all discovered root modules (the default without --filter).
    // Never read: it exists so a script can say what it means.
    #[arg(long)]
    all: bool,

    /// Only run on modules whose path, as shown by `rug list`, contains this
    /// substring.
    #[arg(long)]
    filter: Option<String>,

    /// Skip confirmation prompt (for apply and destroy).
    #[arg(long, short = 'y')]
    yes: bool,
}

#[derive(Parser, Debug)]
struct ExecArgs {
    /// The terraform subcommand to run.
    subcommand: String,

    /// Extra arguments passed to the subcommand.
    #[arg(trailing_var_arg = true)]
    extra: Vec<String>,

    /// Run on all discovered root modules (the default without --filter).
    #[arg(long)]
    all: bool,

    /// Only run on modules whose path, as shown by `rug list`, contains this
    /// substring.
    #[arg(long)]
    filter: Option<String>,
}

/// Raise the soft fd limit toward the hard limit. Each cached plan pins one
/// anonymous fd, and macOS defaults the soft limit to 256 — tight for a big
/// monorepo session plus the pipes of concurrently running tasks.
#[cfg(unix)]
fn raise_nofile_soft_limit() {
    unsafe {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 {
            let want = std::cmp::min(4096, lim.rlim_max);
            if lim.rlim_cur < want {
                lim.rlim_cur = want;
                libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
            }
        }
    }
}

/// Exit status: `0` on success; `1` for any error (`Err`, printed as
/// `Error: …`); `128 + signal` when a signal ended the run, returned as a
/// value so the terminal is restored and every child reaped before rug goes.
#[tokio::main]
async fn main() -> Result<ExitCode> {
    #[cfg(unix)]
    raise_nofile_soft_limit();

    let cli = Cli::parse();

    // Before anything else: it has nothing to do with a project.
    if let Some(Commands::Skill(args)) = &cli.command {
        skill::run(args)?;
        return Ok(ExitCode::SUCCESS);
    }

    let root = cli
        .dir
        .canonicalize()
        .with_context(|| format!("--dir {}", cli.dir.display()))?;

    // Before the config and discovery: the open rug has both already, and a
    // client must not need a terraform binary or wait for a tree walk.
    if let Some(Commands::Ctl(args)) = cli.command {
        return Ok(ctl::run(&root, args));
    }

    let mut config = Config::load(&root).context("loading config")?;
    // The flag can only turn library listing on; it must not clobber
    // `show_library_modules = true` from rug.toml.
    config.show_library_modules |= cli.show_library;

    let found = discovery::discover(&root, &config).context("discovering modules")?;
    let all_modules = found.modules;
    // Said where someone is asking why a module is missing, not on every run.
    if !found.skipped_worktrees.is_empty()
        && (matches!(cli.command, Some(Commands::List)) || !all_modules.iter().any(|m| m.is_root()))
    {
        warn(&skipped_worktrees_line(&found.skipped_worktrees));
    }

    match cli.command {
        None => {
            // TUI mode.
            if all_modules.is_empty() {
                anyhow::bail!("No terraform root modules found under {}", root.display());
            }
            let root_modules: Vec<_> = all_modules.into_iter().filter(|m| m.is_root()).collect();
            if root_modules.is_empty() {
                anyhow::bail!("No terraform root modules found under {}", root.display());
            }
            let mut app = App::new(config, root.clone(), root_modules);
            if let Some(sig) = ui::run_tui(&mut app)? {
                // The terminal is restored by now, so this is safe to print.
                warn(&format!("rug: stopped by {}", sig.name()));
                return Ok(ExitCode::from(sig.exit_code()));
            }
        }

        Some(Commands::List) => {
            match &config.source {
                Some(path) => emit(&format!("config: {}", path.display())),
                None => emit("config: (defaults)"),
            }
            if all_modules.is_empty() {
                emit(&format!("No modules found under {}", root.display()));
            } else {
                for m in &all_modules {
                    let tag = if m.is_root() { "" } else { " (library)" };
                    emit(&format!("{}{}", m.display_name, tag));
                }
            }
        }

        // Handled before the config was loaded.
        Some(Commands::Ctl(_) | Commands::Skill(_)) => {}

        Some(Commands::Init(args)) => {
            return run_headless_cmd(&config, &all_modules, "init", &[], &args, false).await;
        }
        Some(Commands::Plan(args)) => {
            return run_headless_cmd(&config, &all_modules, "plan", &[], &args, false).await;
        }
        Some(Commands::Apply(args)) => {
            return run_headless_cmd(
                &config,
                &all_modules,
                "apply",
                &["-auto-approve".to_string()],
                &args,
                true,
            )
            .await;
        }
        Some(Commands::Destroy(args)) => {
            return run_headless_cmd(
                &config,
                &all_modules,
                "destroy",
                &["-auto-approve".to_string()],
                &args,
                true,
            )
            .await;
        }
        Some(Commands::Exec(e)) => {
            let ra = RunArgs {
                all: e.all,
                filter: e.filter,
                yes: true,
            };
            return run_headless_cmd(&config, &all_modules, &e.subcommand, &e.extra, &ra, false)
                .await;
        }
    }

    Ok(ExitCode::SUCCESS)
}

/// Write one line to stdout, ignoring a failed write.
///
/// `println!` panics when stdout is gone, and headless mode has to keep
/// draining after exactly that: on a SIGHUP the terminal is dead while the
/// children are still shutting down. A panic there would drop the runtime
/// and SIGKILL them (`kill_on_drop`) halfway through releasing their locks.
fn emit(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stdout().lock(), "{line}");
}

/// `emit` for stderr: rug's own notices, kept out of the per-module stream.
fn warn(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

/// Why the modules of these linked git worktrees are not listed.
fn skipped_worktrees_line(names: &[String]) -> String {
    let s = if names.len() == 1 { "" } else { "s" };
    format!(
        "rug: skipped {} linked git worktree{s}: {}",
        names.len(),
        names.join(", ")
    )
}

/// Whether rug may let ANSI colour through: only to a terminal, and never
/// when `NO_COLOR` is set to a non-empty value (<https://no-color.org>; an
/// empty value does not count). Takes both as parameters so tests need not
/// touch the process environment.
///
/// Headless asks it twice, because the two streams differ: stdout carries the
/// child's colour, stderr carries rug's own summary.
fn color_enabled(is_terminal: bool, no_color: Option<&OsStr>) -> bool {
    is_terminal && no_color.is_none_or(|v| v.is_empty())
}

/// One line of the per-module stream: `[module] line`, with the child's ANSI
/// escapes removed, or all but its colours if `color` is set: provider output
/// has no business writing the clipboard or moving the cursor.
///
/// Stripping here, rather than passing `-no-color` to the binary, is what
/// makes it work for every subcommand: `-no-color` is accepted by `plan`,
/// `apply`, `init` and `validate`, but `workspace list`, `state list` and
/// `fmt -check` reject it as an unknown flag, and `rug exec` runs whatever it
/// is given (the reason prompting is switched off with `TF_INPUT`, not
/// `-input=false`). It also catches the colour in terraform's error
/// diagnostics, which a flag the subcommand rejected would never reach. The
/// task keeps the raw line, so the TUI and the count/lock parsers — which
/// already strip — are untouched.
fn stream_line(module_name: &str, line: &str, color: bool) -> String {
    if color {
        format!("[{module_name}] {}", util::keep_sgr(line))
    } else {
        format!("[{module_name}] {}", util::strip_ansi(line))
    }
}

/// A task's wall time as `0.4s`, `12s`, `1m05s` or `1h02m`; `-` if it never
/// started (cancelled while queued).
fn format_duration(d: Option<Duration>) -> String {
    let Some(d) = d else { return "-".to_string() };
    let secs = d.as_secs();
    match secs {
        0..=9 => format!("{:.1}s", d.as_secs_f64()),
        10..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// `+add ~change -destroy`, then any import/forget as `, N import`. A plan
/// with nothing to do reads `no changes`. Empty when the command produced no
/// summary line (init, validate, a task that failed before reaching it).
fn format_counts(counts: Option<&ResourceCounts>) -> String {
    let Some(c) = counts.filter(|c| c.has_summary) else {
        return String::new();
    };
    if c.no_changes {
        return "no changes".to_string();
    }
    let mut out = format!("+{} ~{} -{}", c.add, c.change, c.destroy);
    if c.import > 0 {
        out.push_str(&format!(", {} import", c.import));
    }
    if c.forget > 0 {
        out.push_str(&format!(", {} forget", c.forget));
    }
    out
}

/// The status as a lowercase word, wrapped in a colour when `color` is set.
/// `pad` is applied before the escapes go on, so columns line up either way.
fn status_cell(status: &TaskStatus, pad: usize, color: bool) -> String {
    let (word, code) = match status {
        TaskStatus::Success => ("success", "32"),
        TaskStatus::Failed => ("failed", "31"),
        TaskStatus::Cancelled | TaskStatus::Cancelling => ("cancelled", "33"),
        TaskStatus::Pending => ("pending", "33"),
        TaskStatus::Running => ("running", "33"),
    };
    let padded = format!("{word:<pad$}");
    if color {
        format!("\x1b[{code}m{padded}\x1b[0m")
    } else {
        padded
    }
}

/// The end-of-run summary for headless mode: one row per task in the order
/// given (name, status, duration, resource counts), then a one-line total.
///
/// A single task gets just the one line — its row and a total would say the
/// same thing twice. Counts only appear for tasks that parsed a summary line,
/// i.e. plan, apply and destroy. Pure — tasks in, lines out — so the caller
/// decides where it is printed and whether `color` applies.
fn summary_lines(tasks: &[&Task], color: bool) -> Vec<String> {
    let count = |status: TaskStatus| tasks.iter().filter(|t| t.status == status).count();
    let mut tally = Vec::new();
    for (n, label) in [
        (count(TaskStatus::Success), "succeeded"),
        (count(TaskStatus::Failed), "failed"),
        (count(TaskStatus::Cancelled), "cancelled"),
    ] {
        if n > 0 {
            tally.push(format!("{n} {label}"));
        }
    }

    // Parallel tasks overlap, so the run's wall time is first start to last
    // finish, not the sum of the rows.
    let first_start = tasks.iter().filter_map(|t| t.started_at).min();
    let last_finish = tasks.iter().filter_map(|t| t.finished_at).max();
    let wall = first_start
        .zip(last_finish)
        .map(|(s, f)| f.saturating_duration_since(s));

    let with_counts: Vec<&ResourceCounts> = tasks
        .iter()
        .filter_map(|t| t.resource_counts.as_ref())
        .filter(|c| c.has_summary)
        .collect();
    let total_counts = (!with_counts.is_empty()).then(|| {
        let sum = |f: fn(&ResourceCounts) -> u32| with_counts.iter().map(|c| f(c)).sum::<u32>();
        ResourceCounts {
            add: sum(|c| c.add),
            change: sum(|c| c.change),
            destroy: sum(|c| c.destroy),
            import: sum(|c| c.import),
            forget: sum(|c| c.forget),
            no_changes: with_counts.iter().all(|c| c.no_changes),
            has_summary: true,
        }
    });

    if let [task] = tasks {
        let mut line = format!(
            "rug: {}: {} in {}",
            task.module_name,
            status_cell(&task.status, 0, color),
            format_duration(task.elapsed())
        );
        let counts = format_counts(task.resource_counts.as_ref());
        if !counts.is_empty() {
            line.push_str(&format!(", {counts}"));
        }
        return vec![line];
    }

    let name_w = tasks.iter().map(|t| t.module_name.len()).max().unwrap_or(0);
    // "cancelled" is the widest label, but size to what is there so an
    // all-success run is not padded for a status it does not have.
    let status_w = tasks
        .iter()
        .map(|t| status_cell(&t.status, 0, false).len())
        .max()
        .unwrap_or(0);
    let durations: Vec<String> = tasks.iter().map(|t| format_duration(t.elapsed())).collect();
    let dur_w = durations.iter().map(String::len).max().unwrap_or(0);

    let mut lines = vec!["rug: summary".to_string()];
    for (task, dur) in tasks.iter().zip(&durations) {
        let mut row = format!(
            "  {:<name_w$}  {}  {dur:>dur_w$}",
            task.module_name,
            status_cell(&task.status, status_w, color),
        );
        let counts = format_counts(task.resource_counts.as_ref());
        if !counts.is_empty() {
            row.push_str(&format!("  {counts}"));
        }
        lines.push(row.trim_end().to_string());
    }

    let mut total = format!("rug: {} modules: {}", tasks.len(), tally.join(", "));
    if let Some(wall) = wall {
        total.push_str(&format!(" in {}", format_duration(Some(wall))));
    }
    let counts = format_counts(total_counts.as_ref());
    if !counts.is_empty() {
        total.push_str(&format!(", {counts}"));
    }
    lines.push(total);
    lines
}

async fn run_headless_cmd(
    config: &Config,
    all_modules: &[module::Module],
    command: &str,
    extra_args: &[String],
    run_args: &RunArgs,
    needs_confirm: bool,
) -> Result<ExitCode> {
    let filter = run_args.filter.as_deref().unwrap_or("");
    // Every path contains "", so `destroy -y --filter "$UNSET"` would hit
    // every module. Someone who passes a filter means to narrow the run.
    if run_args.filter.is_some() && filter.is_empty() {
        anyhow::bail!("--filter is empty; leave it out to run on every module");
    }
    let modules: Vec<&module::Module> = all_modules
        .iter()
        .filter(|m| m.is_root())
        .filter(|m| filter.is_empty() || m.display_name.contains(filter))
        .collect();

    if modules.is_empty() {
        anyhow::bail!("no matching root modules found");
    }

    if needs_confirm && !run_args.yes {
        confirm_headless(command, &modules)?;
    }

    run_headless(config, &modules, command, extra_args).await
}

/// Print a confirmation prompt to stderr and read a response from stdin.
/// Returns Ok(()) if the user confirmed, `Err` if they declined.
fn confirm_headless(command: &str, modules: &[&module::Module]) -> Result<()> {
    use std::io::{self, BufRead, Write};

    let cmd = command.to_uppercase();
    let n = modules.len();
    let noun = if n == 1 { "module" } else { "modules" };

    eprintln!("\nAbout to run {cmd} on {n} {noun}:");
    for m in modules {
        eprintln!("  • {}", m.display_name);
    }
    eprint!("\nContinue? [y/N] ");
    io::stderr().flush().ok();

    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    let answer = line.trim().to_lowercase();

    if answer != "y" && answer != "yes" {
        anyhow::bail!("aborted by user");
    }

    Ok(())
}

/// Run `command` on every module in `modules`, streaming output to stdout,
/// via the same `TaskEngine` the TUI uses.
///
/// Two consequences of sharing the engine:
/// - Termination is driven by `engine.has_active_tasks()`, not by the event
///   channel closing: the engine holds its own sender for the whole run.
/// - Output lines stay buffered in `Task.output_lines` after they are printed,
///   so a very chatty run costs memory.
///
/// When every task has finished — including after a signal — a per-module
/// summary goes to stderr (`summary_lines`), ahead of the closing `Error:` or
/// `rug: stopped by` line, so stdout stays a pure `[module] line` stream.
///
/// SIGINT, SIGTERM and SIGHUP do not end the run by themselves: the first
/// one interrupts every task (`TaskEngine::shutdown`) and the loop keeps
/// streaming until the children have exited; a second one SIGKILLs them.
/// There is deliberately no timer between the two — whoever sent the signal
/// (a person, a CI runner with its own kill timeout) owns the decision to
/// stop waiting for terraform. An interrupted run returns `128 + signal`
/// whatever the individual tasks did: it did not finish, and a caller needs
/// to tell that from terraform failing (`1`).
async fn run_headless(
    config: &Config,
    modules: &[&module::Module],
    command: &str,
    extra_args: &[String],
) -> Result<ExitCode> {
    use engine::{EngineUpdate, TaskEngine, TaskSpec};

    // Decided once. The child's colour goes to stdout, rug's own summary to
    // stderr, and either can be a terminal while the other is a file.
    let no_color = std::env::var_os("NO_COLOR");
    let stream_color = color_enabled(std::io::stdout().is_terminal(), no_color.as_deref());
    let summary_color = color_enabled(std::io::stderr().is_terminal(), no_color.as_deref());

    // Before the first spawn, so there is never a child without a handler
    // looking after it — and after the confirmation prompt, where Ctrl-C
    // should still just abort.
    let mut signals = signals::Signals::install().context("installing signal handlers")?;
    let mut stopped_by = None;

    let mut engine = TaskEngine::new(config.binary.clone(), config.parallelism);

    let task_ids: Vec<usize> = modules
        .iter()
        .map(|module| {
            engine.push_task(TaskSpec {
                module_path: module.path.clone(),
                module_name: module.display_name.clone(),
                command: command.to_string(),
                args: extra_args.to_vec(),
                plan_output: None,
                targets: Vec::new(),
                apply_plan: None,
                origin: Origin::User,
            })
        })
        .collect();

    while engine.has_active_tasks() {
        tokio::select! {
            update = engine.next_update() => match update {
                Some(EngineUpdate::Line { task_id }) => {
                    if let Some(task) = engine.task(task_id) {
                        if let Some(line) = task.output_lines.last() {
                            emit(&stream_line(&task.module_name, line, stream_color));
                        }
                    }
                }
                Some(EngineUpdate::Started) | Some(EngineUpdate::Finished { .. }) => {}
                // Channel closed unexpectedly (shouldn't happen — the engine
                // holds its own sender for as long as it's alive).
                None => break,
            },
            sig = signals.recv() => {
                if stopped_by.is_none() {
                    stopped_by = Some(sig);
                    engine.shutdown();
                    // A terminal echoes Ctrl-C as `^C` with no newline.
                    if sig == signals::Signal::Interrupt && std::io::stderr().is_terminal() {
                        warn("");
                    }
                    warn(&format!(
                        "rug: {} received: interrupting tasks and waiting for them to exit \
                         (signal again to kill them)",
                        sig.name()
                    ));
                } else {
                    engine.force_shutdown();
                    warn(&format!("rug: {} received again: killing tasks", sig.name()));
                }
            }
        }
    }

    let count = |status: TaskStatus| {
        task_ids
            .iter()
            .filter(|&&id| engine.task(id).is_some_and(|t| t.status == status))
            .count()
    };
    let failed = count(TaskStatus::Failed);

    // Before the closing line below, so that stays the last thing printed.
    let finished: Vec<&Task> = task_ids.iter().filter_map(|&id| engine.task(id)).collect();
    for line in summary_lines(&finished, summary_color) {
        warn(&line);
    }

    if let Some(sig) = stopped_by {
        warn(&format!(
            "rug: stopped by {}: {} task(s) cancelled, {failed} failed",
            sig.name(),
            count(TaskStatus::Cancelled),
        ));
        return Ok(ExitCode::from(sig.exit_code()));
    }

    if failed > 0 {
        anyhow::bail!("{failed} task(s) failed");
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn os(s: &str) -> Option<&OsStr> {
        Some(OsStr::new(s))
    }

    #[test]
    fn color_needs_a_terminal() {
        assert!(color_enabled(true, None));
        assert!(!color_enabled(false, None));
    }

    /// `NO_COLOR` counts only when non-empty, and then wins over a terminal.
    #[test]
    fn no_color_overrides_a_terminal() {
        assert!(!color_enabled(true, os("1")));
        assert!(!color_enabled(true, os("0")));
        assert!(!color_enabled(true, os("anything")));
        assert!(color_enabled(true, os("")));
        assert!(!color_enabled(false, os("")));
    }

    #[test]
    fn stream_line_strips_ansi_unless_color_is_on() {
        let raw = "\x1b[1m\x1b[32mPlan: 1 to add\x1b[0m";
        assert_eq!(stream_line("vpc", raw, false), "[vpc] Plan: 1 to add");
        assert_eq!(stream_line("vpc", raw, true), format!("[vpc] {raw}"));
        assert_eq!(stream_line("vpc", "plain", false), "[vpc] plain");
    }

    /// A task that started `start_ms` after `base` and ran for `ms`.
    fn task(name: &str, command: &str, status: TaskStatus, ms: u64, base: Instant) -> Task {
        task_at(name, command, status, 0, ms, base)
    }

    fn task_at(
        name: &str,
        command: &str,
        status: TaskStatus,
        start_ms: u64,
        ms: u64,
        base: Instant,
    ) -> Task {
        let started = base + Duration::from_millis(start_ms);
        Task {
            id: 0,
            module_path: PathBuf::from(name),
            module_name: name.to_string(),
            command: command.to_string(),
            status,
            output_lines: Vec::new(),
            started_at: Some(started),
            finished_at: Some(started + Duration::from_millis(ms)),
            plan_output: None,
            targets: Vec::new(),
            apply_plan: None,
            resource_counts: None,
            cancel_handle: None,
            origin: Origin::User,
        }
    }

    fn counts(add: u32, change: u32, destroy: u32) -> Option<ResourceCounts> {
        Some(ResourceCounts {
            add,
            change,
            destroy,
            has_summary: true,
            ..Default::default()
        })
    }

    #[test]
    fn duration_formats() {
        let ms = |n| format_duration(Some(Duration::from_millis(n)));
        assert_eq!(ms(400), "0.4s");
        assert_eq!(ms(9_940), "9.9s");
        assert_eq!(ms(12_900), "12s");
        assert_eq!(ms(65_000), "1m05s");
        assert_eq!(ms(3_720_000), "1h02m");
        assert_eq!(format_duration(None), "-");
    }

    #[test]
    fn count_formats() {
        assert_eq!(format_counts(None), "");
        assert_eq!(format_counts(counts(2, 1, 3).as_ref()), "+2 ~1 -3");
        let mut c = counts(1, 0, 0).unwrap();
        c.import = 2;
        c.forget = 1;
        assert_eq!(format_counts(Some(&c)), "+1 ~0 -0, 2 import, 1 forget");
        let none = ResourceCounts {
            no_changes: true,
            has_summary: true,
            ..Default::default()
        };
        assert_eq!(format_counts(Some(&none)), "no changes");
        // Parsed nothing: no summary line, so nothing to show.
        assert_eq!(format_counts(Some(&ResourceCounts::default())), "");
    }

    #[test]
    fn summary_aligns_columns_in_module_order() {
        let base = Instant::now();
        let mut a = task("apps/api", "plan", TaskStatus::Success, 2_300, base);
        a.resource_counts = counts(2, 0, 0);
        let mut b = task("web", "plan", TaskStatus::Failed, 800, base);
        b.resource_counts = None;
        let mut c = task("data/warehouse", "plan", TaskStatus::Success, 14_000, base);
        c.resource_counts = counts(0, 1, 3);
        let d = task("late", "plan", TaskStatus::Cancelled, 0, base);
        let lines = summary_lines(&[&a, &b, &c, &d], false);
        assert_eq!(
            lines,
            vec![
                "rug: summary",
                "  apps/api        success    2.3s  +2 ~0 -0",
                "  web             failed     0.8s",
                "  data/warehouse  success     14s  +0 ~1 -3",
                "  late            cancelled  0.0s",
                "rug: 4 modules: 2 succeeded, 1 failed, 1 cancelled in 14s, +2 ~1 -3",
            ]
        );
    }

    /// Rows are only as wide as their widest cell: no `cancelled`-sized
    /// status column when nothing was cancelled.
    #[test]
    fn summary_is_no_wider_than_it_needs_to_be() {
        let base = Instant::now();
        let a = task("a", "init", TaskStatus::Success, 1_000, base);
        let b = task("b", "init", TaskStatus::Success, 1_000, base);
        assert_eq!(
            summary_lines(&[&a, &b], false),
            vec![
                "rug: summary",
                "  a  success  1.0s",
                "  b  success  1.0s",
                "rug: 2 modules: 2 succeeded in 1.0s",
            ]
        );
    }

    /// Parallel tasks overlap: the total is first start to last finish.
    #[test]
    fn total_time_is_wall_clock_not_the_sum() {
        let base = Instant::now();
        let a = task_at("a", "plan", TaskStatus::Success, 0, 4_000, base);
        let b = task_at("b", "plan", TaskStatus::Success, 1_000, 5_000, base);
        let lines = summary_lines(&[&a, &b], false);
        assert_eq!(lines.last().unwrap(), "rug: 2 modules: 2 succeeded in 6.0s");
    }

    #[test]
    fn single_task_is_one_line() {
        let base = Instant::now();
        let mut t = task("infra/vpc", "apply", TaskStatus::Success, 12_000, base);
        t.resource_counts = counts(3, 0, 0);
        assert_eq!(
            summary_lines(&[&t], false),
            vec!["rug: infra/vpc: success in 12s, +3 ~0 -0"]
        );
        let f = task("infra/vpc", "validate", TaskStatus::Failed, 500, base);
        assert_eq!(
            summary_lines(&[&f], false),
            vec!["rug: infra/vpc: failed in 0.5s"]
        );
    }

    /// A task cancelled while queued never started: `-`, and it does not
    /// stretch the wall time.
    #[test]
    fn never_started_task_shows_a_dash() {
        let base = Instant::now();
        let a = task("a", "plan", TaskStatus::Cancelled, 3_000, base);
        let mut b = task("b", "plan", TaskStatus::Cancelled, 0, base);
        b.started_at = None;
        let lines = summary_lines(&[&a, &b], false);
        assert_eq!(lines[2], "  b  cancelled     -");
        assert_eq!(lines[3], "rug: 2 modules: 2 cancelled in 3.0s");
    }

    #[test]
    fn color_wraps_the_status_without_breaking_alignment() {
        let base = Instant::now();
        let a = task("a", "init", TaskStatus::Success, 1_000, base);
        let b = task("b", "init", TaskStatus::Failed, 1_000, base);
        let plain = summary_lines(&[&a, &b], false);
        let colored = summary_lines(&[&a, &b], true);
        assert!(colored[1].contains("\x1b[32msuccess\x1b[0m"));
        assert!(colored[2].contains("\x1b[31mfailed "));
        // Same text once the escapes are gone.
        let stripped: Vec<String> = colored.iter().map(|l| util::strip_ansi(l)).collect();
        assert_eq!(stripped, plain);
        assert!(plain.iter().all(|l| !l.contains('\x1b')));
    }

    #[test]
    fn totals_sum_import_and_forget() {
        let base = Instant::now();
        let mut a = task("a", "plan", TaskStatus::Success, 1_000, base);
        let mut c = counts(1, 0, 0).unwrap();
        c.import = 1;
        a.resource_counts = Some(c.clone());
        let mut b = task("b", "plan", TaskStatus::Success, 1_000, base);
        c.forget = 2;
        b.resource_counts = Some(c);
        let lines = summary_lines(&[&a, &b], false);
        assert_eq!(
            lines.last().unwrap(),
            "rug: 2 modules: 2 succeeded in 1.0s, +2 ~0 -0, 2 import, 2 forget"
        );
    }
}
