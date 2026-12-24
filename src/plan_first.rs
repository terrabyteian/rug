//! Headless `apply` and `destroy` without `-y`: plan every module, show what
//! the plans change, ask once, then apply exactly those plans.
//!
//! Terraform reads arguments that shape a plan only while planning. With a
//! saved plan, `apply` ignores some of them without a word (`-target`,
//! `-destroy`) and refuses others (`-var`), so each of the user's arguments has
//! to go to the right step. `Steps::split` knows the common ones. For any
//! other, or a backend that refuses to save a plan (`check_backends`), there is no
//! plan to show, and the caller asks about a direct apply.

use anyhow::{Context, Result};
use std::process::ExitCode;

use crate::module::Module;
use crate::plan_cache::PlanHandle;
use crate::state::refuses_saved_plans;
use crate::task::{ResourceCounts, TaskStatus};
use crate::{format_args_line, format_counts, task_spec, warn, HeadlessRun};

/// Which step an argument is for.
#[derive(Clone, Copy, PartialEq)]
enum Step {
    /// It decides what is in the plan, which then has it.
    Plan,
    /// It is about how terraform runs, whatever it runs.
    Both,
    /// `plan` does not know it.
    Apply,
}

/// The step for the flag `name`, and whether it takes a value, which may be
/// the next argument. `None` for a flag that is not known to be right for a
/// saved plan: guessing could change what is applied.
fn step_of(name: &str) -> Option<(Step, bool)> {
    Some(match name {
        "var" | "var-file" | "target" | "target-file" | "exclude" | "exclude-file" | "replace" => {
            (Step::Plan, true)
        }
        "destroy" | "refresh" | "refresh-only" => (Step::Plan, false),
        "lock-timeout" | "parallelism" | "deprecation" => (Step::Both, true),
        "lock"
        | "input"
        | "no-color"
        | "json"
        | "compact-warnings"
        | "concise"
        | "show-sensitive"
        | "consolidate-warnings"
        | "consolidate-errors" => (Step::Both, false),
        "auto-approve" | "suppress-forget-errors" => (Step::Apply, false),
        _ => return None,
    })
}

