# Coding standards

What this repo actually does. These are descriptive — they were extracted from
the tree, not aspirational. A change that departs from one should say why.
Code is cited by symbol, not line number, so the citations survive edits.

`/code-review`'s Standards axis reviews against this file.

## Gates

Nothing lands red. `.github/workflows/ci.yml` runs these three commands on
every push to `master` and every pull request (docs-only changes are
skipped), on `ubuntu-latest` with the stable toolchain. It is the only job; it
does no release work, but `release.yml` calls it and waits for it. It is Linux-only on purpose, to stay inside the free
Actions tier even if the repo goes private — don't add macOS or larger
runners. CI is what executes the `target_os = "linux"` code (the `memfd` plan
cache) under test; macOS is covered by `scripts/release.sh`, which runs the
same three on macOS (the release runner, or the maintainer's Mac) before it will build anything (its
"Checks" step), so a local release is gated even if CI is unavailable:

```
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Clippy is zero-warning, not warning-tolerant: every `#[allow(...)]` in the
tree carries its reason beside it (`runner::spawn_task`,
`LockInfo::operation`, `App::ready_plan_for_task`, `App::push_task_for`,
and one in `ui/output_layout.rs`). `cargo fmt` output is
authoritative. `--skip-checks` is a recovery flag, not a workflow.

## Testing

**All tests are inline**, in a `mod tests` at the bottom of the file they
test — 23 files, ~280 `#[test]` plus 45 `#[tokio::test]`, no `tests/`
directory. Don't add a `tests/` file for something that could be a `mod tests`.

**Seams are pure functions with the environment passed in.** `config.rs`
splits `find_config_file` / `Config::load` into a thin wrapper plus a
"testable core" (`find_config_file_in`, `Config::load_with`,
`resolve_binary`) that takes `$HOME`, the env override, or a PATH
predicate as a parameter. Tests never set env vars or `chdir`; the only
`current_dir()` in the tree is the config fallback in `Config::load_with`.
Filesystem tests build a `tempfile::tempdir()` and pass it in.

