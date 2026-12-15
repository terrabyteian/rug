# Demo tapes

[VHS](https://github.com/charmbracelet/vhs) scripts that record the demos.
Each `demo-*.tape` renders two files: `docs/demo-*.gif`, embedded in the main
README, and `target/demos/demo-*.mp4`, used by the docs site (not committed
here).

## Re-recording

```bash
brew install vhs        # one-time
bash scripts/record-demos.sh              # every tape
bash scripts/record-demos.sh demo-hero    # only the named tapes
```

If your shell sets `NO_COLOR`, run `env -u NO_COLOR bash scripts/record-demos.sh`
so the recordings include the TUI colours and task highlights.

The script builds the release binary, initialises `fixtures/`, and records
each tape against a copy of the fixtures staged at `/tmp/acme/infra`, so the
path rug shows on screen is a neutral one. Read-only tapes share one copy;
each state-mutating tape gets a fresh one. It prints the resulting GIF sizes,
warning above 2 MB.

Tapes assume vhs is run from the repo root (they alias `rug` to
`./target/release/rug`) and that the staged copy exists, so record through the
script rather than calling `vhs` directly.

After re-recording, update the docs site: in a checkout of
`terrabyteian/terrabyteian.github.io`, run `scripts/sync-rug-demos.sh
<path-to-this-repo>` and commit the result.

## Conventions

- Shared settings: Dracula theme, FontSize 20, Padding 24, 1540×830 px
  (112×31 cells — keeps the TUI in its richest layout tier: all board columns
  plus the `P:{age}` badge need ≥110 columns, ≥30 rows). The large font is
  what keeps the text readable once a page scales the recording down.
- Every recording opens on the screen it is about: launching rug happens
  inside `Hide`. The headless tape is the exception, since typing the command
  is the demo.
- `Hide`/`Show` wraps setup that shouldn't appear in the GIF (the `rug`
  alias, cursor positioning, waiting out slow stretches).
- Completion is detected with `Wait+Screen /regex/` rather than fixed sleeps
  wherever possible. Note the Run-screen header counts *modules*, not tasks —
  a second task on the same module never bumps `✓N`, so wait on output text
  (e.g. `/Apply complete/`) instead.
- `services/big-state` must never run init/plan (state is hand-crafted, no
  module sources); `remote-state/demo` needs MinIO. Keep both out of any
  plan fan-out — the hero tape unmarks them off-camera.
