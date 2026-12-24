# rug — terraform/tofu multiplexer

**Run terraform/tofu across every module in your repo — in parallel, from one terminal.**

rug discovers the root modules under a directory tree and multiplexes commands
across them: an interactive TUI by default, a headless CLI for scripts and CI,
and `rug ctl`, so a coding agent can work in the TUI beside you.

![Eighteen terraform modules planned in parallel on the rug status board](docs/demo-hero.gif)

**Documentation: [terrabyteian.github.io/rug](https://terrabyteian.github.io/rug/)** —
including [why rug](https://terrabyteian.github.io/rug/why/), a
[first-session walkthrough](https://terrabyteian.github.io/rug/getting-started/),
the [FAQ](https://terrabyteian.github.io/rug/faq/) and the
[changelog](https://terrabyteian.github.io/rug/changelog/).

## Work with your coding agent

Tell your agent "open rug and plan the networking modules". It opens rug beside
you, the plans run on a board you can watch, and it reports what they would
change. Say "apply the first one" and rug asks *you*: nothing changes until you
press `y`.

![A coding agent opens rug, plans three modules, and asks to apply one, which runs once the user approves it in rug](docs/demo-agent.gif)

*A real Claude Code session. The agent works on the left; the `o` and `y` on the
right are the user's keys, pressed here by the recording script.*

```sh
rug skill install      # once: teaches your agents to use rug
```

- **Any agent with a shell.** Agents use the `rug ctl` command, so there is no
  plugin or MCP server to run.
- **Any terminal.** Side by side in tmux, herdr, Rex, Zellij or another
  multiplexer, or in two ordinary terminal windows. If rug is already open, the
  agent uses that one.
- **One board for both of you.** The agent's tasks appear on your board, tagged
  `·ctl`, and use the same cached plans.
- **It can plan, but it can't approve.** Apply, destroy, `init -upgrade` and
  force-unlock wait for your `y`, and an apply runs exactly the plan you were
  shown.

See [Agent control](#agent-control) for the commands and the limits.

## Install

**Homebrew** (macOS on Apple Silicon, Linux):

```sh
brew install terrabyteian/tap/rug
```

Upgrade with `brew upgrade rug`. Use either Homebrew or the install script, not both: the script's copy in `~/.local/bin` usually comes first on `PATH` and hides the Homebrew one.

**Install script:**

```sh
curl -fsSL https://raw.githubusercontent.com/terrabyteian/rug/master/install.sh | sh
```

Pin a specific version:

```sh
curl -fsSL https://raw.githubusercontent.com/terrabyteian/rug/master/install.sh | RUG_VERSION=v0.18.0 sh
```

The installer places the `rug` binary in `~/.local/bin` (override with `RUG_INSTALL_DIR`) — make sure that directory is on your `PATH`.

The installer checks the download against the release's published SHA-256 checksums and aborts on a mismatch. It needs `sha256sum` or `shasum`. Releases up to v0.13.3 predate published checksums, so pinning one of them installs with a warning that the download was not verified.

**Build from source** (requires Rust):

```sh
cargo install --locked --path .
```

Then point it at your infrastructure:

```sh
rug                    # discover modules under the current directory
rug --dir infra/       # start from a specific root
```

## Features

Everything below is real output, recorded against the fixture tree in this repo.

### Pick your modules fast

Type `/` to narrow the list as you type, `Space` to mark modules, `*` to grab
everything visible, and `[` / `]` to fold the tree by depth. The last part of
each path is bold. A shaded row shows the cursor, and a dot marks each
module you’ve selected.

![Filtering the module list live, multi-selecting, and folding the tree by depth](docs/demo-select.gif)

### Watch every run, live

One board for the whole run: command, status, timing, and resource changes per
module, with the highlighted module's output streaming underneath. `Enter`
fullscreens the output. `C` cancels — an interrupt first, not a hard kill, so
terraform shuts down gracefully and releases its state lock.

![Three plans running in parallel with live output, fullscreen, and a clean cancel](docs/demo-run.gif)

*Cancelling only the marked task: the other two run to completion.*

One task runs per module at a time, and one more can wait behind it. The row
shows the running one until it is done, with what comes next beside it:
`apply +plan` (just `+` in a narrow terminal).

If a task fails and another one takes over its row, `rug ctl`'s or one you had
queued, the row keeps a red `✗destroy`, and `e` shows what the failed task
printed. The mark goes away when the same command finishes there, or when you start
something else in that module yourself.

### Apply the exact plan you reviewed

A successful plan is saved per module and badged `P:{age}`. Apply consumes that
saved plan instead of re-planning, and the confirm dialog shows what each plan
changes (`+1 ~0 -2`, destroys in red), how old it is, and the total for several
modules. If a new plan lands while the dialog is open, rug shows it and asks
again. No drift between what you reviewed and what ships.

A saved plan is dropped once an apply, a destroy, a taint or a `state rm` has
changed the module's state since, because terraform would refuse it as stale.

The dialog also warns, and marks the module `⚠`, when files have changed since
the plan started: your edit is not in that plan, or may not be if you made it
while the plan ran. You can still apply it. rug compares the contents of what
terraform reads by itself: the configuration of the module and of the local
modules it calls, `terraform.tfvars`, `*.auto.tfvars` and
`.terraform.lock.hcl`. It does not notice changes to a file passed with
`-var-file` or read by a function such as `file()`.

Saved plans never touch disk — plan output can contain secrets. rug holds each
plan in memory (Linux) or in an unlinked anonymous file (macOS) and hands it to
terraform via `/dev/fd`, so it has no filesystem path and vanishes when rug
exits, even on a crash.

`rug apply` and `rug destroy` on the command line work the same way: they plan,
show what would change, and apply those plans if you agree. See
[Reviewing before an apply](#reviewing-before-an-apply).

![Planning a module, then applying the cached plan it produced](docs/demo-cached-plan.gif)

### Browse state without leaving the terminal

Press `s` on any module to open the state explorer: resources grouped by child
module, tainted resources flagged, `/` filtering by address, and `Enter` to
inspect any resource's attributes as highlighted JSON. Values the state marks
sensitive show as `(sensitive)` until you press `v`. The explorer follows the
active workspace, and reads a remote backend or a state that OpenTofu encrypted
with `state pull`.

![Browsing 48 state resources grouped by module, filtering, and inspecting one](docs/demo-explorer.gif)

### Target exactly what you mean

In the explorer, `Space` on a module header selects the whole module as a single
`-target=`. Targeted plans land on the task board like any other task, and
applying a targeted cached plan warns you and lists precisely which addresses it
covers — nothing sneaks in.

![Selecting a whole child module in the explorer and running a targeted plan and apply](docs/demo-targeted.gif)

*The `·T{n}` chip on a task counts its `-target=` addresses.*

### Also in the box

- **Force-unlock** — `U` shows who holds the state lock, for which operation and
  since when, and clears it after a confirm. rug learns of a lock from a task
  that failed on it, so if `U` says it has seen none, run a plan to be sure. A
  lock on local state can't be force-unlocked: `U` shows who holds it, and it goes
  away when that process ends. Then just run the command again. The same goes for
  a lock in the `pg` backend, but Postgres doesn't say who holds it. `holder
  unknown` can also show for an `http` backend: terraform doesn't always print who
  holds the lock.
- **Copy output anywhere** — drag to select in the output pane (auto-copies on
  release), `y`/`Y` re-copy; OSC 52 means copying works over SSH and inside
  tmux or zellij. See [key bindings](#tui-key-bindings).
- **Search the output** — `/` finds a resource or an error in a long plan, `n` /
  `N` step through the matches, and the search follows you from module to module.
- **Retry what failed** — `f` / `F` jump between failed modules, and `!` marks them
  all for the next `p` or `a`.
- **Output wrap** — `w` toggles character wrap in the output pane.
- **What counts as a module** — any directory holding `*.tf`, `*.tf.json`,
  `*.tofu` or `*.tofu.json` files. It is a root module (runnable) when it has a
  lock file, local state, or a `backend` or `cloud` block; otherwise it is a
  library module, which rug does not run. A new module becomes a root module
  once you add such a block, or run `init` in it if it uses a provider (that
  writes the lock file).
- **Git worktrees are skipped** — a linked worktree (`git worktree add`) below
  the start directory holds another branch's copy of the same modules, so rug
  does not look inside it. `rug list` names the ones it skipped. To work on one,
  start rug in it or point `--dir` at it. Submodules are searched, and
  `.gitignore` has no effect.
- **Library modules** — `--show-library` also lists modules with no
  backend/cloud/state signals.
- **One config, any depth** — a single `rug.toml` at the repo root applies no
  matter where you run from. See [Configuration](#configuration).
- **Arbitrary subcommands** — `rug exec validate --all` runs anything the
  binary supports.
- **Clean shutdown** — quitting, `Ctrl-C`, a `kill`, a CI cancel or a dropped
  ssh session interrupts running tasks so terraform can release its state
  locks before rug exits. See [Quitting](#quitting) and
  [Stopping a headless run](#stopping-a-headless-run).
- **Never waits on a prompt** — tasks run without access to your terminal, and
  with `TF_INPUT=0` unless you set `TF_INPUT` yourself. A variable with no
  value is an error in the task's output, not a prompt nobody can see, and
  anything terraform launches that would ask on the terminal (an ssh key
  passphrase during `init`, say) fails instead of hanging — load keys into
  `ssh-agent` first.

## Headless mode

The same engine without the UI: output streams with a per-module prefix, and
the exit code tells CI what happened.

![rug list, then a filtered headless plan streaming per-module output](docs/demo-headless.gif)

`--dir` must come **before** the subcommand.

### Headless subcommands

| Subcommand | What it runs | Notes |
|---|---|---|
| `init` | `terraform init` | |
| `plan` | `terraform plan` | |
| `apply` | `terraform plan`, then `terraform apply` of that plan | [shows what the plans change and asks](#reviewing-before-an-apply) in between. With `-y`: `terraform apply -auto-approve` |
| `destroy` | `terraform plan -destroy`, then `terraform apply` of that plan | the same. With `-y`: `terraform destroy -auto-approve` |
| `exec <cmd> [-- args...]` | arbitrary subcommand | never prompts for confirmation |
| `list` | prints the config file in use and discovered modules, then exits | takes `--filter` and `--exclude`, to preview what they select; names any skipped git worktrees on stderr |

**Common flags** (init/plan/apply/destroy/exec):

| Flag | Description |
|---|---|
| `--filter <string>` | Only run on modules whose path, as shown by `rug list`, contains this substring. Repeat it to add modules: one that contains any of the values is selected. An empty value is an error, so an unset variable in a script cannot select everything |
| `--exclude <string>` | Leave out modules whose path contains this substring, whatever `--filter` or `--all` selects. Can be repeated. An empty value is an error, and so is one that matches no module: a typo stops the run instead of running the module you meant to protect |
| `--all` | Run on all discovered root modules — also what happens when `--filter` is omitted |
| `--parallelism <N>` | How many modules to run at once, at least 1. Overrides `parallelism` in `rug.toml` for this run |
| `-y` / `--yes` | Don't plan first and don't ask (apply and destroy; not accepted by `exec`) |

**Examples:**

```sh
rug --dir infra/ plan --all
rug --dir infra/ apply --filter vpc        # plan, review, then apply that plan
rug --dir infra/ apply --filter vpc -y     # for CI: apply without asking
rug --dir infra/ plan --filter network --filter dns --exclude prod
rug --dir infra/ plan --all --parallelism 8 -- -lock=false -var-file=prod.tfvars
rug --dir infra/ exec validate --all
rug --dir infra/ list --exclude prod
```

Arguments for terraform go after `--`; rug's own flags (`--filter`, `--all`) go
before it. `exec` also takes them without `--` if the first is not a flag, as in
`rug exec --filter vpc state list`. rug's flags go before those as well:
`rug exec state list --filter vpc` is an error, because terraform would get the
filter and every module would run. If terraform has a flag of the same name and
you mean that one, put `--` before the subcommand. See [Extra arguments](#extra-arguments-workspaces-and-ordering).

### Reviewing before an apply

Without `-y`, `apply` and `destroy` plan every selected module first, list what
the plans change, and ask once:

```
About to run APPLY on 2 of 3 modules:
  • platform/dns                 +1 ~0 -2
  • platform/networking          no changes, skipped
  • platform/networking/subnets  outputs only

Total: +1 ~0 -2

Continue? [y/N]
```

`y` applies exactly those plans, whatever you edit in the meantime. Any other
answer, or a closed stdin, applies nothing and exits `1`.

- If any plan fails, rug applies nothing and exits `1` without asking.
- If no module has changes, it says so and exits `0` without asking.
- `changes unknown` means that rug found no counts in the output, as with
  `-json`. The plan is applied if you say `y`.
- A plan that became stale, because something else changed the state before you
  answered, fails with terraform's own message.

Sometimes rug can't plan first. It then says why, asks with only the module
names, and runs `apply -auto-approve` or `destroy -auto-approve` on all of them.
This happens if:

- a selected module uses the `remote` backend, which can't save a plan that runs
  remotely. A `cloud` block can, with OpenTofu or with Terraform 1.6 or later;
- an argument can't be combined with a saved plan. See
  [Extra arguments](#extra-arguments-workspaces-and-ordering).

### Output and exit codes

**Output:** stdout carries only the `[module] …` lines of terraform's own
output, so it is safe to pipe or parse. rug's own messages go to stderr: when
every task has finished it prints a summary, one row per module in the order
they were listed — status, duration and, for `plan`, `apply` and `destroy`,
the resource counts (`outputs only` for a plan that only saves new output
values) — and a one-line total:

```
rug: summary
  platform/dns                 success  0.2s  +1 ~0 -0
  platform/networking          success  0.2s  +1 ~0 -0
  platform/networking/subnets  failed   0.1s
rug: 3 modules: 2 succeeded, 1 failed in 0.3s, +2 ~0 -0
```

After a review the summary is about the apply, and leaves out the modules that
were skipped. An `apply` or `destroy` that fails has no counts, because
terraform doesn't say how far it got.

A run of a single module gets that total as one line
(`rug: platform/dns: success in 0.2s, +1 ~0 -0`). The summary is also printed
when a signal stops the run, and `rug list` prints none.

**Colour:** terraform and tofu colour their output even when it is piped. rug
removes those escape codes unless stdout is a terminal, so
`rug plan --all > plan.log` and `| grep` get plain text. Set `NO_COLOR` to any
non-empty value to strip them on a terminal too. The summary on stderr follows
the same rule for stderr. The TUI always shows colour.

**Exit codes:**

| Code | Meaning |
|---|---|
| `0` | Every task succeeded, or there was nothing to apply |
| `1` | A task failed, you declined, no modules were selected, or a `--filter` or `--exclude` value was refused — a failed plan fails the pipeline |
| `2` | Invalid command line |
| `130` / `143` / `129` | rug was stopped by SIGINT (`Ctrl-C`) / SIGTERM / SIGHUP: `128` plus the signal number |

### Stopping a headless run

`Ctrl-C`, a CI job cancel or timeout (SIGTERM) or a closed terminal (SIGHUP)
does not abandon terraform mid-run. rug sends every running task a single
interrupt — what one `Ctrl-C` does to terraform run by hand — so it stops
gracefully and releases its state lock. rug keeps streaming output until every
task has exited, prints how many were cancelled, and exits with the signal's
code from the table above. Tasks that had not started yet never start.

The same goes for the plans that `apply` and `destroy` make first: after a
signal nothing is applied. At the confirmation prompt a signal ends rug at once,
with the same exit code.

Send the signal a second time to kill whatever is still running. That is a
hard kill: terraform gets no chance to clean up and can leave a state lock
behind. rug never escalates by itself in headless mode, so if your CI kills a
cancelled job after a grace period, make that period long enough for terraform
to finish the operation it is in the middle of.

`nohup rug …` survives a closed terminal: rug leaves SIGHUP ignored when it was
started that way.

## Agent control

`rug ctl` lets a coding agent, or a script, work with a rug that you have open
in another terminal. It can see what ran, wait for it, and start plans and
inits on your board. It can also ask to apply, destroy, upgrade or unlock, but
none of that runs until you approve it in rug.

![rug ctl adds a module to the user's board, is refused a plan the user made, and asks for a destroy that the user declines](docs/demo-ctl.gif)

*`rug ctl` on the left, your rug on the right. The new module joins as a guest
row (`+`), a plan you made is refused without `--replace`, and the destroy you
decline exits `4`.*

**Set up your agent** once:

```sh
rug skill install
```

Then ask for what you want: "open rug and plan the networking modules", and
later "apply the first one". The agent tells you what the plans would change
before it asks to apply them.

**Where rug runs** doesn't matter: `rug ctl` finds it by project, not by window.

- **Already open?** The agent uses that rug, in whatever terminal it is.
- **Not open, in a multiplexer:** the agent opens rug in a pane beside itself.
  The guide has the commands for tmux, herdr and Rex, and tells the agent to use
  the equivalent in others, such as Zellij, screen, WezTerm or kitty.
- **Not open, in a plain terminal:** the agent asks you to run `rug` in another
  window or tab of the same project, and carries on when it is open.

Both have to run on the same machine, as the same user.

`rug skill install` writes a short skill, `rug/SKILL.md`, in `~/.agents/skills`,
and in Claude Code's skills directory (`~/.claude/skills`, or under
`CLAUDE_CONFIG_DIR`) if you use Claude Code. It never overwrites a file that rug
didn't write. The skill tells the agent to run `rug skill show`, which prints the
full guide from the rug you have installed, so upgrading rug upgrades the guide
too. For an agent that reads neither directory, tell it to run `rug skill show`.
To remove the skill, delete those `rug` directories.

**What the agent uses**, and you can too:

```sh
rug ctl modules                      # module names, latest tasks, cached plans
rug ctl plan platform/networking platform/networking/subnets --show --wait
rug ctl output platform/networking   # what the module's task printed
rug ctl apply 1 --wait               # ask you to apply plan 1, and wait for it
```

| Command | What it does |
|---|---|
| `ready` | Wait until a rug for this project is open (`--timeout`, 10 seconds by default) |
| `status` | Show the active tasks, cached plans and open requests, with their ids |
| `modules` | List the modules, each with the task running there or else the last one that ran, the task queued behind it, an earlier one that failed, and the cached plan |
| `refresh` | Look for modules again, as `r` does, and print which were added or removed |
| `output <module or task id>` | Print a task's output: the last 200 lines, or `--tail N` / `--all`. Write a module whose name is a number as `./123` |
| `wait <id>…` | Wait for tasks to finish, or for you to answer requests and for what they start. `--timeout` stops the waiting, nothing else |
| `plan <module>…` | Plan, caching each plan for a later apply. `--replace` is needed to replace a plan you made |
| `init <module>…` | Run `init` |
| `apply <plan id>…` | Ask you to apply exactly these cached plans |
| `destroy <module>…` | Ask you to destroy |
| `init --upgrade <module>…` | Ask you to run `init -upgrade` |
| `unlock <module>…` | Ask you to force-unlock |
| `cancel <id>…` | Interrupt tasks that `rug ctl` started, or take back requests |
| `show <module>` | Put the module's output on your screen |

`plan` and `init` print the new task ids and return at once. `--wait` waits for
the tasks as `wait` would, and `--show` also shows the first module's output.
One unknown module name, or one module that already has a task queued behind
a running one, refuses the whole command and starts nothing.

Module names are exactly as `rug ctl modules` prints them. `--json` prints the
answer as one JSON value, and escape codes are always removed from task output.

**Requests.** `apply`, `destroy`, `init --upgrade` and `unlock` run nothing.
Each makes a request with an id such as `r3`, and rug's header shows
`1 request · o to review`. Nothing pops up over your work.

1. On Select or Run, `o` opens the oldest request in the usual confirm dialog.
   For an apply it shows each plan's id and what the plan would change, and
   warns if files have changed since.
2. `y` runs it, `n` declines it, and any other key closes the dialog and leaves
   the request open.

A request is for the plan it named. If that plan is no longer the cached one
when you press `o` or `y`, the request ends, nothing runs, and both you and the
agent are told. The same goes for an unlock whose lock is gone or is another
one. A request stays open when the command that made it stops or times out;
asking for the same thing again returns the open request. Resetting the session
(`R`) or leaving rug ends open requests.

**What stays yours:**

- **Approval.** Only a key you press in rug approves a request. `rug ctl` has no
  way to skip that.
- **Your plans.** `plan` refuses a module whose cached plan you made, or whose
  plan you are still running, unless it is given `--replace`.
- **Your tasks.** `cancel` only interrupts tasks started through `rug ctl`. It
  never kills: cancelling a task twice does nothing the second time.
- **Your screen.** `show` and `--show` leave it alone if you pressed a key in
  the last two seconds, or have a dialog, a filter, the search field, selected
  output text, fullscreen output or the state explorer open. `plan --show` and
  `init --show` still start their tasks. `refresh` keeps your marks and cursor where they are,
  and is refused if it would remove a module you have a dialog or the state
  explorer open on.
- **Your session.** Tasks started through `rug ctl` appear on the Run board,
  tagged `·ctl`. With no session yet, their modules become one. Otherwise a
  module your session lacks joins as a *guest row*, marked `+`: the `Shift`
  keys and `C` work on it, but lowercase keys skip it unless you mark it, and it
  doesn't stop `Enter` from resuming your session.

**Which rug:** the one started in the current directory (or `--dir`, which goes
before `ctl`), otherwise one started above or below it. If several match,
`rug ctl` lists them and you choose with `--pid`.

| Exit code | Meaning |
|---|---|
| `0` | Done, and for `wait` or `--wait` every task succeeded and every request was approved |
| `1` | A task failed or was cancelled, a request ended without an answer, or rug refused the command |
| `2` | Invalid command line |
| `3` | No rug is open for this project, several are, or it can't be reached |
| `4` | You declined the request |
| `5` | The wait timed out; tasks are still running and requests still open |

rug listens on a socket in `/tmp/rug-<uid>/` that only your user can open. The
help overlay (`?`) shows whether agent control is on. Set `control = false` in
`rug.toml` to turn it off.

An agent whose shell is sandboxed may not be allowed to use Unix sockets.
`rug ctl` then says it can't connect. For Claude Code's sandbox, allow the
directory in its `settings.json`, with your own user id (`id -u`):

```json
{ "sandbox": { "network": { "allowUnixSockets": ["/tmp/rug-501"] } } }
```

## Extra arguments, workspaces and ordering

**Extra arguments.** Tasks inherit rug's environment, so terraform's own
`TF_CLI_ARGS_<command>` and `TF_VAR_<name>` variables work in the TUI and
headless alike:

```sh
TF_CLI_ARGS_plan="-var-file=prod.tfvars" rug
```

Each task runs in its module's directory, so a relative path is resolved
there. Scope the variable to the command: a plain `TF_CLI_ARGS` would also
reach the apply of a saved plan, and terraform refuses variables there.

Headless, every command that runs terraform also passes on what follows `--`,
after the arguments rug adds itself:

```sh
rug plan --all -- -lock=false -var-file=prod.tfvars
rug init --filter vpc -- -upgrade
```

The confirmation prompt of `apply` and `destroy` shows these arguments, because
they can change what you approve: `rug apply -- -destroy` destroys.

Without `-y`, these two commands [plan first](#reviewing-before-an-apply), and
rug passes each argument to the step it is for:

| Arguments | Go to |
|---|---|
| `-var`, `-var-file`, `-target`, `-target-file`, `-exclude`, `-exclude-file`, `-replace`, `-refresh`, `-refresh-only`, `-destroy` | the plan |
| `-lock`, `-lock-timeout`, `-parallelism`, `-input`, `-json`, `-no-color`, `-compact-warnings`, `-concise`, `-show-sensitive`, `-deprecation`, `-consolidate-warnings`, `-consolidate-errors` | the plan and the apply |
| `-auto-approve`, `-suppress-forget-errors` | the apply |
| anything else, such as a saved plan (`rug apply -- tfplan`) | no plan first: rug asks without showing changes |

The two steps read `TF_CLI_ARGS_plan` and `TF_CLI_ARGS_apply`, for a destroy as
well. With `-y` there is one step, which reads `TF_CLI_ARGS_apply` for `apply`
and `TF_CLI_ARGS_destroy` for `destroy`. So that none of your arguments gets
lost, rug doesn't plan first either if:

- `TF_CLI_ARGS_apply` or `TF_CLI_ARGS` has an argument that is not for the apply
  of a saved plan, such as `-var-file` or `-target`; put it in
  `TF_CLI_ARGS_plan` instead.
- `TF_CLI_ARGS_destroy` is set and you run `rug destroy`.

An ephemeral variable is needed in both steps: set it with `TF_VAR_<name>`.

rug leaves the arguments for terraform to judge, but two affect the summary:

- `-json` leaves the resource counts out of it.
- `rug plan` refuses `-detailed-exitcode`. It makes terraform exit `2` when a
  plan has changes, which rug would report as a failure. If the flag is in
  `TF_CLI_ARGS_plan` or `TF_CLI_ARGS`, rug turns it off for every plan it runs,
  in the TUI too.

Before `--`, `--parallelism` and `--exclude` are about modules. After it,
`-parallelism=N` limits the resources each terraform works on at once, and
OpenTofu's `-exclude=ADDRESS` leaves out a resource.

**Workspaces.** rug has no workspace picker; set `TF_WORKSPACE` to select one
for a whole run.

**Data directory.** If you set `TF_DATA_DIR`, rug looks there instead of in
`.terraform`, relative to each module as terraform does, and does not list the
modules that `init` downloaded into it.

**Ordering.** rug does not know how modules depend on each other. It runs what
you select in parallel, up to `parallelism` at a time. When order matters,
stage the runs yourself: apply rows one at a time with `A` in the TUI, or
chain headless commands
(`rug apply --filter network -y && rug apply --filter cluster -y`).

## Configuration

rug reads `rug.toml` from the start directory (`--dir`, defaulting to the
current directory) or the nearest ancestor that has one, stopping at the
repository root (the directory holding `.git`) or your home directory — so one
`rug.toml` at the top of the repo applies at any depth, and an unrelated
project's config further up is never picked up. If none is found there, rug
looks the same way from the current directory. `rug list` prints which file
was used; a `rug.toml` that exists but can't be parsed is an error rather than
being ignored. So is a key rug doesn't know: a misspelt `parallelism` stops rug
instead of leaving you with the default.

Because `binary` names a program to run, rug refuses a `rug.toml` owned by
another user. It accepts your own, root's, and one owned by whoever owns the
directory you started from, so a repo mounted into a container works.

All fields are optional:

```toml
# Name on PATH, or absolute path, of the terraform/tofu binary.
# Overridden by TF_BINARY env var; auto-detected if omitted.
binary = "tofu"

# Maximum number of concurrent terraform processes (default: 4, minimum: 1).
parallelism = 4

# Directories to skip during module discovery. The start directory itself is
# always searched, whatever its name. Git worktrees below it are always skipped.
ignore_dirs = [".terraform", ".git", "node_modules", ".terragrunt-cache"]

# Also list library modules (no backend/cloud/lock signals) in `rug list`,
# like --show-library (default: false).
show_library_modules = false

# Let `rug ctl` talk to an open rug (default: true).
control = true
```

**Binary detection priority:**

1. `TF_BINARY` environment variable
2. `binary` field in `rug.toml`
3. `tofu` on PATH
4. `terraform` on PATH

## TUI key bindings

The TUI has two screens. The **Select** screen is a full-window module picker;
`Enter` (or any action key) moves to the **Run** screen — a status board with a
live output pane for the highlighted module. Actions on the Run screen apply to
the whole session or a marked subset; the `Shift` variant targets just the
highlighted row. `Esc` returns to Select while tasks keep running; `Tab` jumps
back into the running session. The minimum usable terminal size is 40×10.

`?` lists the keys of the view you are in. If they don't all fit, `j` / `k`,
`PgUp` / `PgDn`, `g` / `G` or the mouse wheel scroll the list; any other key
closes it. The hints at the bottom of a view show fewer keys in a narrow
terminal.

Filtering or limiting depth keeps marked modules selected. The Select footer
shows how many are hidden and your position in the visible list. On Run,
`2/5 selected` means lowercase actions target the two marked modules.
The output pane still follows the highlighted row.

Only `y` confirms a dialog; any other key, `Enter` included, backs out. Keys
that arrive before a dialog has been on screen for a moment are dropped, and
pasted text only goes into a filter or search, so neither a paste nor a fast burst of
keys can confirm something you have not seen. On a [request](#agent-control)
from `rug ctl`, `n` declines it and any other key leaves it open.

**Select screen**

| Key | Action |
|---|---|
| `j` / `k` / `↑` / `↓` | Move cursor |
| `PgUp` / `PgDn` | Page up / down |
| `g` / `G` | Jump to first / last |
| `Space` | Toggle multi-select |
| `Ctrl+Space` | Range-select |
| `*` / `c` | Select all visible (again to unselect them) / clear selection and reset depth |
| `/` | Filter modules by name (`Enter` keep, `Esc` clear) |
| `Esc` | Clear the applied filter |
| `[` / `]` | Decrease / increase depth |
| Mouse wheel / click | Move cursor |
| `Enter` | Run the current selection |
| `Tab` | Resume the existing run session |
| `i` / `u` | Init / init `-upgrade` |
| `p` / `a` | Plan / apply |
| `d` / `U` | Destroy / force-unlock |
| `s` | State explorer for the highlighted module |
| `o` | Review the oldest request from [`rug ctl`](#agent-control) |
| `r` / `R` | Refresh modules / reset session |
| `?` | Help |
| `q` / `Ctrl-C` | Quit — asks first while tasks are running ([Quitting](#quitting)) |

**Run screen**

| Key | Action |
|---|---|
| `j` / `k` / `↑` / `↓` | Move board cursor |
| `g` / `G` | Jump to first / last |
| `PgUp` / `PgDn` | Scroll output pane; it stays there while a task prints, and follows again once you scroll to the end |
| `Space` | Toggle row in the board subset |
| `Ctrl+Space` | Range-select rows |
| `*` / `c` | Select all rows / clear subset |
| `!` | Make the failed rows the subset, so `p` or `a` retries just those (again to unmark them) |
| `f` / `F` | Jump to the next / previous failed row |
| `e` | Show the output of the failed task marked `✗` on the row, or go back |
| `i` / `p` / `a` / `d` | Init / plan / apply / destroy (subset, or all if none marked; a `+` [guest row](#agent-control) only if marked) |
| `I` / `P` / `A` / `D` | Same, highlighted row only |
| `u` / `U` | Init `-upgrade` / force-unlock |
| `C` | Cancel the running and queued tasks in scope; once all are cancelling, offer to kill them |
| `x` | Clear completed task history |
| Mouse drag | Select output text (copied to clipboard on release) |
| Mouse click | Move the board cursor to that row / clear the current text selection |
| Mouse wheel | Move the board cursor / scroll the output |
| `y` | Re-copy current text selection |
| `Y` | Copy the whole output of the highlighted task |
| `Enter` | Fullscreen output |
| `w` | Toggle output wrap |
| `/` | Search the output (`Enter` keep, `Esc` clear) |
| `n` / `N` | Next / previous match |
| `s` | State explorer for the highlighted module |
| `o` | Review the oldest request from [`rug ctl`](#agent-control) |
| `Esc` | Clear the search, then an active selection, then back to Select / exit fullscreen |
| `?` | Help |
| `q` / `Ctrl-C` | Quit — asks first while tasks are running ([Quitting](#quitting)) |

Selected text is copied two ways at once: to the system clipboard, and as an
OSC 52 escape so the copy also works over SSH and inside tmux
(`set -g set-clipboard on`, or `set -g allow-passthrough on`) or zellij, provided
your terminal supports OSC 52. On an X11 desktop without a clipboard manager,
what you copied is gone once you quit rug, as with any other program there.
To use the terminal emulator's native selection instead, hold `Shift` while
dragging. While text is selected the pane holds still; `Esc` or a click lets it
follow the output again. Output wrap (`w`) breaks lines at character boundaries. A plain
click (no drag) never starts a selection — it only clears the current one.

Search ignores case and works in the output pane and in fullscreen. The count
(`3/17`) grows while output streams in, and the pane stays on the match instead
of following: scroll down to the end to follow again. With wrap off, a line whose
match is past the right edge is shifted to show it. A kept search stays on when
you move to another module, so you can look for the same resource in each; press
`n` to go to its first match there. In a terminal too short for the output pane
(under 15 rows), searching opens fullscreen output.

`C` acts on the marked rows, or on all if none is marked. With the cursor on a `+`
[guest row](#agent-control) and nothing marked, it acts on that row alone. It
interrupts the tasks in scope that have not been interrupted yet. When all
of them have been, it offers to kill them instead, which can leave a state lock
behind.

**State explorer**

Resources are grouped by child module: a header row like `▸ module.net (3)`
sits above its indented member resources. `Space` on a header selects the whole
module as a single `-target=`; on a resource it selects that resource alone.
Targeted operations act on the current selection, or the highlighted row if
nothing is selected. The confirm dialog counts every resource a module address
covers, including those a filter hides.

| Key | Action |
|---|---|
| `j` / `k` / `↑` / `↓` | Move cursor |
| `PgUp` / `PgDn` | Page up / down |
| `g` / `G` | Jump to first / last |
| `Enter` | Inspect resource attributes (no-op on header rows) |
| `v` | In the attribute view: show / hide sensitive values |
| `Space` | Select resource — or the whole module on a header row |
| `c` | Clear selection |
| `/` | Filter resources by address (`Enter` keep, `Esc` clear) |
| `p` | Targeted plan (`plan -target=…`) |
| `a` | Targeted apply (`apply -target=…`, with confirmation) |
| `d` | Targeted destroy (`destroy -target=…`, with confirmation) |
| `t` | Taint (module selections expand to member resources; data sources skipped) |
| `D` | Remove from state (`state rm`, accepts module addresses) |
| `r` | Refresh state |
| `?` | Help |
| `Esc` | Clear the applied filter, then close |
| `q` | Close |

While one of these operations runs, a box shows how far it is:

| Key | Action |
|---|---|
| `Tab` | Leave the explorer and watch it on the Run screen, where `C` cancels it |
| `Esc` / `q` | Leave the explorer; it runs on |
| `C` | Taint and remove from state: stop after the current resource |

Taint and remove from state work through several resources one at a time, so you
can't leave those until they are done or you stop them with `C`. The resource
being worked on is finished first, because terraform doesn't interrupt either
command, unless it was still waiting for another task in the module. The result
lists what failed, with the error, and what was not done.

The attribute view hides every value the state file lists as sensitive —
values fed from a `sensitive = true` variable, and provider-sensitive
attributes such as `random_password.result` where the state records them — as
`tofu state show` does. Revealing them with `v` lasts only until you leave that
resource.

Operations launched from the state explorer appear on the Run screen task
board, joining the existing session or creating one. A targeted task shows a
`·T{n}` count next to its command (e.g. `apply·T2`), where `n` is the number of
`-target=` addresses. A module's cached-plan badge gets the same suffix when
the plan was targeted — `P:{age}·T{n}` — and applying such a plan warns you in
the confirm dialog and lists exactly which addresses the apply covers. Targeted
apply and destroy launched from the explorer run `-target=…` directly, never from
the cached plan.

### Quitting

With nothing running, `q` or `Ctrl-C` exits at once. With tasks running,
quitting is as careful as `C`:

1. The first `q` asks. The tasks keep running, and `Esc` goes back to them.
2. A second `q` interrupts every task and waits: the dialog lists what is
   still shutting down, and rug exits by itself when the last task stops.
3. A third `q` kills what is left without waiting, which can leave a state
   lock behind.

A `kill` (SIGTERM) or a lost terminal (SIGHUP: a dropped ssh connection, a
closed multiplexer pane) goes straight to step 2 — tasks are interrupted, the
terminal is restored, and rug exits with the signal's
[exit code](#output-and-exit-codes). Nobody may be there to press `q` again, so
tasks still running 30 seconds later are killed.

## Supported platforms

| OS | Architecture |
|---|---|
| macOS | arm64 (Apple Silicon) |
| Linux | x86_64 |
| Linux | arm64 |

The Linux builds need glibc 2.30 or newer, so Alpine (musl) is not supported.
There is no Intel Mac build.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in rug by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
