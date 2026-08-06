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