/// Every argument with its step, or the first one that has none: an unknown
/// flag, or a positional argument such as a plan file.
fn assign<'a>(args: impl Iterator<Item = &'a str>) -> Result<Vec<(Step, &'a str)>, &'a str> {
    let mut assigned = Vec::new();
    let mut args = args;
    while let Some(arg) = args.next() {
        let flag = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'));
        let (name, has_value) = match flag.map(|f| f.split_once('=')) {
            Some(Some((name, _))) => (name, true),
            _ => (flag.unwrap_or_default(), false),
        };
        let (step, takes_value) = step_of(name).ok_or(arg)?;
        assigned.push((step, arg));
        if takes_value && !has_value {
            assigned.extend(args.next().map(|value| (step, value)));
        }
    }
    Ok(assigned)
}

/// The user's extra arguments, by the step they are for. One that is for both
/// is in both.
#[derive(Debug, PartialEq)]
pub struct Steps {
    plan: Vec<String>,
    apply: Vec<String>,
}

impl Steps {
    /// `Err` says why there can be no plan to show first. `env` looks up an
    /// environment variable, so that tests need not set any.
    pub fn split(
        command: &str,
        extra: &[String],
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let assigned = assign(extra.iter().map(String::as_str)).map_err(|arg| {
            let arg = format_args_line(&[arg.to_string()]);
            format!("{arg} is not an argument rug knows how to plan with")
        })?;

        // Terraform adds these by the name of the command. rug runs `plan` and
        // then `apply`, also for a destroy, so an argument in one of them can
        // reach a step it is not for, or none. The values are not repeated in
        // the message: they can be secrets.
        for (name, right_steps) in [
            ("TF_CLI_ARGS", &[Step::Both][..]),
            ("TF_CLI_ARGS_apply", &[Step::Both, Step::Apply]),
            ("TF_CLI_ARGS_destroy", &[]),
        ] {
            // Only a direct destroy reads this one.
            if name == "TF_CLI_ARGS_destroy" && command != "destroy" {
                continue;
            }
            let value = env(name).unwrap_or_default();
            let assigned = assign(value.split_whitespace());
            if !assigned.is_ok_and(|a| a.iter().all(|(step, _)| right_steps.contains(step))) {
                return Err(format!(
                    "{name} has arguments that don't work with a plan that is made first; \
                     to see one, move them to TF_CLI_ARGS_plan or after `--`"
                ));
            }
        }

        let without = |other: Step| {
            let mine = assigned.iter().filter(|(step, _)| *step != other);
            mine.map(|(_, arg)| arg.to_string()).collect()
        };
        Ok(Self {
            plan: without(Step::Apply),
            apply: without(Step::Plan),
        })
    }
}

/// `Err` says why there can be no plan to show first if a module's backend can't
/// save one. That is for the whole run: one question can't be about reviewed
/// plans for some modules and about anything at all for the others.
pub fn check_backends(modules: &[&Module]) -> Result<(), String> {
    let refusing: Vec<&str> = modules
        .iter()
        .filter(|m| refuses_saved_plans(&m.path))
        .map(|m| m.display_name.as_str())
        .collect();
    if refusing.is_empty() {
        return Ok(());
    }
    let mut why = "the `remote` backend can't save a plan that runs remotely".to_string();
    if refusing.len() < modules.len() {
        why.push_str(&format!("; it is used by {}", refusing.join(", ")));
    }
    Err(why)
}

/// What the plans change, for the user to approve: a row per module and, for
/// more than one, the total. `None` for a plan whose output did not say, which
/// is no reason to think that it changes nothing.
fn review_lines(command: &str, plans: &[Planned], color: bool) -> Vec<String> {
    let describe = |counts: Option<&ResourceCounts>| {
        let text = format_counts(counts);
        match counts {
            _ if text.is_empty() => "changes unknown".to_string(),
            Some(c) if color && c.destroy > 0 => {
                let destroys = format!("-{}", c.destroy);
                text.replacen(&destroys, &format!("\x1b[1;31m{destroys}\x1b[0m"), 1)
            }
            _ => text,
        }
    };

    let n = plans.len();
    let changing = plans.iter().filter(|(_, c)| has_changes(c.as_ref()));
    let noun = if n == 1 { "module" } else { "modules" };
    let of = match changing.count() {
        c if c == n => String::new(),
        c => format!("{c} of "),
    };
    let mut lines = vec![format!(
        "\nAbout to run {} on {of}{n} {noun}:",
        command.to_uppercase()
    )];
    let width = plans
        .iter()
        .map(|(m, _)| m.display_name.chars().count())
        .max();
    let width = width.unwrap_or(0);
    for (module, counts) in plans {
        let (name, what) = (&module.display_name, describe(counts.as_ref()));
        let mut row = format!("  • {name:<width$}  {what}");
        if !has_changes(counts.as_ref()) {
            row.push_str(", skipped");
        }
        lines.push(row);
    }
    if n > 1 {
        let known = || plans.iter().filter_map(|(_, counts)| counts.as_ref());
        let mut total = describe(ResourceCounts::total(known()).as_ref());
        let unknown = n - known().count();
        if unknown > 0 && unknown < n {
            total.push_str(&format!(", {unknown} unknown"));
        }
        lines.push(format!("\nTotal: {total}"));
    }
    lines
}

/// False only if terraform said that there are none.
fn has_changes(counts: Option<&ResourceCounts>) -> bool {
    !counts.is_some_and(|c| c.no_changes)
}

/// Run `command`, an `apply` or a `destroy`, on `modules` in two steps, with
/// the user's answer between them. The summary and the exit status are those of
/// the last step that ran.
pub async fn run(
    run: &mut HeadlessRun,
    command: &str,
    modules: &[&Module],
    steps: &Steps,
    extra: &[String],
) -> Result<ExitCode> {
    let plans = match plan(run, command, modules, steps).await? {
        Ok(plans) => plans,
        Err(stopped) => return Ok(stopped),
    };
    if !plans.iter().any(|(_, counts)| has_changes(counts.as_ref())) {
        let n = plans.len();
        let noun = if n == 1 { "module" } else { "modules" };
        warn(&format!(
            "rug: no changes in {n} {noun}, nothing to {command}"
        ));
        return Ok(ExitCode::SUCCESS);
    }
    for line in review_lines(command, &plans, run.summary_color) {
        warn(&line);
    }
    if let Some(stopped) = run.confirm(extra).await? {
        return Ok(stopped);
    }
    apply(run, &plans, steps).await
}

/// A module and what its cached plan changes, `None` if the output did not say.
type Planned<'a> = (&'a Module, Option<ResourceCounts>);

