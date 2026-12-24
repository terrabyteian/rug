mod app;
mod config;
mod control;
mod control_socket;
mod ctl;
mod discovery;
mod engine;
mod lock;
mod module;
mod output_search;
mod plan_cache;
mod plan_first;
mod plan_inputs;
mod runner;
mod signals;
mod skill;
mod state;
mod task;
mod ui;
mod util;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::ffi::{OsStr, OsString};
use std::io::IsTerminal;
use std::num::NonZeroUsize;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use app::App;
use config::Config;
use engine::{EngineUpdate, TaskEngine, TaskSpec};
use signals::{Signal, Signals};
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
    /// Plan matching modules, show what would change, and apply those plans if
    /// you agree. With -y, run `apply -auto-approve` instead.
    Apply(RunArgs),
    /// Plan to destroy matching modules, show what would go, and do it if you
    /// agree. With -y, run `destroy -auto-approve` instead.
    Destroy(RunArgs),
    /// Run an arbitrary terraform subcommand on matching modules.
    Exec(ExecArgs),
    /// List discovered modules and exit.
    List(SelectArgs),
    /// Talk to a rug that is open in another terminal.
    Ctl(ctl::CtlArgs),
    /// Teach coding agents to use rug.
    Skill(skill::SkillArgs),
}

/// Which modules a command is for. Resolved by `select_modules`.
#[derive(clap::Args, Debug, Default)]
struct SelectArgs {
    /// Only modules whose path, as shown by `rug list`, contains this
    /// substring. Repeat it to add modules that contain another.
    #[arg(long, value_name = "STRING")]
    filter: Vec<String>,

    /// Leave out modules whose path contains this substring, even if --filter
    /// matches them. Can be repeated. It is an error if it matches no module.
    #[arg(long, value_name = "STRING")]
    exclude: Vec<String>,
}

impl SelectArgs {
    fn selects(&self, m: &module::Module) -> bool {
        let matches = |any: &[String]| any.iter().any(|s| m.display_name.contains(s.as_str()));
        (self.filter.is_empty() || matches(&self.filter)) && !matches(&self.exclude)
    }
}

/// The flags every command that runs terraform takes.
#[derive(clap::Args, Debug)]
struct RunFlags {
    /// Run on all discovered root modules (the default without --filter).
    // Never read: it exists so a script can say what it means.
    #[arg(long)]
    all: bool,

    #[command(flatten)]
    select: SelectArgs,

    /// How many modules to run at once, instead of `parallelism` in rug.toml.
    #[arg(long, value_name = "N")]
    parallelism: Option<NonZeroUsize>,
}

#[derive(Parser, Debug)]
struct RunArgs {
    #[command(flatten)]
    flags: RunFlags,

    /// Don't plan first and don't ask (for apply and destroy).
    #[arg(long, short = 'y')]
    yes: bool,

    /// Extra arguments passed to terraform.
    #[arg(last = true)]
    extra: Vec<String>,
}

#[derive(Parser, Debug)]
struct ExecArgs {
    /// The terraform subcommand to run.
    subcommand: String,

    /// Extra arguments passed to the subcommand. rug's own options go before
    /// them.
    #[arg(trailing_var_arg = true)]
    extra: Vec<String>,

    #[command(flatten)]
    flags: RunFlags,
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
        && (matches!(cli.command, Some(Commands::List(_)))
            || !all_modules.iter().any(|m| m.is_root()))
    {
        warn(&skipped_worktrees_line(&found.skipped_worktrees));
    }

