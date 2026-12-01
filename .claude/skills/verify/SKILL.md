---
name: verify
description: Build and drive rug's TUI end-to-end in a pty to verify changes at the real surface.
---

# Verifying rug

rug is a ratatui/crossterm TUI. Verify changes by driving the real binary in a
pty and snapshotting the emulated screen — not by running `cargo test`.

## Build & launch

```bash
cargo build                      # debug binary is fine
./target/debug/rug --dir fixtures   # fixtures/ needs no cloud creds (null provider; uses `tofu`)
```

No tmux on this machine. Use a Python pty harness with `pyte` (pip3 install
--user pyte) to emulate the screen: fork `rug --dir fixtures` under `pty.fork()`,
set winsize via TIOCSWINSZ, feed master output to `pyte.ByteStream`, snapshot
`screen.display`. A working harness from a past session:
`drive_rug.py` pattern — spawn, pump output, send bytes, snapshot per step.

## Gotchas

- **Kitty-probe reply**: at startup rug calls `supports_keyboard_enhancement()`,
  which writes `CSI ? u` + DA1 (`CSI c`) and waits. The harness must reply to
  DA1 (e.g. `\x1b[?6c`) or startup stalls on the probe timeout.
- **Mouse**: rug enables SGR mouse capture; synthesize clicks/drags by writing
  raw sequences to the pty: press `\x1b[<0;X;YM`, drag `\x1b[<32;X;YM`,
  release `\x1b[<0;X;Ym` (1-based coords).
- **Fullscreen output is bordered**: every row starts/ends with `│`, so when
  hunting for a content row to click, strip `│╵┌┐└┘─` before measuring —
  otherwise you'll target an empty bordered row and the click misses content.
- **Enter on Select only opens the run session** (module idle); press `p` to
  actually plan and produce output. `infra/vpc` errors fast (~2s) which is fine —
  error text is still clickable output. Filter first: `/` `vpc` `Enter`.
- `Tab` jumps from Select back into the running session.

## Flows worth driving

- Select → filter → Enter (run session) → `p` (plan output appears)
- Output pane: click, drag-select (auto-copies on release), Esc semantics
  (Esc clears an active selection first, then backs out / exits fullscreen)
- Fullscreen: Enter on the board → bordered viewer; same selection/Esc rules
- Quit paths: `q` from Select, Ctrl-C, quit modal when tasks are running
  (`q` asks, `q` again interrupts and waits, a third `q` kills)
- Signals: `kill -TERM`/`-INT` the rug pid, or close the pty master for a real
  hangup (SIGHUP). rug must interrupt its tasks, restore the terminal (check
  for `ESC[?1049l` and cooked termios on the pty) and exit `128 + signal`

## Shutdown gotchas

- **Real terraform stops too fast to watch.** To see rug wait, or escalate,
  point `TF_BINARY` at a shell script that traps SIGINT: one that sleeps a
  few seconds in the trap before exiting (slow shutdown), one with
  `trap '' INT` (ignores the interrupt, so only the kill ends it). Have it
  append to a log file — after a hangup that is the only output you can read.
- **Headless Ctrl-C needs a pty.** Write `\x03` to the pty master so the tty
  itself raises SIGINT; `kill -INT` skips the foreground-group delivery that
  the double-interrupt hazard is about. Real tofu prints `Two interrupts
  received` if it ever gets a second one.
- **Check for leftovers by process group.** Each task's child leads its own
  session, so list `ps -o pid,pgid,command` rows whose pgid is one of rug's
  child pids, before and after. Other worktrees run `tofu` on this machine
  too: never `pkill tofu`.
- **A hung-up terminal is where crossterm spins.** After closing the pty,
  check rug's `%cpu` stays near zero while it waits for its tasks.
