# Coding standards

What this repo actually does. These are descriptive — they were extracted from
the tree, not aspirational. A change that departs from one should say why.

`/code-review`'s Standards axis reviews against this file.

## Gates

Nothing lands red. There is no CI; the gate is `scripts/release.sh`, which
runs these before it will build anything (`scripts/release.sh:141-143`):

```
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Clippy is zero-warning, not warning-tolerant: every `#[allow(...)]` in the
tree carries its reason beside it (`runner.rs:18`, `engine.rs:51-55`,
`ui/output_layout.rs:83`, `app.rs:1466-1473`). `cargo fmt` output is
authoritative. `--skip-checks` is a recovery flag, not a workflow.

## Testing

**All tests are inline**, in a `mod tests` at the bottom of the file they
test — 14 files, ~150 `#[test]` plus 9 `#[tokio::test]`, no `tests/`
directory. Don't add a `tests/` file for something that could be a `mod tests`.

**Seams are pure functions with the environment passed in.** `config.rs`
splits `find_config_file` / `detect_binary` into a thin wrapper plus a
"testable core" (`find_config_file_in`, `detect_binary_impl`,
`config.rs:76-84`, `123-125`) that takes `$HOME`, the env override, or a PATH
predicate as a parameter. Tests never set env vars or `chdir`; the only
`current_dir()` in the tree is the config fallback (`config.rs:44`).
Filesystem tests build a `tempfile::tempdir()` (25 sites) and pass it in.

**Engine and app tests spawn real processes.** `TaskEngine::new("echo", 1)` /
`"false"` stand in for terraform (`engine.rs:382`, `465`, `app.rs:2608`); the
tests are `#[cfg(unix)]` and every drain sits under a 10s
`tokio::time::timeout` so a stuck engine fails instead of hanging.

**The render path is tested through `TestBackend`.** `ui/mod.rs` tests draw
the real `draw()` into `ratatui::backend::TestBackend` (`draw_at`,
`draw_buffer`, `render_to_string`, `ui/mod.rs:2192-2230`) and assert on
symbols or cell styles. `SIZES` (`ui/mod.rs:2117`) spans every width/height
tier plus the 40×10 floor; each screen has a `*_renders_at_all_sizes` test and
a cursor-row legibility test built on the `lift_color(fg) == fg` invariant
(`ui/theme.rs:35-42`). A new screen or overlay gets both.

Mouse behaviour is driven by calling `handle_mouse` with synthesized events.
**Key handlers are not driven from tests** — nothing calls `handle_key_event`
or a screen's `handle_key`; tests construct state (`demo_app`, `make_session`,
`attach_output`) and call `App` methods. Keys are covered end-to-end by the
`/verify` skill instead: build, drive the binary in a pty against `fixtures/`,
snapshot the `pyte` screen (`.claude/skills/verify/SKILL.md` has the DA1-reply
and SGR-mouse gotchas). Say in the PR which of the two covered a change.

`copy_to_clipboard` is a no-op under `cfg(test)` (`ui/clipboard.rs:87-96`) so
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
  that names its path (`config.rs:62-66`). Headless exits `1` via `main`'s
  `Result`, never `process::exit` (`main.rs:248-266`).
- **Failure is data inside the TUI.** There is no statusline or message
  field. A failed read is a variant the draw pass renders:
  `StateContent::Error(String)` (`state.rs:113`, drawn at `ui/mod.rs:1407`),
  `OpResult` entries of `(address, success)`, a spawn failure becomes the
  output line `error: failed to spawn: {e}` plus `TaskStatus::Failed`
  (`runner.rs:83-92`). Messages are lowercase and say what failed.
- **Degrade on best-effort paths.** `PlanHandle::anonymous()` failing yields
  an uncached plan, not no plan (`app.rs:1375-1379`); clipboard writes are
  `let _ =`; a failed `refresh_modules` keeps the old list (`app.rs:677`);
  channel sends are `let _ = tx.send(..)` (19 sites) — a gone receiver is not
  an error.

Don't `println!`/`eprintln!` from the TUI — the terminal is in raw mode. The
only prints are headless (`main.rs`); the confirmation prompt goes to stderr so
stdout stays a clean per-module stream.