/// The first step. `Err` if one of the plans failed, and the inner one with the
/// exit status if a signal came: nothing is applied then, because the rest of
/// the modules would be a choice the user did not make.
async fn plan<'a>(
    run: &mut HeadlessRun,
    command: &str,
    modules: &[&'a Module],
    steps: &Steps,
) -> Result<Result<Vec<Planned<'a>>, ExitCode>> {
    let mut specs = Vec::new();
    for module in modules {
        let handle = PlanHandle::anonymous().context("creating a file to hold a plan")?;
        // After the user's, so that they can't change either.
        let mut args = steps.plan.clone();
        if command == "destroy" {
            args.push("-destroy".to_string());
        }
        args.extend(["-out".to_string(), handle.dev_fd_path()]);
        let mut spec = task_spec(module, "plan", args);
        spec.plan_output = Some(handle);
        specs.push(spec);
    }
    let ids = run.run(specs).await;

    let succeeded = |id: &usize| {
        let task = run.engine.task(*id);
        task.is_some_and(|t| t.status == TaskStatus::Success)
    };
    if run.stopped_by.is_some() || !ids.iter().all(succeeded) {
        let result = run.finish(&ids);
        warn("rug: nothing was applied");
        return result.map(Err);
    }

    let changes = |m: &Module| run.engine.plan_cache.get(&m.path)?.changes.clone();
    Ok(Ok(modules.iter().map(|m| (*m, changes(m))).collect()))
}

