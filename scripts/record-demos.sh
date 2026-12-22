#!/usr/bin/env bash
#
# record-demos.sh — re-record every demo from the tapes in tapes/: a GIF in
# docs/ for the README and an MP4 in target/demos/ for the docs site.
#
# Prerequisites: vhs (brew install vhs), a terraform/tofu binary on PATH,
# and docker NOT required (the tapes avoid the MinIO-backed fixture).
# demo-ctl and demo-agent also need tmux (brew install tmux), and demo-agent
# needs claude, signed in: it records a real Claude Code session, which uses
# your plan and comes out a little different each time. Watch it before you
# commit it.
#
# Tapes run against a copy of fixtures/ staged at /tmp/acme/infra, so the
# path rug shows on screen is a neutral one rather than this checkout's.
# Read-only tapes share one copy; the ones that touch state (apply, cancel)
# each get a fresh copy, so every take starts from the committed baseline.
#
# Pass tape names to record only those: record-demos.sh demo-hero demo-run

set -euo pipefail
cd "$(dirname "$0")/.."

command -v vhs >/dev/null 2>&1 || {
  echo "error: vhs not found — install it with: brew install vhs" >&2
  exit 1
}

READ_ONLY=(demo-headless demo-select demo-explorer)
MUTATING=(demo-hero demo-run demo-cached-plan demo-targeted demo-ctl demo-agent)

# Where the tapes `cd` to. Hardcoded in every tape; keep them in step.
DEMO_ROOT=/tmp/acme/infra

# Is this tape wanted? Every tape is, when no names were given.
wanted() {
  [ "${#ONLY[@]}" -eq 0 ] && return 0
  local t
  for t in "${ONLY[@]}"; do [ "$t" = "$1" ] && return 0; done
  return 1
}
ONLY=("$@")

need() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "error: $2 needs $1, which was not found" >&2
    exit 1
  }
}
if wanted demo-ctl; then need tmux demo-ctl; fi
if wanted demo-agent; then need tmux demo-agent; need claude demo-agent; fi

# Copy fixtures/ to DEMO_ROOT, replacing what is there. `cp -c` clones on
# APFS, so the provider binaries under .terraform/ cost no space or time.
stage() {
  rm -rf "$DEMO_ROOT"
  mkdir -p "$(dirname "$DEMO_ROOT")"
  cp -Rc fixtures "$DEMO_ROOT" 2>/dev/null || cp -R fixtures "$DEMO_ROOT"
}

echo "==> building release binary"
cargo build --release

echo "==> resetting fixtures"
./fixtures/reset.sh --keep-init

echo "==> initialising fixture modules"
# big-state and remote-state/demo fail here by design (no module sources /
# no MinIO); every other module must init cleanly.
./target/release/rug --dir fixtures/ init --all >/dev/null 2>&1 || true

mkdir -p target/demos

stage
for tape in "${READ_ONLY[@]}"; do
  wanted "$tape" || continue
  echo "==> recording $tape"
  vhs "tapes/$tape.tape"
done

for tape in "${MUTATING[@]}"; do
  wanted "$tape" || continue
  echo "==> recording $tape"
  stage
  vhs "tapes/$tape.tape"
done
tmux -L rug-demo kill-server 2>/dev/null || true
# bin and home are what tapes/agent-stage.sh puts beside the tree.
rm -rf "$DEMO_ROOT" /tmp/acme/bin /tmp/acme/home

echo "==> GIF sizes"
status=0
for gif in docs/demo-*.gif; do
  size=$(stat -f%z "$gif" 2>/dev/null || stat -c%s "$gif")
  awk -v f="$gif" -v s="$size" 'BEGIN { printf "  %-28s %.2f MB\n", f, s / 1048576 }'
  if [ "$size" -gt 2097152 ]; then
    echo "  WARNING: $gif exceeds 2 MB" >&2
    status=1
  fi
done
exit "$status"
