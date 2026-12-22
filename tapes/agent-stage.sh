#!/usr/bin/env bash
#
# agent-stage.sh — open the tmux that the agent tapes record.
#
# Usage: tapes/agent-stage.sh claude   a real Claude Code session, alone
#        tapes/agent-stage.sh shell    a shell, with rug open beside it
#
# Everything runs in a clean environment: this checkout's rug from a neutral
# path, and none of the variables that would tell an agent it is inside
# another agent or another multiplexer. The tmux is a private one, so the
# recording never touches a tmux you have open.

set -euo pipefail
cd "$(dirname "$0")/.."

ROOT=/tmp/acme/infra
SOCKET=rug-demo
CONF=$PWD/tapes/agent.tmux.conf

mkdir -p /tmp/acme/bin
cp -f target/release/rug /tmp/acme/bin/rug

# The recorded tree may carry a backend cache from another path. Drop only that:
# without the providers beside it, init would download them again.
for m in platform/networking platform/networking/subnets platform/networking/subnets/private platform/dns; do
  rm -f "$ROOT/$m/.terraform/terraform.tfstate"
done
/tmp/acme/bin/rug --dir "$ROOT/platform" init --all >/dev/null 2>&1 || true

mux() {
  env -i HOME="$HOME" USER="$USER" SHELL=/bin/bash LANG=en_US.UTF-8 \
    TERM=xterm-256color COLORTERM=truecolor IS_DEMO=1 \
    PATH="/tmp/acme/bin:$PATH" tmux -L "$SOCKET" -f "$CONF" "$@"
}

# Claude Code's banner names the subscription it is signed in with. Blank that
# on the pane's screen while the tape is still hidden.
hide_plan_name() {
  local line row col
  for _ in $(seq 1 100); do
    sleep 0.2
    line=$(mux capture-pane -p -t 0 2>/dev/null | grep -n -m1 'effort · ') || continue
    row=${line%%:*} line=${line#*:}
    col=${line%% · *}
    printf '\0337\033[%d;%dH\033[K\0338' "$row" $((${#col} + 1)) >"$(mux display-message -p -t 0 '#{pane_tty}')"
    return
  done
}

tmux -L "$SOCKET" kill-server 2>/dev/null || true
cd "$ROOT"

case "$1" in
  claude)
    # The skill as `rug skill install` writes it, but in the project, and only
    # the project's settings: no personal hooks, skills or MCP servers.
    HOME=/tmp/acme/home CLAUDE_CONFIG_DIR= /tmp/acme/bin/rug skill install >/dev/null
    mkdir -p .claude/skills
    cp -R /tmp/acme/home/.agents/skills/rug .claude/skills/
    hide_plan_name &
    mux new-session "claude --setting-sources project --strict-mcp-config --effort low"
    ;;
  shell)
    mux new-session -d -x 132 -y 38 "/bin/bash --norc --noprofile"
    mux split-window -h -d -c "$ROOT" rug
    mux attach
    ;;
esac