/// The second step: apply the cached plans of the modules that have changes.
async fn apply(run: &mut HeadlessRun, plans: &[Planned<'_>], steps: &Steps) -> Result<ExitCode> {
    let mut specs = Vec::new();
    for (module, counts) in plans {
        let handle = run.engine.plan_cache.take(&module.path);
        if !has_changes(counts.as_ref()) {
            continue;
        }
        let handle =
            handle.with_context(|| format!("{}: its plan is gone", module.display_name))?;
        let mut args = steps.apply.clone();
        args.push(handle.dev_fd_path());
        let mut spec = task_spec(module, "apply", args);
        spec.apply_plan = Some(handle);
        specs.push(spec);
    }
    let ids = run.run(specs).await;
    run.finish(&ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::ModuleKind;
    use crate::task::parse_counts_from_line;
    use std::path::Path;
    use std::time::Duration;

    fn split(extra: &[&str], env: &[(&str, &str)]) -> Result<Steps, String> {
        let extra: Vec<String> = extra.iter().map(|s| s.to_string()).collect();
        Steps::split("destroy", &extra, |name| {
            let found = env.iter().find(|(n, _)| *n == name);
            found.map(|(_, value)| value.to_string())
        })
    }

    /// Every argument ends up in at least one step, with its value, in order.
    #[test]
    fn arguments_go_to_the_steps_they_are_for() {
        let steps = split(
            &[
                "-var",
                "a=b c",
                "--target=x",
                "-lock=false",
                "-parallelism",
                "3",
                "-auto-approve",
                "-destroy",
            ],
            &[],
        )
        .unwrap();
        let both = ["-lock=false", "-parallelism", "3"];
        let mut plan = vec!["-var", "a=b c", "--target=x"];
        plan.extend(both);
        plan.push("-destroy");
        assert_eq!(steps.plan, plan);
        assert_eq!(steps.apply, [&both[..], &["-auto-approve"]].concat());
    }

    /// A plan file, a flag rug does not know, and one that would replace its
    /// own `-out`: no plan first, rather than one that means something else.
    #[test]
    fn an_argument_without_a_step_means_no_plan_first() {
        for (extra, culprit) in [
            (vec!["-lock=false", "tfplan"], "tfplan"),
            (vec!["-lock", "false"], "false"),
            (vec!["-out=x"], "-out=x"),
            (vec!["-brand-new"], "-brand-new"),
            (vec!["-"], "-"),
            (vec!["--", "-var=a=b"], "--"),
        ] {
            let why = split(&extra, &[]).unwrap_err();
            assert!(why.starts_with(&format!("{culprit} is not")), "{why}");
        }
    }

    /// `apply` ignores `-target` next to a saved plan, so one that only the
    /// apply would get must not silently widen the run.
    #[test]
    fn terraforms_own_variables_must_fit_the_steps() {
        for (name, value) in [
            ("TF_CLI_ARGS", "-lock=false -var-file=x"),
            ("TF_CLI_ARGS", "-auto-approve"),
            ("TF_CLI_ARGS_apply", "-target=a"),
            ("TF_CLI_ARGS_apply", "'-var=pw=hunter2'"),
            ("TF_CLI_ARGS_destroy", "-lock=false"),
        ] {
            let why = split(&[], &[(name, value)]).unwrap_err();
            assert!(why.starts_with(&format!("{name} has")), "{why}");
            assert!(!why.contains("hunter2"), "may be a secret: {why}");
        }
        for (name, value) in [
            ("TF_CLI_ARGS", "-lock=false -no-color"),
            ("TF_CLI_ARGS_plan", "-var-file=x"),
            ("TF_CLI_ARGS_apply", " -parallelism 3  -auto-approve"),
            ("TF_CLI_ARGS_destroy", " "),
        ] {
            assert!(split(&[], &[(name, value)]).is_ok(), "{name}={value}");
        }
        let env = |name: &str| (name == "TF_CLI_ARGS_destroy").then(|| "-target=a".to_string());
        assert!(Steps::split("apply", &[], env).is_ok());
    }

    /// One module that can't be planned first is enough, and is named. Only
    /// evidence counts: other backends, and none at all, are planned.
    #[test]
    fn a_remote_backend_means_no_plan_first() {
        let tmp = tempfile::tempdir().unwrap();
        let modules = ["remote", "cloud", "s3", "local", "none"].map(|kind| {
            let data = tmp.path().join(kind).join(".terraform");
            std::fs::create_dir_all(&data).unwrap();
            if kind != "none" {
                let recorded = format!(r#"{{"backend": {{"type": "{kind}", "config": {{}}}}}}"#);
                std::fs::write(data.join("terraform.tfstate"), recorded).unwrap();
            }
            module(tmp.path(), kind)
        });
        let all: Vec<&Module> = modules.iter().collect();
        let why = check_backends(&all).unwrap_err();
        assert!(why.ends_with("; it is used by remote"), "{why}");
        let why = check_backends(&all[..1]).unwrap_err();
        assert!(!why.contains("used by"), "nothing to tell apart: {why}");
        assert_eq!(check_backends(&all[1..]), Ok(()));
    }

    fn module(root: &Path, name: &str) -> Module {
        Module::new(root.join(name), root, ModuleKind::Root)
    }

    #[test]
    fn review_shows_every_plan_and_the_total() {
        let root = Path::new("/r");
        let names = ["api", "data/db", "dns", "web"];
        let modules = names.map(|name| module(root, name));
        let counts = [
            Some("Plan: 1 to add, 0 to change, 2 to destroy."),
            Some("No changes."),
            Some("You can apply this plan to save these new output values"),
            None,
        ]
        .map(|line| line.and_then(parse_counts_from_line));
        let plans: Vec<Planned> = modules.iter().zip(counts).collect();
        assert_eq!(
            review_lines("destroy", &plans, false),
            [
                "\nAbout to run DESTROY on 3 of 4 modules:",
                "  • api      +1 ~0 -2",
                "  • data/db  no changes, skipped",
                "  • dns      outputs only",
                "  • web      changes unknown",
                "\nTotal: +1 ~0 -2, 1 unknown",
            ]
        );
        let colored = review_lines("apply", &plans, true).join("\n");
        assert_eq!(colored.matches("\x1b[1;31m-2\x1b[0m").count(), 2);
        assert_eq!(colored.matches('\x1b').count(), 4, "only the destroys");

        assert_eq!(
            review_lines("apply", &plans[3..], false),
            [
                "\nAbout to run APPLY on 1 module:",
                "  • web  changes unknown"
            ]
        );
    }

    /// Modules whose `plan` prints `line` and exits with `code`. The binary is
    /// `sh`, which runs the file named by the command in the module's
    /// directory. Both files log their arguments; `plan` writes the module's
    /// name to the plan and `apply` copies it to `applied`.
    fn stub_modules(root: &Path, plans: &[(&str, &str, u8)]) -> Vec<Module> {
        let last = "for plan; do :; done";
        for (name, line, code) in plans {
            let dir = root.join(name);
            std::fs::create_dir(&dir).unwrap();
            let log = r#"echo "$0 $*" | sed 's|/dev/fd/.*|FD|' >> log"#;
            let plan =
                format!("{log}; {last}; echo '{name}' > \"$plan\"; echo '{line}'; exit {code}");
            std::fs::write(dir.join("plan"), plan).unwrap();
            let apply = format!("{log}; {last}; cat \"$plan\" > applied");
            std::fs::write(dir.join("apply"), apply).unwrap();
        }
        plans.iter().map(|(n, _, _)| module(root, n)).collect()
    }

    fn applied(module: &Module) -> Option<String> {
        std::fs::read_to_string(module.path.join("applied")).ok()
    }

    /// Each module gets its own plan back, with the arguments for each step.
    /// A plan without counts is applied; only "No changes." is skipped.
    #[tokio::test]
    async fn applies_exactly_the_plans_that_change_something() {
        let tmp = tempfile::tempdir().unwrap();
        let modules = stub_modules(
            tmp.path(),
            &[
                ("a", "Plan: 0 to add, 0 to change, 1 to destroy.", 0),
                ("b", "No changes. No objects need to be destroyed.", 0),
                ("c", "nothing rug knows", 0),
            ],
        );
        let (mut run, _signals) = HeadlessRun::for_test("sh");
        let steps = split(&["-var=x=1", "-lock=false"], &[]).unwrap();
        let both = async {
            let selected: Vec<&Module> = modules.iter().collect();
            let plans = plan(&mut run, "destroy", &selected, &steps).await;
            let plans = plans.unwrap().unwrap();
            assert!(modules.iter().all(|m| applied(m).is_none()));
            apply(&mut run, &plans, &steps).await.unwrap()
        };
        let code = tokio::time::timeout(Duration::from_secs(10), both)
            .await
            .expect("did not finish within 10s");

        assert_eq!(code, ExitCode::SUCCESS);
        let got: Vec<_> = modules.iter().map(applied).collect();
        assert_eq!(got, [Some("a\n".into()), None, Some("c\n".into())]);
        assert_eq!(
            std::fs::read_to_string(modules[0].path.join("log")).unwrap(),
            "plan -var=x=1 -lock=false -destroy -out FD\napply -lock=false FD\n"
        );
        assert_eq!(run.engine.plan_cache.entry_count(), 0);
    }

    /// One failed plan stops all of them, before any question.
    #[tokio::test]
    async fn a_failed_plan_means_no_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let changes = "Plan: 1 to add, 0 to change, 0 to destroy.";
        let modules = stub_modules(tmp.path(), &[("a", changes, 0), ("b", "Error: no", 1)]);
        let selected: Vec<&Module> = modules.iter().collect();
        let (mut test_run, _signals) = HeadlessRun::for_test("sh");
        let steps = split(&[], &[]).unwrap();
        let result = run(&mut test_run, "apply", &selected, &steps, &[]);
        let error = tokio::time::timeout(Duration::from_secs(10), result)
            .await
            .expect("did not finish within 10s")
            .unwrap_err();
        assert_eq!(error.to_string(), "1 task(s) failed");
        assert!(modules.iter().all(|m| applied(m).is_none()));
    }

    /// The same for a signal, whose exit status wins.
    #[tokio::test]
    async fn a_signal_while_planning_means_no_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let modules = stub_modules(tmp.path(), &[("a", "", 0)]);
        std::fs::write(modules[0].path.join("plan"), "exec sleep 30").unwrap();
        let (mut test_run, signals) = HeadlessRun::for_test("sh");
        signals.send(crate::signals::Signal::Terminate).unwrap();
        let steps = split(&[], &[]).unwrap();
        let selected = [&modules[0]];
        let result = run(&mut test_run, "apply", &selected, &steps, &[]);
        let code = tokio::time::timeout(Duration::from_secs(10), result)
            .await
            .expect("did not finish within 10s")
            .unwrap();
        assert_eq!(code, ExitCode::from(143));
        assert!(applied(&modules[0]).is_none());
    }
}