**Engine and app tests spawn real processes.** `TaskEngine::new("echo", 1)` /
`"false"` stand in for terraform (the `engine.rs` tests, `app.rs`'s
`echo_app_at`); the
tests are `#[cfg(unix)]` and every drain sits under a 10s
`tokio::time::timeout` so a stuck engine fails instead of hanging. Signal
behaviour is tested with `sh -c` scripts (`engine.rs`'s `sh_spec`): a `trap`
makes a child that cleans up on SIGINT or ignores it, and the script prints
`ready` once the trap is installed so the test never signals too early. A
script that should die on SIGINT must `exec` its last command — a shell
interrupted between two commands waits for the next one to finish.

**The render path is tested through `TestBackend`.** `ui/mod.rs` tests draw
the real `draw()` into `ratatui::backend::TestBackend` (`draw_at`,
`draw_buffer`, `render_to_string`) and assert on
symbols or cell styles. `SIZES` spans every width/height
tier plus the 40×10 floor; each screen has a `*_renders_at_all_sizes` test and
a cursor-row legibility test built on the `lift_color(fg) == fg` invariant
(`ui::theme::lift_color`). A new screen or overlay gets both.

Mouse behaviour is driven by calling `handle_mouse` with synthesized events.
**Key handlers are mostly not driven from tests**: the exceptions feed keys
through `draw_and_read` to test how confirm dialogs treat input. Otherwise tests
construct state (`demo_app`, `make_session`,
`attach_output`) and call `App` methods. Keys are covered end-to-end by the
`/verify` skill instead: build, drive the binary in a pty against `fixtures/`,
snapshot the `pyte` screen (`.claude/skills/verify/SKILL.md` has the DA1-reply
and SGR-mouse gotchas). Say in the PR which of the two covered a change.

`copy_to_clipboard` is a no-op under `cfg(test)` so
tests can exercise the real mouse-release path without clobbering the
developer's clipboard. Anything new that touches the terminal or user data
from a test-reachable path needs the same guard.

`unwrap()` / `expect()` are common in tests and nearly absent from production
code (two in `runner.rs` right after a piped spawn, one in `state.rs`).
Production paths use `let … else`, `unwrap_or`, `.ok()` and degrade instead of
panicking.

## Errors

No `thiserror`. Three shapes, don't mix them:

- **`anyhow::Result` at the process boundary** — `main.rs`, `config.rs`,
  `discovery.rs`, `ui::run_tui`. `bail!` for user-facing CLI failures
  (`"no matching root modules found"`, `"{failed} task(s) failed"`), `.context`
  to name the phase or file; a present-but-malformed `rug.toml` is an error
  that names its path (`Config::from_file`). Headless exits `1` via `main`'s
  `Result`, never `process::exit` (`main::run_headless`); a run stopped by a
  signal returns `ExitCode` `128 + signal` through the same path, so the
  terminal is restored and children reaped before the process ends.
- **Failure is data inside the TUI.** There is no statusline or message
  field. A failed read is a variant the draw pass renders:
  `StateContent::Error(String)` (drawn by the explorer in `ui/mod.rs`),
  `OpResult` entries of `(address, success)`, a spawn failure becomes the
  output line `error: failed to spawn: {e}` plus `TaskStatus::Failed`
  (`runner::spawn_task`). Messages are lowercase and say what failed.
- **Degrade on best-effort paths.** `PlanHandle::anonymous()` failing yields
  an uncached plan, not no plan (`App`'s plan enqueue); clipboard writes are
  `let _ =`; a failed `refresh_modules` keeps the old list;
  channel sends are `let _ = tx.send(..)` — a gone receiver is not
  an error.

Don't `println!`/`eprintln!` from the TUI — the terminal is in raw mode. The
only prints are headless (`main.rs`); the confirmation prompt goes to stderr so
stdout stays a clean per-module stream. Anything printed while tasks may be
running goes through `main::emit` / `main::warn`, which ignore a failed
write: `println!` panics when the terminal is gone, and a panic there
SIGKILLs the children a hangup was supposed to interrupt.

## Modules and visibility

Single crate. `main.rs` declares the modules and holds the clap surface and
the headless driver; `app.rs` is the UI-agnostic state machine (`App`,
`RunSession`, `StateExplorer`, `Modal`); `engine.rs` / `runner.rs` /
`task.rs` / `plan_cache.rs` are the execution layer both front ends share;
`output_search.rs` is the `App` side of searching the output pane;
`signals.rs` turns SIGINT/SIGTERM/SIGHUP into values both front ends poll;
`control.rs` answers `rug ctl` from the event loop, `control_socket.rs` is the
socket under it (both ends) and `ctl.rs` the client command;
`skill.rs` holds the guide that teaches agents to use it, and installs the
pointer to it;
`ui/mod.rs` owns terminal setup, the event loop, `draw` dispatch and every
overlay, with `ui/select.rs` and `ui/run.rs` as the two screens (each exports
`render` + `handle_key`) and `ui/input.rs` reading the terminal on its own
thread. A new `ui/` module gets a `pub mod` line at the top
of `ui/mod.rs` and nothing else.

Visibility is **`pub` by default**: ~220 `pub fn` against 5 `pub(crate) fn`
(`state::resolve_state_path`, `ui::output::parse_ansi` / `cell_width` / `slice_spans`,
`ui::theme::lift_color`). `App` fields are `pub` and read directly by `ui/`;
mutation goes through `App` methods, and render passes write back only
geometry (`ViewportHeights`, `OutputLayout`). `app.rs` groups its impl under
`// ── Section ──` dividers; put a new method under the right one.

Anything that spawns, signals, or seeks an fd is `#[cfg(unix)]` /
`#[cfg(target_os = "linux")]` with the fallback beside it
(`plan_cache::anonymous_fd`). The handful of `unsafe` blocks are all `libc`
calls; the pre-exec one in `runner::spawn_task` carries a `// SAFETY:`. Match
that.

## Dependencies

Thirteen crates in the single `Cargo.toml`, caret versions except
`unicode-width = "=0.2.0"` (it must match ratatui's). `arboard` is built
without its default image support; rug only copies text. `Cargo.lock` is committed
(it's a binary). No `rust-version`; the tree uses `Option::is_none_or` and
`c"…"` literals, so it needs a recent stable.

Adding a dependency is a real decision — the last dependency commit removed
one (`52978f3`). No logging crate, no `thiserror`; `tokio` with `full`.

## Comments and docs

Module-level `//!` headers explain what the module is for and any non-obvious
model — `engine.rs` and most of `ui/`. Struct fields are documented one by
one, and the doc states the invariant, not the type: `/// Invariant: screen ==
Run ⇒ session.is_some()` (`App::session`), `/// path is the source of truth;
module_idx is a cache` (`SessionModule`).

The tree has a strong habit of recording *why a thing is the way it is*: the
anonymous-fd design (`PlanHandle`), the fork/CLOEXEC dance
(`runner::spawn_task`), the config-walk ceiling (`find_config_file_in`), the
cursor-row lift (`lift_color`), the accepted trade-offs of moving
headless onto the engine (`run_headless`). Tests carry a `///` naming the
invariant they encode (the `plan_cache.rs` and `engine.rs` tests). A
comment that would be obvious from the code is noise; a comment recording a
constraint someone would otherwise undo is the point.

Keep `README.md` in sync with user-visible behaviour — commands, flags, key
bindings, config fields, install, platforms — and nothing internal
(`CLAUDE.md`, `AGENTS.md`). A change to `rug ctl` usually needs the agents'
guide (`skill::GUIDE`) changed too; a test checks that the commands in it exist,
not that what it says about them is true. Keep `CONTEXT.md` in sync when a term or an
architectural constraint changes. Recent commits use conventional prefixes
(`fix:`, `chore:`, `docs:`); release notes are generated from them, so write
for a changelog reader.

## Fixtures and demos

`fixtures/` is a null-provider module tree, so `rug --dir fixtures` needs no
credentials. Only the `.terraform.lock.hcl` files are committed; `.terraform/`
is gitignored, so a fresh clone runs `rug --dir fixtures init --all` once. Local state lands in
`fixtures/.state/` (gitignored); `apps-api.tfstate.lock.info` there is a
deliberate fake lock for `U`, and `fixtures/reset.sh` regenerates it after any
cleanup. `services/big-state` and `remote-state/demo` stay out of any plan
fan-out (`tapes/README.md`). Run `fixtures/reset.sh --keep-init` before
recording or verifying.

README GIFs are recorded, not drawn: `tapes/*.tape` → `docs/demo-*.gif` via
`scripts/record-demos.sh`, which gives each mutating tape a fresh copy of the fixtures and
warns above 2 MB. Change a key binding or a screen layout, re-record the tapes
that show it.