    match cli.command {
        None => {
            // TUI mode.
            let libraries = all_modules.iter().filter(|m| !m.is_root()).count();
            let root_modules: Vec<_> = all_modules.into_iter().filter(|m| m.is_root()).collect();
            if root_modules.is_empty() {
                anyhow::bail!(no_root_modules(
                    &format!("No terraform root modules found under {}", root.display()),
                    libraries,
                    &config,
                ));
            }
            let mut app = App::new(config, root.clone(), root_modules);
            if let Some(sig) = ui::run_tui(&mut app)? {
                // The terminal is restored by now, so this is safe to print.
                warn(&format!("rug: stopped by {}", sig.name()));
                return Ok(ExitCode::from(sig.exit_code()));
            }
        }

        Some(Commands::List(select)) => {
            // First, so that a bad selection prints nothing to stdout.
            let listed: Vec<_> = all_modules
                .iter()
                .filter(|m| m.is_root() || config.show_library_modules)
                .collect();
            let nothing_to_list = listed.is_empty();
            let modules = select_modules(listed, &select)?;
            if modules.is_empty() && !nothing_to_list {
                let libraries = selected_libraries(&all_modules, &select);
                anyhow::bail!(no_root_modules(
                    "no matching modules found",
                    libraries,
                    &config
                ));
            }
            match &config.source {
                Some(path) => emit(&format!("config: {}", path.display())),
                None => emit("config: (defaults)"),
            }
            if all_modules.is_empty() {
                emit(&format!("No modules found under {}", root.display()));
            } else if nothing_to_list {
                emit(&format!("No root modules found under {}", root.display()));
                warn(&discovery::library_hint(all_modules.len(), &config.binary));
            } else {
                for m in modules {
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
            check_plan_args(&args.extra)?;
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
            let argv: Vec<_> = std::env::args_os().collect();
            check_exec_args(&argv, &e)?;
            let ra = RunArgs {
                flags: e.flags,
                yes: true,
                extra: e.extra,
            };
            return run_headless_cmd(&config, &all_modules, &e.subcommand, &[], &ra, false).await;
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
/// with nothing to do reads `no changes`, and one that only saves new output
/// values `outputs only`. Empty when the command produced no
/// summary line (init, validate, a task that failed before reaching it).
fn format_counts(counts: Option<&ResourceCounts>) -> String {
    let Some(c) = counts.filter(|c| c.has_summary) else {
        return String::new();
    };
    if c.no_changes {
        return "no changes".to_string();
    }
    if c.outputs_only {
        return "outputs only".to_string();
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

    let total_counts =
        ResourceCounts::total(tasks.iter().filter_map(|t| t.resource_counts.as_ref()));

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

/// The modules of `candidates` that `select` asks for, in the same order: those
/// that contain any `--filter` (all of them without one) and no `--exclude`.
///
/// Values that can't mean what the user thinks are errors, because the run
/// they would widen may be a `destroy -y`:
/// - An empty one, usually an unset variable in a script. Every path contains
///   "", so `--filter ""` would select everything and `--exclude ""` nothing.
/// - An `--exclude` that matches no candidate, usually a typo. A warning would
///   scroll past while the module it was meant to protect is destroyed. It is
///   looked up among all candidates, not just the filtered ones: a module that
///   exists but was not going to run anyway is as safe as the user wanted.
///
/// An empty result is not an error here: callers word that themselves.
fn select_modules<'a>(
    candidates: Vec<&'a module::Module>,
    select: &SelectArgs,
) -> Result<Vec<&'a module::Module>> {
    if select.filter.iter().any(String::is_empty) {
        anyhow::bail!("--filter is empty; leave it out to select every module");
    }
    if select.exclude.iter().any(String::is_empty) {
        anyhow::bail!("--exclude is empty; leave it out to exclude nothing");
    }
    for ex in &select.exclude {
        // With no modules at all, that is the problem to report.
        if !candidates.is_empty() && !candidates.iter().any(|m| m.display_name.contains(ex)) {
            anyhow::bail!("--exclude {ex:?} matches no module, so it would protect nothing");
        }
    }
    Ok(candidates
        .into_iter()
        .filter(|m| select.selects(m))
        .collect())
}

/// How many library modules `select` picks: the ones a user who got no root
/// module may have meant.
fn selected_libraries(all_modules: &[module::Module], select: &SelectArgs) -> usize {
    all_modules
        .iter()
        .filter(|m| !m.is_root() && select.selects(m))
        .count()
}

/// Refuse the one `plan` argument that would make rug's report false: with
/// `-detailed-exitcode` a plan that worked and found changes exits 2, and
/// every non-zero exit is a failed task. Anything else is terraform's to judge.
fn check_plan_args(extra: &[String]) -> Result<()> {
    let is_it = |a: &String| {
        let name = a.split('=').next().unwrap_or(a);
        matches!(name, "-detailed-exitcode" | "--detailed-exitcode")
    };
    if extra.iter().any(is_it) {
        anyhow::bail!(
            "-detailed-exitcode is not supported: a plan with changes would be reported as \
             failed; leave it out and read the resource counts in the summary"
        );
    }
    Ok(())
}

/// Refuse one of rug's own flags among the arguments of an `exec`, where it goes
/// to terraform: `exec state list --filter a` would run in every module. A `--`
/// before it says that it is meant for terraform. `argv` is the whole command
/// line, because clap doesn't tell whether there was one. The arguments are the
/// end of it.
fn check_exec_args(argv: &[OsString], exec: &ExecArgs) -> Result<()> {
    let before = &argv[..argv.len().saturating_sub(exec.extra.len())];
    if before.iter().any(|a| a == "--") {
        return Ok(());
    }
    // From the definition, so that a new flag is included.
    let flags = <RunFlags as clap::Args>::augment_args(clap::Command::new("exec"));
    let is_rugs = |arg: &str| {
        let name = arg.strip_prefix("--").and_then(|a| a.split('=').next());
        name.is_some_and(|name| flags.get_arguments().any(|f| f.get_long() == Some(name)))
    };
    let mut extra = exec.extra.iter().take_while(|a| *a != "--");
    if let Some(flag) = extra.find(|a| is_rugs(a)) {
        let flag = flag.split('=').next().unwrap_or(flag);
        let command = &exec.subcommand;
        anyhow::bail!(
            "{flag} is after the arguments for `{command}`, where rug doesn't read it; put it \
             before `{command}`, or put `--` before `{command}` to pass it to terraform"
        );
    }
    Ok(())
}

/// `rug_args` are the ones rug itself adds. The user's follow them, so that a
/// positional argument (a plan file for `apply`) stays behind every flag,
/// where terraform wants it.
async fn run_headless_cmd(
    config: &Config,
    all_modules: &[module::Module],
    command: &str,
    rug_args: &[String],
    run_args: &RunArgs,
    needs_confirm: bool,
) -> Result<ExitCode> {
    let roots = all_modules.iter().filter(|m| m.is_root()).collect();
    let modules = select_modules(roots, &run_args.flags.select)?;

    if modules.is_empty() {
        let libraries = selected_libraries(all_modules, &run_args.flags.select);
        anyhow::bail!(no_root_modules(
            "no matching root modules found",
            libraries,
            config
        ));
    }

    let parallelism = run_args
        .flags
        .parallelism
        .map_or(config.parallelism, NonZeroUsize::get);
    let mut run = HeadlessRun::new(config, parallelism)?;

    if needs_confirm && !run_args.yes {
        let extra = &run_args.extra;
        let env = |name: &str| Some(std::env::var_os(name)?.to_string_lossy().into_owned());
        let steps = plan_first::Steps::split(command, extra, env);
        match steps.and_then(|s| plan_first::check_backends(&modules).map(|()| s)) {
            Ok(steps) => {
                return plan_first::run(&mut run, command, &modules, &steps, extra).await;
            }
            Err(why_not) => {
                warn(&unplanned_lines(command, &modules, &why_not));
                if let Some(stopped) = run.confirm(extra).await? {
                    return Ok(stopped);
                }
            }
        }
    }

    let args = [rug_args, &run_args.extra].concat();
    let specs = modules
        .iter()
        .map(|m| task_spec(m, command, args.clone()))
        .collect();
    let ids = run.run(specs).await;
    run.finish(&ids)
}

/// Arguments as one line for a person to check. One that has a space, a quote
/// or a control character is quoted and escaped, so it can neither pass for
/// two arguments nor disturb the terminal.
fn format_args_line(args: &[String]) -> String {
    let plain = |c: char| c.is_alphanumeric() || "-_=./:,+@%[]".contains(c);
    let quoted: Vec<String> = args
        .iter()
        .map(|a| {
            if !a.is_empty() && a.chars().all(plain) {
                a.clone()
            } else {
                format!("{a:?}")
            }
        })
        .collect();
    quoted.join(" ")
}

/// `message` for a run without root modules, plus the reason if there are
/// `libraries` library modules in their place.
fn no_root_modules(message: &str, libraries: usize, config: &Config) -> String {
    match libraries {
        0 => message.to_string(),
        n => format!("{message}\n{}", discovery::library_hint(n, &config.binary)),
    }
}

/// What a prompt says when there is no plan to show.
fn unplanned_lines(command: &str, modules: &[&module::Module], why_not: &str) -> String {
    let n = modules.len();
    let noun = if n == 1 { "module" } else { "modules" };
    let mut text = format!("\nAbout to run {} on {n} {noun}:", command.to_uppercase());
    for m in modules {
        text.push_str(&format!("\n  • {}", m.display_name));
    }
    text.push_str(&format!("\n\nNot planned first: {why_not}."));
    text
}

/// A task as headless mode runs it, without a plan to write or to apply.
fn task_spec(module: &module::Module, command: &str, args: Vec<String>) -> TaskSpec {
    TaskSpec {
        module_path: module.path.clone(),
        module_name: module.display_name.clone(),
        command: command.to_string(),
        args,
        plan_output: None,
        targets: Vec::new(),
        apply_plan: None,
        origin: Origin::User,
    }
}

/// One headless command: the same `TaskEngine` the TUI uses, plus what the
/// steps of a command share. Most have one step; `plan_first` has two.
///
/// Two consequences of sharing the engine:
/// - Termination is driven by `engine.has_active_tasks()`, not by the event
///   channel closing: the engine holds its own sender for the whole run.
/// - Output lines stay buffered in `Task.output_lines` after they are printed,
///   so a very chatty run costs memory.
struct HeadlessRun {
    engine: TaskEngine,
    signals: Signals,
    /// The first signal that arrived while tasks were running.
    stopped_by: Option<Signal>,
    /// Decided once. The child's colour goes to stdout, rug's own text to
    /// stderr, and either can be a terminal while the other is a file.
    stream_color: bool,
    summary_color: bool,
}

impl HeadlessRun {
    fn new(config: &Config, parallelism: usize) -> Result<Self> {
        let no_color = std::env::var_os("NO_COLOR");
        Ok(Self {
            engine: TaskEngine::new(config.binary.clone(), parallelism),
            // Before the first spawn, so there is never a child without a
            // handler looking after it.
            signals: Signals::install().context("installing signal handlers")?,
            stopped_by: None,
            stream_color: color_enabled(std::io::stdout().is_terminal(), no_color.as_deref()),
            summary_color: color_enabled(std::io::stderr().is_terminal(), no_color.as_deref()),
        })
    }

    /// Run `specs` to the end, streaming their output to stdout. Returns the
    /// ids of the tasks, in the same order.
    ///
    /// SIGINT, SIGTERM and SIGHUP do not end the run by themselves: the first
    /// one interrupts every task (`TaskEngine::shutdown`) and the loop keeps
    /// streaming until the children have exited; a second one SIGKILLs them.
    /// There is deliberately no timer between the two — whoever sent the signal
    /// (a person, a CI runner with its own kill timeout) owns the decision to
    /// stop waiting for terraform.
    async fn run(&mut self, specs: Vec<TaskSpec>) -> Vec<usize> {
        let engine = &mut self.engine;
        let task_ids = specs.into_iter().map(|s| engine.push_task(s)).collect();

        while engine.has_active_tasks() {
            tokio::select! {
                update = engine.next_update() => match update {
                    Some(EngineUpdate::Line { task_id }) => {
                        if let Some(task) = engine.task(task_id) {
                            if let Some(line) = task.output_lines.last() {
                                emit(&stream_line(&task.module_name, line, self.stream_color));
                            }
                        }
                    }
                    Some(EngineUpdate::Started) | Some(EngineUpdate::Finished) => {}
                    // Channel closed unexpectedly (shouldn't happen — the engine
                    // holds its own sender for as long as it's alive).
                    None => break,
                },
                sig = self.signals.recv() => {
                    if self.stopped_by.is_none() {
                        self.stopped_by = Some(sig);
                        engine.shutdown();
                        end_ctrl_c_line(sig);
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
        task_ids
    }

    /// Report on finished tasks and turn them into an exit status. The
    /// per-module summary (`summary_lines`) goes to stderr, ahead of the closing
    /// `Error:` or `rug: stopped by` line, so stdout stays a pure
    /// `[module] line` stream.
    ///
    /// An interrupted run returns `128 + signal` whatever the individual tasks
    /// did: it did not finish, and a caller needs to tell that from terraform
    /// failing (`1`).
    fn finish(&self, task_ids: &[usize]) -> Result<ExitCode> {
        let finished: Vec<&Task> = task_ids
            .iter()
            .filter_map(|&id| self.engine.task(id))
            .collect();
        let count = |status: TaskStatus| finished.iter().filter(|t| t.status == status).count();
        let failed = count(TaskStatus::Failed);

        // Before the closing line below, so that stays the last thing printed.
        for line in summary_lines(&finished, self.summary_color) {
            warn(&line);
        }

        if let Some(sig) = self.stopped_by {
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

    /// Ask whether to go on, below what the caller has printed about it.
    /// `Ok(None)` is a yes, `Err` a no, and `Ok(Some(_))` the exit status after
    /// a signal, which is not left to wait for an answer.
    async fn confirm(&mut self, extra: &[String]) -> Result<Option<ExitCode>> {
        use std::io::Write;

        // They can change what is being approved: `apply -- -destroy` destroys.
        if !extra.is_empty() {
            warn(&format!("\nExtra arguments: {}", format_args_line(extra)));
        }
        // Keys pressed while the plans were running are no answer to a question
        // that was not on the screen yet.
        let from_terminal = std::io::stdin().is_terminal();
        if from_terminal {
            // SAFETY: a plain libc call; on failure the input just stays.
            unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
        }
        {
            let mut stderr = std::io::stderr().lock();
            let _ = write!(stderr, "\nContinue? [y/N] ");
            let _ = stderr.flush();
        }

        self.answer(move || read_answer(std::io::stdin().lock(), from_terminal))
            .await
    }

    /// The result of `confirm`, given how to read the line with the answer:
    /// `None` if the terminal went away instead (`read_answer`).
    async fn answer(
        &mut self,
        read: impl FnOnce() -> std::io::Result<Option<String>> + Send + 'static,
    ) -> Result<Option<ExitCode>> {
        let stopped = |sig: Signal| {
            end_ctrl_c_line(sig);
            warn(&format!(
                "rug: stopped by {}: nothing was applied",
                sig.name()
            ));
            Ok(Some(ExitCode::from(sig.exit_code())))
        };
        // A thread of its own, because nothing can interrupt the read. The
        // process does not wait for it to exit, as it would for a blocking
        // task of the runtime.
        let (tx, answer) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || tx.send(read()));
        let line = tokio::select! {
            // A signal wins over an answer that is there already.
            biased;
            sig = self.signals.recv() => return stopped(sig),
            line = answer => line.context("reading the answer")??,
        };
        let Some(line) = line else {
            // The read can end before the SIGHUP that comes with it arrives.
            // Under `nohup` none does.
            return match tokio::time::timeout(HANGUP_WAIT, self.signals.recv()).await {
                Ok(sig) => stopped(sig),
                Err(_) => anyhow::bail!("the terminal was closed: nothing was applied"),
            };
        };
        match line.trim().to_lowercase().as_str() {
            "y" | "yes" => Ok(None),
            _ => anyhow::bail!("aborted by user"),
        }
    }

    /// One that a real signal can't reach: other tests raise some.
    #[cfg(test)]
    fn for_test(binary: &str) -> (Self, tokio::sync::mpsc::UnboundedSender<Signal>) {
        let (tx, signals) = Signals::for_test();
        let run = Self {
            engine: TaskEngine::new(binary.to_string(), 2),
            signals,
            stopped_by: None,
            stream_color: false,
            summary_color: false,
        };
        (run, tx)
    }
}

/// How long to wait for the SIGHUP after the terminal went away. It can come from
/// the shell rug was started in, which gets its own first.
const HANGUP_WAIT: Duration = Duration::from_secs(2);

/// Whether the terminal `fd` is gone. Asking if it is a terminal won't do: on
/// macOS it still is one.
fn hung_up(fd: std::os::fd::RawFd) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd, and a timeout of zero, so it returns at once.
    let ready = unsafe { libc::poll(&mut poll, 1, 0) };
    ready > 0 && poll.revents & libc::POLLHUP != 0
}

/// Read the line with the answer from stdin, which is a terminal if
/// `from_terminal`. `None` if that terminal was closed before the line was
/// complete: what was typed of it is no answer. Ctrl-D also ends the input, but
/// leaves the terminal there.
fn read_answer(
    stdin: impl std::io::Read + AsRawFd,
    from_terminal: bool,
) -> std::io::Result<Option<String>> {
    use std::io::BufRead;

    let mut stdin = std::io::BufReader::new(stdin);
    let mut line = String::new();
    let read = stdin.read_line(&mut line);
    if from_terminal && !line.ends_with('\n') && hung_up(stdin.get_ref().as_raw_fd()) {
        return Ok(None);
    }
    read?;
    Ok(Some(line))
}

/// A terminal echoes Ctrl-C as `^C` with no newline.
fn end_ctrl_c_line(sig: Signal) {
    if sig == Signal::Interrupt && std::io::stderr().is_terminal() {
        warn("");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn os(s: &str) -> Option<&OsStr> {
        Some(OsStr::new(s))
    }

    /// Root modules with these display names.
    fn modules(names: &[&str]) -> Vec<module::Module> {
        let root = std::path::Path::new("/r");
        let kind = module::ModuleKind::Root;
        names
            .iter()
            .map(|n| module::Module::new(root.join(n), root, kind.clone()))
            .collect()
    }

    fn selected(filter: &[&str], exclude: &[&str]) -> Result<Vec<String>> {
        let all = modules(&["app/api", "app/web", "data/prod-db", "net/dns", "net/vpc"]);
        let own = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
        let select = SelectArgs {
            filter: own(filter),
            exclude: own(exclude),
        };
        let picked = select_modules(all.iter().collect(), &select)?;
        Ok(picked.iter().map(|m| m.display_name.clone()).collect())
    }

    /// A module needs to match one filter, not all, is listed once however
    /// many it matches, and keeps its place in the module order.
    #[test]
    fn filters_add_up() {
        assert_eq!(selected(&[], &[]).unwrap().len(), 5);
        assert_eq!(
            selected(&["vpc", "api", "app/"], &[]).unwrap(),
            ["app/api", "app/web", "net/vpc"]
        );
        assert!(selected(&["nope"], &[]).unwrap().is_empty());
    }

    #[test]
    fn exclude_wins_over_filter() {
        assert_eq!(
            selected(&[], &["prod", "app"]).unwrap(),
            ["net/dns", "net/vpc"]
        );
        assert_eq!(selected(&["net"], &["dns"]).unwrap(), ["net/vpc"]);
        assert!(selected(&["dns"], &["net"]).unwrap().is_empty());
    }

    /// An unset variable must not select everything, nor look like it
    /// protects something, even next to a good value.
    #[test]
    fn empty_filter_and_exclude_are_errors() {
        let err = |f: &[&str], e: &[&str]| selected(f, e).unwrap_err().to_string();
        assert!(err(&[""], &[]).contains("--filter is empty"));
        assert!(err(&["vpc", ""], &[]).contains("--filter is empty"));
        assert!(err(&[], &[""]).contains("--exclude is empty"));
        assert!(err(&[], &["prod", ""]).contains("--exclude is empty"));
    }

    /// A typo in `--exclude` stops the run instead of running the module it
    /// was meant to protect. One that names a module the filter already left
    /// out is no typo.
    #[test]
    fn exclude_that_matches_nothing_is_an_error() {
        let err = selected(&[], &["app", "prdo"]).unwrap_err().to_string();
        assert!(err.contains("\"prdo\""), "names the typo: {err}");
        assert_eq!(
            selected(&["net"], &["prod"]).unwrap(),
            ["net/dns", "net/vpc"]
        );
        // No modules at all: not the exclude's fault.
        let select = SelectArgs {
            exclude: vec!["prod".into()],
            ..Default::default()
        };
        assert!(select_modules(Vec::new(), &select).unwrap().is_empty());
    }

    fn run_args(argv: &[&str]) -> Result<RunArgs, clap::Error> {
        match Cli::try_parse_from(argv)?.command {
            Some(Commands::Plan(a) | Commands::Destroy(a)) => Ok(a),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    /// Everything after `--` is terraform's, even what looks like a rug flag;
    /// before it, only rug's own flags are accepted.
    #[test]
    fn extra_arguments_need_the_double_dash() {
        let a = run_args(&[
            "rug",
            "destroy",
            "--filter",
            "a",
            "--filter",
            "b",
            "--",
            "-y",
            "--exclude",
            "x",
        ])
        .unwrap();
        assert_eq!(a.flags.select.filter, ["a", "b"]);
        assert!(a.flags.select.exclude.is_empty());
        assert!(!a.yes);
        assert_eq!(a.extra, ["-y", "--exclude", "x"]);
        assert!(run_args(&["rug", "plan", "-lock=false"]).is_err());
        assert!(run_args(&["rug", "plan", "vpc"]).is_err());
    }

    /// Zero permits would park every task forever.
    #[test]
    fn parallelism_flag_is_at_least_one() {
        let a = run_args(&["rug", "plan", "--parallelism", "3"]).unwrap();
        assert_eq!(a.flags.parallelism.map(NonZeroUsize::get), Some(3));
        assert!(run_args(&["rug", "plan", "--parallelism", "0"]).is_err());
        assert!(run_args(&["rug", "plan", "--parallelism", "-1"]).is_err());
    }

    #[test]
    fn detailed_exitcode_is_refused() {
        let check = |a: &str| check_plan_args(&["-lock=false".to_string(), a.to_string()]);
        for a in [
            "-detailed-exitcode",
            "--detailed-exitcode",
            "-detailed-exitcode=true",
        ] {
            assert!(check(a).is_err(), "{a}");
        }
        for a in [
            "-json",
            "-out=tfplan",
            "-destroy",
            "-var=x=-detailed-exitcode",
        ] {
            assert!(check(a).is_ok(), "{a}");
        }
    }

    /// The prompt shows argument boundaries and never a raw control character.
    #[test]
    fn args_line_quotes_what_could_mislead() {
        let line = |a: &[&str]| {
            let args: Vec<String> = a.iter().map(|s| s.to_string()).collect();
            format_args_line(&args)
        };
        assert_eq!(
            line(&["-lock=false", "-target=module.a[0]", "prod.tfplan"]),
            "-lock=false -target=module.a[0] prod.tfplan"
        );
        assert_eq!(line(&["-var=a=b c", ""]), r#""-var=a=b c" """#);
        assert_eq!(line(&["-x\x1b[2K\n"]), r#""-x\u{1b}[2K\n""#);
    }

    /// Only a yes goes on: not an empty line, nor the end of a closed stdin.
    #[tokio::test]
    async fn only_a_yes_confirms() {
        let (mut run, _signals) = HeadlessRun::for_test("true");
        for yes in ["y\n", "Y", " yes \n"] {
            assert_eq!(
                run.answer(|| Ok(Some(yes.to_string()))).await.unwrap(),
                None
            );
        }
        for no in ["", "\n", "n\n", "yy\n"] {
            let error = run.answer(|| Ok(Some(no.to_string()))).await.unwrap_err();
            assert_eq!(error.to_string(), "aborted by user");
        }
    }

    /// Ctrl-C at the prompt ends the run although the read never returns.
    #[tokio::test]
    async fn a_signal_does_not_wait_for_an_answer() {
        let (mut run, signals) = HeadlessRun::for_test("true");
        signals.send(Signal::Interrupt).unwrap();
        let answer = run.answer(|| loop {
            std::thread::park();
        });
        let code = tokio::time::timeout(Duration::from_secs(10), answer)
            .await
            .expect("still waiting after 10s");
        assert_eq!(code.unwrap(), Some(ExitCode::from(130)));
    }

    /// `exec` hands over its arguments as they are. Only a flag that rug would
    /// have read further left is refused, unless a `--` says whose it is.
    #[test]
    fn exec_refuses_rugs_own_flags_among_the_arguments() {
        let check = |line: &str| {
            let argv: Vec<OsString> = line.split(' ').map(OsString::from).collect();
            match Cli::try_parse_from(&argv).unwrap().command {
                Some(Commands::Exec(e)) => check_exec_args(&argv, &e),
                other => panic!("unexpected command: {other:?}"),
            }
        };
        for (line, flag) in [
            ("rug exec state list --filter a", "--filter"),
            ("rug exec state rm x --exclude=prod", "--exclude"),
            ("rug exec --filter a state list --all", "--all"),
            ("rug exec output name --parallelism 2", "--parallelism"),
        ] {
            let error = check(line).unwrap_err().to_string();
            assert!(error.starts_with(&format!("{flag} is after")), "{error}");
        }
        for line in [
            "rug exec --filter a state list",
            "rug exec state --filter a list",
            "rug exec validate --all",
            "rug exec state list -id=x --state=y",
            "rug exec test -- -filter=a.tftest.hcl --filter=b",
            "rug exec -- state list --filter a",
            "rug exec state list -- --filter a",
        ] {
            assert!(check(line).is_ok(), "{line}");
        }
    }

    /// Closing the terminal ends the read, and the SIGHUP follows. It decides the
    /// exit status.
    #[tokio::test]
    async fn a_closed_terminal_waits_for_its_signal() {
        let (mut run, signals) = HeadlessRun::for_test("true");
        let (answer, ()) = tokio::join!(run.answer(|| Ok(None)), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            signals.send(Signal::Hangup).unwrap();
        });
        assert_eq!(answer.unwrap(), Some(ExitCode::from(129)));
    }

    /// Under `nohup` no signal follows. That is no yes either.
    #[tokio::test]
    async fn a_closed_terminal_without_a_signal_applies_nothing() {
        let (mut run, _signals) = HeadlessRun::for_test("true");
        let error = run.answer(|| Ok(None)).await.unwrap_err();
        assert!(error.to_string().contains("nothing was applied"));
    }

    /// A pseudo-terminal: the side a terminal window holds, and the one that is
    /// rug's stdin.
    #[cfg(unix)]
    fn pty() -> (std::fs::File, std::fs::File) {
        use std::os::fd::FromRawFd;
        let (mut window, mut stdin) = (-1, -1);
        // SAFETY: openpty only writes the two descriptors, which are then owned
        // by nothing but the files made here.
        unsafe {
            let made = libc::openpty(
                &mut window,
                &mut stdin,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            assert_eq!(made, 0, "{}", std::io::Error::last_os_error());
            (
                std::fs::File::from_raw_fd(window),
                std::fs::File::from_raw_fd(stdin),
            )
        }
    }

    /// A `y` without Enter is no yes when the window is closed.
    #[cfg(unix)]
    #[test]
    fn a_closed_terminal_is_no_answer() {
        use std::io::Write;
        for typed in ["", "y"] {
            let (mut window, stdin) = pty();
            window.write_all(typed.as_bytes()).unwrap();
            drop(window);
            assert_eq!(read_answer(stdin, true).unwrap(), None, "{typed:?}");
        }
        // Ctrl-D, and an answer. The window is still there.
        for (typed, line) in [("\x04", ""), ("y\n", "y\n")] {
            let (mut window, stdin) = pty();
            window.write_all(typed.as_bytes()).unwrap();
            assert_eq!(read_answer(stdin, true).unwrap().as_deref(), Some(line));
        }
        // Never one: `</dev/null`, a pipe.
        let null = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(read_answer(null, false).unwrap().as_deref(), Some(""));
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
        let outputs = ResourceCounts {
            outputs_only: true,
            has_summary: true,
            ..Default::default()
        };
        assert_eq!(format_counts(Some(&outputs)), "outputs only");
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

    /// Modules that match but don't run are the likeliest reason for "no
    /// matching", so they are named. A root module elsewhere is none of it.
    #[tokio::test]
    async fn a_filter_that_matches_only_library_modules_says_so() {
        let root = std::path::Path::new("/r");
        let module = |name: &str, kind| module::Module::new(root.join(name), root, kind);
        let modules = [
            module("app", module::ModuleKind::Root),
            module("lib/net", module::ModuleKind::Library),
            module("lib/db", module::ModuleKind::Library),
        ];
        let config = Config {
            binary: "tofu".to_string(),
            ..Default::default()
        };
        for (filter, exclude, hint) in [
            ("lib", "app", Some("Found 2 library modules,")),
            ("nope", "app", None),
        ] {
            let args = RunArgs {
                flags: RunFlags {
                    all: false,
                    select: SelectArgs {
                        filter: vec![filter.to_string()],
                        exclude: vec![exclude.to_string()],
                    },
                    parallelism: None,
                },
                yes: false,
                extra: Vec::new(),
            };
            let run = run_headless_cmd(&config, &modules, "plan", &[], &args, false);
            let error = run.await.unwrap_err().to_string();
            let mut lines = error.lines();
            assert_eq!(lines.next(), Some("no matching root modules found"));
            match hint {
                Some(hint) => assert!(lines.next().unwrap().starts_with(hint), "{error}"),
                None => assert_eq!(lines.next(), None),
            }
        }
    }
}