## Modules and visibility

Single crate. `main.rs` declares the modules and holds the clap surface and
the headless driver; `app.rs` is the UI-agnostic state machine (`App`,
`RunSession`, `StateExplorer`, `Modal`); `engine.rs` / `runner.rs` /
`task.rs` / `plan_cache.rs` are the execution layer both front ends share;
`ui/mod.rs` owns terminal setup, the event loop, `draw` dispatch and every
overlay, with `ui/select.rs` and `ui/run.rs` as the two screens (each exports
`render` + `handle_key`). A new `ui/` module gets a `pub mod` line at the top
of `ui/mod.rs` and nothing else.

Visibility is **`pub` by default**: 184 `pub fn` against 4 `pub(crate) fn`
(`state::resolve_state_path`, `ui::output::parse_ansi` / `slice_spans`,
`ui::theme::lift_color`). `App` fields are `pub` and read directly by `ui/`;
mutation goes through `App` methods, and render passes write back only
geometry (`ViewportHeights`, `OutputLayout`). `app.rs` groups its impl under
`// ── Section ──` dividers (13); put a new method under the right one.

Anything that spawns, signals, or seeks an fd is `#[cfg(unix)]` /
`#[cfg(target_os = "linux")]` with the fallback beside it
(`plan_cache.rs:57-75`). Nine `unsafe` blocks, all `libc` calls; the pre-exec
one carries a `// SAFETY:` (`runner.rs:68-70`). Match that.

## Dependencies

Thirteen crates in the single `Cargo.toml`, caret versions except
`unicode-width = "=0.2.0"` and `arboard = "3.6.1"`. `Cargo.lock` is committed
(it's a binary). No `rust-version`; the tree uses `Option::is_none_or` and
`c"…"` literals, so it needs a recent stable.

Adding a dependency is a real decision — the last dependency commit removed
one (`52978f3`). No logging crate, no `thiserror`; `tokio` with `full`.

## Comments and docs

Module-level `//!` headers explain what the module is for and any non-obvious
model — `engine.rs` and most of `ui/`. Struct fields are documented one by
one, and the doc states the invariant, not the type: `/// Invariant: screen ==
Run ⇒ session.is_some()` (`app.rs:551`), `/// path is the source of truth;
module_idx is a cache` (`app.rs:22-23`).

The tree has a strong habit of recording *why a thing is the way it is*: the
anonymous-fd design (`plan_cache.rs:9-18`), the fork/CLOEXEC dance
(`runner.rs:58-63`), the config-walk ceiling (`config.rs:76-84`), the
cursor-row lift (`ui/theme.rs:35-41`), the accepted trade-offs of moving
headless onto the engine (`main.rs:248-266`). Tests carry a `///` naming the
invariant they encode (`plan_cache.rs:216-218`, `engine.rs:372-375`). A
comment that would be obvious from the code is noise; a comment recording a
constraint someone would otherwise undo is the point.

Keep `README.md` in sync with user-visible behaviour — commands, flags, key
bindings, config fields, install, platforms — and nothing internal
(`CLAUDE.md`, `AGENTS.md`). Keep `CONTEXT.md` in sync when a term or an
architectural constraint changes. Recent commits use conventional prefixes
(`fix:`, `chore:`, `docs:`); release notes are generated from them, so write
for a changelog reader.

## Fixtures and demos

`fixtures/` is a null-provider module tree with `.terraform/` committed, so
`rug --dir fixtures` needs no credentials. Local state lands in
`fixtures/.state/` (gitignored); `apps-api.tfstate.lock.info` there is a
deliberate fake lock for `U`, and `fixtures/reset.sh` regenerates it after any
cleanup. `services/big-state` and `remote-state/demo` stay out of any plan
fan-out (`tapes/README.md`). Run `fixtures/reset.sh --keep-init` before
recording or verifying.

README GIFs are recorded, not drawn: `tapes/*.tape` → `docs/demo-*.gif` via
`scripts/record-demos.sh`, which resets fixtures between mutating tapes and
warns above 2 MB. Change a key binding or a screen layout, re-record the tapes
that show it.
