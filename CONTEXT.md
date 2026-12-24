# rug — context

A terraform/tofu multiplexer: discovers the root modules under a directory
tree and runs one command across many of them in parallel, as a ratatui TUI or
a headless CLI. Single crate, single binary, macOS/Linux only. `src/main.rs`
(clap + headless driver), `src/plan_first.rs` (headless apply and destroy
without `-y`), `src/app.rs` (UI-agnostic state), `src/engine.rs` /
`runner.rs` / `task.rs` / `plan_cache.rs` (execution), `src/output_search.rs`
(search in the output pane), `src/signals.rs`
(termination signals), `src/control.rs` / `control_socket.rs` / `ctl.rs`
(agent control), `src/skill.rs` (what agents are told about it), `src/ui/`
(screens and overlays).

This file holds the project's vocabulary and its hard constraints. Decisions
with a rationale worth preserving live in `docs/adr/`. What shipped when lives
in git history.

## Glossary

Use these terms as defined here — in issue titles, test names, commit
messages, and code. Where two words could mean the same thing, only the one
listed is current.

### Modules and discovery

**Module** — a directory directly containing configuration files: `*.tf`,
`*.tf.json`, `*.tofu` or `*.tofu.json`, whichever binary is configured
(`module::Module`). Identified by its absolute `path`; shown by its
`display_name`, the path relative to the root (`.` for the root itself), with
control characters escaped. Every task, session entry,
plan-cache entry, and lock lookup keys on the path, never on a list index.
_Avoid_: stack, project, workspace (terraform's own, unrelated term).

**Root module / library module** — the two `ModuleKind`s. A directory is
*root* when it has `.terraform.lock.hcl`, `terraform.tfstate`,
`terraform.tfstate.d`, or a `backend` or `cloud` block (HCL or JSON syntax);
otherwise *library* (`discovery::classify_dir`). Only root modules run;
library modules are listed only under `--show-library` /
`show_library_modules`, and counted when there is no root module, to say why
(`discovery::library_hint`).

**Data directory** — where terraform keeps what `init` sets up for a module: the
backend, the selected workspace, downloaded modules. `TF_DATA_DIR`, relative to
the module, or `.terraform`. Always found through `module::data_dir`.

**Discovery** — the `WalkDir` pass from the root that classifies every
directory, skipping `ignore_dirs` and every *linked worktree* below the root
(`discovery::discover`). A linked worktree is another branch's copy of the same
modules, recognised by the `commondir` file in its git directory
(`discovery::is_linked_worktree`); a submodule has none and is searched.
`.gitignore` is not read, because it could hide a real module. Re-run by `r` and
`rug ctl refresh` (`App::refresh_modules`), after which the session, the marks,
the cursor and an open dialog or state explorer are remapped by path. Refused if
the module of that dialog or explorer is gone.

**Root** — the directory discovery starts from: `--dir`, canonicalized once in
`main` and stored as `App::root`. Config discovery walks *up* from it to the
nearest `rug.toml`, stopping after the directory holding `.git` or `$HOME`
(`config::find_config_file_in`). A `rug.toml` owned by a stranger is an error
(`config::check_owner`).
_Avoid_: cwd (the process cwd is only a fallback for config lookup).

**Binary** — the terraform or tofu executable rug spawns (`Config::binary`).
Resolved once: `TF_BINARY`, then `rug.toml`, then `tofu`, then `terraform` on
PATH (`config::resolve_binary`).

### Execution

**Task** — one command run in one module directory (`task::Task`). Has a
globally unique, monotonic `id`, a `TaskStatus` (`Pending`, `Running`,
`Cancelling`, `Success`, `Failed`, `Cancelled` — the last three are
*terminal*), its captured `output_lines`, and any `-target=` addresses it was
scoped to. Task rows are session history: they are never removed except by
`x` (clear completed) or `R` (reset).
_Avoid_: job, run, process (the OS process is the task's child).

**Engine** — `engine::TaskEngine`: owns the task list, the plan cache, and the
per-module run/queue bookkeeping. At most one task runs per module and at
most one more is queued behind it; a new enqueue displaces and cancels the
queued one. `parallelism` is a semaphore across all modules. Shared by the
TUI (`drain_events`, non-blocking) and headless mode (`next_update`,
blocking).

**Runner** — `runner::spawn_task`: forks the binary in the module directory
and streams stdout/stderr lines back as `TaskEvent`s. The only place a task's
child process is created. The child leads a session of its own, with
`/dev/null` for stdin and `TF_INPUT=0`: it never shares rug's terminal. Every
child rug starts, `state pull` included, goes through `runner::spawn_alone`, so
that none inherits the pipes of another.

**Cancel** — two escalation levels on a `CancelHandle`: the first request
sends one SIGINT to the child's process group (what a terminal Ctrl-C does)
and moves the task to `Cancelling`, so terraform can release its state lock;
a second request sends SIGKILL to the group. The engine never sends SIGKILL
first, and the TUI asks separately before the second (`Modal::KillTasks`).
_Avoid_: kill (for the first level).

**Shutdown** — cancel applied to the whole engine, and the only way rug
leaves while tasks are active: `TaskEngine::shutdown` gives every active task
the first cancel level and refuses new tasks from then on;
`force_shutdown` gives the second level to whatever is still `Cancelling`.
The front ends only choose the trigger — a confirmed quit or a signal — and
keep draining until nothing is active. The TUI puts a deadline on a
shutdown that began with a signal (`App::shutdown_tick`); headless leaves
escalation to whoever sent the signal.
_Avoid_: force quit (rug no longer exits past its children).

**Signal** — SIGINT, SIGTERM or SIGHUP as `signals::Signal`. Each starts a
shutdown; a second one escalates it. A run a signal stopped exits
`128 + number`. A SIGHUP that was ignored when rug started (`nohup`) stays
ignored.

**Resource counts** — the add/change/destroy/import/forget numbers parsed from
a task's `Plan:` / `Apply complete!` / `Destroy complete!` / `No changes.`
summary line (`task::ResourceCounts`). The first summary line counts, and for an
apply or destroy the first one that says what it did (`Task::read_counts`); later
ones are quoted from output values or warnings. An
apply or destroy that ends without its own summary line loses the counts of its
`Plan:` line: they are not what it did. A plan
that only changes outputs has no such line and reads *outputs only*.

**Plan cache** — the per-module-path, in-session store of successful plans
(`plan_cache::PlanCache`). A plan is registered when its task succeeds and
`take`n by the next apply, which then runs `apply /dev/fd/N` instead of
`-auto-approve`. Badged `P:{age}` in the UI. `R` clears it, and a task that
changed the module's state drops the entry (`Task::changed_state`).

**Plan handle** — `plan_cache::PlanHandle`: the nameless fd holding one plan's
bytes (a Linux `memfd`, elsewhere an unlinked temp file). Clones share one
descriptor; it closes when the last clone drops. Terminal task rows must not
hold one.
_Avoid_: plan file, plan path.

**Plan inputs** — `plan_inputs::PlanInputs`: a hash of the files terraform reads
by itself for a module (its configuration and that of the local modules it
calls, automatic tfvars, the lock file), taken by the runner just before the
plan's child starts and kept with the plan handle. Compared when an apply's
`Confirm` opens and when it is confirmed, never while drawing. A difference only
warns: the plan stays cached and still applies.

**Lock** — a terraform state lock as `lock::LockInfo` (`id`, `who`, `operation`,
`created`), parsed from the `Lock Info:` block in task output. `U` force-unlocks
after confirmation. rug never asks a backend, so knowing of no lock is not the
same as not locked (`Modal::NoLock`).

**Local lock** — the lock on a local-backend state file, which is the operating
system's and ends with the process that holds it (`lock::read_local_lock`).
`force-unlock` can't remove one, so rug says who holds it (`Modal::HeldLock`)
and never offers to.

**Postgres lock** — the lock of the `pg` backend, an advisory lock of the holder's
database session. `force-unlock` reports success and removes nothing, so rug never
offers to, as for a local lock (`lock::HeldLock`). The `Lock Info:` printed for one
is about the command that was refused; nothing says who holds it.

**Headless** — running with a subcommand (`init`, `plan`, `apply`, `destroy`,
`exec`, `list`) and no TUI (`main::HeadlessRun`). Same engine, output
prefixed `[module]` on stdout with ANSI stripped unless stdout is a terminal
and `NO_COLOR` is unset, a per-module summary on stderr once every task has
finished (`main::summary_lines`), exit `1` if any task fails or nothing
matches, and `128 + signal` if a signal stopped the run.

**Review** — what headless `apply` and `destroy` do without `-y`
(`plan_first::run`): plan every module into the plan cache, print what each plan
changes, ask once, and apply those plans. Nothing is applied if a plan failed or
a signal came. A module is skipped only if its plan printed "No changes.". The
user's arguments are divided between the two steps (`plan_first::Steps`); one
that rug does not know, an unsuitable `TF_CLI_ARGS*`, or a module on the `remote`
backend means no plan first for the whole run, and a prompt that says so.

**Module selection** — which modules a headless command acts on
(`main::select_modules`): those whose `display_name` contains any `--filter`
and no `--exclude`. A value that is empty, or an `--exclude` that matches no
module, is an error and nothing runs. `rug list` applies the same rule to
everything it lists; the other commands apply it to root modules.
_Avoid_: selection on its own (that is a drag over the output pane).

### Agent control

**Control** — the TUI answering `rug ctl` while it runs (`control::Control`).
Commands are handled on the event loop's thread, once per pass, so `App` keeps
one owner. On unless `control = false`; if the socket can't be opened rug runs
without it and the help overlay says why (`ControlStatus`).

**Control socket** — `/tmp/rug-<uid>/<pid>.sock`, one per running TUI
(`control_socket::Server`). One JSON line each way per connection. Both sides
check that the directory belongs to the user and nobody else can enter it.

**Instance** — one running TUI as `rug ctl` sees it: pid, root, version
(`control_socket::Instance`). `ctl::pick` matches one to a directory and never
guesses between several.
_Avoid_: session (that is the Run screen's set of modules).

**Request** — a destructive command (`ConfirmKind`) an agent asked for with
`rug ctl` (`app::Request`), shown as `r3`. Nothing runs and nothing pops up: the
header counts the open ones, `o` puts the oldest in the normal `Confirm` modal,
`y` approves it, `n` declines it, and any other key leaves it open. It names the
exact plan or lock it is for, checked when it is made, opened and approved; if
that is no longer the current one the request *ends* (`RequestEnd`), as it does
on `rug ctl cancel`, `R` and quitting. Answered ones are kept, so a late
`rug ctl wait` still gets its answer.
_Avoid_: using it for the lines `rug ctl` sends (a *command*).

**Wait** — a `rug ctl wait` that has not been answered (`control::Waiter`), for
tasks, for requests, or both. It keeps the last state it saw of each task,
because `x` and `R` can remove a row while it waits.

**Origin** — who started a task: the user (a key, or a headless run) or
`rug ctl` (`task::Origin`), including through a request the user approved. A
cached plan keeps its task's origin and resource counts (`PlanEntry`), because
the task's row can be cleared first. An agent may cancel only `ctl` tasks, and
replace a `user` plan only with `--replace`.

**Guest row** — a session module that `rug ctl` added to a session the user
already had (`SessionModule::guest`), marked `+` on the board. The `Shift` keys
reach it, and so does `C` with the cursor on it; lowercase keys only once it is
marked; and it does not count when
`Enter` decides whether to resume. With no session, `ctl` modules become one
with normal rows instead.

**Guide / stub** — the two texts of `rug skill` (`skill::GUIDE`, `skill::STUB`).
The guide explains `rug ctl` to an agent and is printed from the binary by
`rug skill show`, so it matches the installed version. The stub is the
`SKILL.md` that `rug skill install` writes; it only says when to use rug and to
read the guide. A line in it (`skill::MARKER`) marks the file as rug's to
replace.

### Screens and sessions

**Screen** — one of two top-level views, `Select` or `Run` (`app::Screen`).
The state explorer and fullscreen output take over the window but are not
screens.

**Select screen** — the full-window module picker (`ui::select`): filter with
`/`, mark with `Space`, fold by depth with `[` / `]`. `Enter` or any action
key enters Run for the current targets.

**Session** — the set of modules the Run screen acts on, plus that screen's
board and output view state (`app::RunSession`). Entering Run with exactly
the same module set *resumes* the session; a different set starts a fresh one
while old tasks keep running in the engine. `screen == Run` implies a session
exists. The README says "run session"; in code it is just `session`.

**Session module** — one entry in a session (`app::SessionModule`). `path` is
the identity; `module_idx` is a cache into `App::modules` re-resolved after a
refresh.

**Board** — the Run screen's status list, one row per session module
(`ui::run`). Actions apply to the whole session or to the *board subset*
(`RunSession::selected`); the `Shift` variant targets only the highlighted
row (`App::run_scope_indices`, `run_highlight_index`). The README calls it
the status board.

**Display task** — the task a board row shows for its module
(`App::display_task_for`): the one running there, else the last that ran, since
the row's *first task* (`RunSession::first_task`). A queued task is only noted
beside it (`apply +plan`) until it is its turn, and leaves no trace if it is
cancelled before. A task from before the session is tagged `·prev`, one
`rug ctl` started `·ctl` after its command. `TaskEngine::module_task` is the
same rule without a session, for `rug ctl` and the Select screen.

**Earlier failure** — a task that failed before the display task took its row
(`App::earlier_failure`), noted there as `✗destroy` and counted as failed. It
stands until the same command finishes in the module, or the user starts a task
there that need not wait, which moves the row's first task on. `e` turns the
output pane to it.

**Output pane** — the display task's lines (`App::run_output_task`) under the board, ANSI-styled,
optionally wrapped (`w`), fullscreen on `Enter`. Layout is in *char* indices
into the ANSI-stripped line (`ui::output_layout`).

**Search** — a query over the display task's output (`output_search::OutputSearch`),
opened with `/`, stepped with `n` / `N`. It is *typing* while its field takes
the keys, then *kept*; it belongs to the session, so another board row is
searched for the same text. Matches are char ranges like a selection's, and are
extended as output is appended, never recomputed per frame.
_Avoid_: filter (that hides rows; a search hides nothing).

**Pin** — the content the output pane is held on while output arrives
(`output_search::OutputPin`), set by scrolling up, by a jump to a match, and for
as long as text is selected. Without one the pane follows the tail. Scrolling
moves the pin, reaching the end drops it, and so does a new display task.

**Selection** — a drag over the output pane (`app::OutputSelection`). A press
only arms a `PendingSel`; a drag materializes it; release copies (native
clipboard plus OSC 52). A plain click never selects, it only clears.

**Modal** — the single active overlay (`app::Modal`): `Help`, `Confirm`,
`RequestEnded`, `NoLock`, `HeldLock`, `CancelTasks`, `KillTasks`, `ClearTasks`, `Reset`, `Quit`.
Mutually exclusive by construction. Only a plain `y` confirms one, and not before it has been
drawn and input has paused (`ui::ConfirmGuard`). Destructive commands (`ConfirmKind`: apply, destroy,
init -upgrade, force-unlock) always pass through `Confirm`, which for an apply
names the cached plan it showed: a different one by the time it is confirmed
puts the dialog up again, or ends the request it was for. Plan inputs that
changed while it was up put it up again once, with the warning. `Quit` is the one
modal that can sit over fullscreen output and the state explorer, and it has
two stages (`App::quit_step`): a confirmation, then — once a shutdown has
begun — the list of tasks rug is waiting on.

### State explorer

**State explorer** — the full-window browser of one module's terraform state
(`app::StateExplorer`, content from `state::read_state`, loaded in the
background). It reads the state terraform's own commands would act on: the
active workspace's file for a local backend, `state pull` for a remote one or a
file that doesn't list its resources (OpenTofu encrypts state), never a leftover
local file. Rows are grouped by module prefix (`app::ExplorerRow`): a
selectable *module header* above its indented member resources.

**Resource detail** — the drill-down from an explorer row
(`app::ResourceDetail`): the instance JSON, with every value the instance's
`sensitive_attributes` lists replaced by `(sensitive)`
(`state::mask_sensitive`). `v` reveals them for that one detail view only;
reopening masks again. Masking knows only what the state file records.

**Target / targeted** — a `-target=` address, or an operation scoped by them.
`Space` on a module header targets the whole module as one address; covered
members are deduplicated (`state::is_covered_by`). A task shows `·T{n}`; a
targeted cached plan shows `P:{age}·T{n}` and warns in the apply confirm.

**Explorer op** — an operation launched from the explorer
(`app::ExplorerOpKind`): `Taint` and `StateRm` run one address at a time
through a `PendingOp` queue; `TargetedApply` and `TargetedDestroy` run as a
single command carrying every `-target=` flag and never run the cached
plan. Results are shown as an `OpResult` until dismissed. The queue lives in the
explorer, so the user can *leave* an op only when that loses nothing
(`PendingOp::can_leave`); its task goes on, on the board. *Stopping*
(`App::stop_op`) starts no more addresses but lets a running one finish:
terraform ignores an interrupt during `taint` and `state rm`.
_Avoid_: cancel for the second (that is what the board does to a task).

## Architectural commitments

Changing any of these is a redesign, not a refactor. If a change requires one,
say so explicitly rather than drifting.

- **Plans never touch disk.** Plan bytes live only in anonymous fds and reach
  terraform via `/dev/fd/N`; there is no plan path to leak or clean up.
- **One engine for both front ends.** Headless mode and the TUI drive the same
  `TaskEngine`; behaviour differences live in how events are polled, not in
  what runs.
- **One running plus one queued task per module.** The engine, not the UI,
  enforces it; a new enqueue displaces the queued task.
- **Cancel is SIGINT first, SIGKILL only on escalation.** Unix-only by design;
  there is no non-unix cancel path. This holds for every way out: quitting
  and SIGINT/SIGTERM/SIGHUP go through the engine's shutdown, and rug does
  not exit while a task is active unless a deadline it set has passed.
- **Children never share rug's terminal.** A task's child runs in its own
  session with no stdin, so it can neither prompt nor receive a tty-generated
  signal. rug is the only sender, which is what makes "exactly one SIGINT"
  true: terraform treats a second interrupt as an ungraceful stop.
- **Only a key pressed in the TUI confirms a request.** `rug ctl` can ask for an
  apply, destroy, `init -upgrade` or force-unlock, never answer for the user,
  and there is no flag or config field that does. It is a guardrail for an agent
  using rug as intended, not a security boundary.
- **Module identity is the path.** Indices into `App::modules` are caches that
  get remapped after a refresh; nothing persists them.
- **`App` is UI-agnostic.** `ui/` reads its `pub` fields and calls its
  methods; the draw pass writes back only geometry (`ViewportHeights`,
  `OutputLayout`). App tests need no terminal.
- **Config lookup is bounded.** The `rug.toml` walk stops at the repo root or
  `$HOME`, and a malformed file is an error, never a silent fall-through to an
  ancestor. An unknown key counts as malformed.
- **Untrusted text never drives the terminal.** Task output, directory names,
  resource keys and lock holders are data. Every reading of output goes through
  `util::pieces`, module names are escaped in `Module::new`, and `ui::draw`
  neutralises control characters in the finished frame.
- **The terminal is always restored.** `run_tui` pops the keyboard-enhancement
  flags before leaving the alternate screen and never prints while raw mode is
  on. Termination signals are handled, not fatal, so this covers a `kill` and
  a hangup too. The event loop never blocks on the terminal itself: input is
  read on its own thread (`ui::input`), because crossterm's reader spins
  forever on a hung-up tty.
