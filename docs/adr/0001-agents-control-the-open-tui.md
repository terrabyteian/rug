# 1. Agents control the open TUI, and only a key approves

Accepted, December 2026.

## Context

People want to tell a coding agent "plan the networking modules, then apply the
first one". The agent has a shell. rug has a TUI, which an agent can't use well,
and headless mode, which leaves the user watching nothing and keeps no plan to
apply later.

Two things had to be decided: what an agent talks to, and what stops it from
changing infrastructure on its own.

## Decision

**The running TUI listens on a Unix socket, and `rug ctl` is its client.** There
is no daemon. The user and the agent share one visible session: the same board,
engine and plan cache. Closing rug ends it.

**Only a key pressed in the TUI approves a request.** Apply, destroy,
`init -upgrade` and force-unlock, when they come from `rug ctl`, wait until the
user opens the request and presses `y`. No flag, config field or command answers
for them.

## Why a socket in the TUI and not a daemon

- **Plans never touch disk.** They live in file descriptors of one process
  (`plan_cache::PlanHandle`). A daemon would have to own them, and would keep
  plans, and the secrets in them, alive after the user thinks rug is closed.
- **Someone is watching.** Work that an agent starts shows up where the user is
  looking. With a daemon it could run with no window open, and approval would
  need a second way to reach the user.
- **Leaving stays simple.** Quitting rug interrupts its tasks and waits for them
  to release their locks. With a daemon, closing the window and stopping the work
  become two different things.
- **`App` keeps one owner.** The event loop answers `rug ctl` between keys, so
  there are no locks and no second front end to keep in step.

Other ways in were rejected too. Sending keys to the terminal and reading the
screen depends on layout and on what the user is doing at that moment. An MCP
server would only suit agents that speak MCP, while any agent can run a command;
it could still be added on top of the same protocol.

## Why only a key approves

- **The confirm dialog is where the plan is reviewed.** It names the exact plan,
  and `y` runs that plan or nothing. An answer given somewhere else would skip
  that.
- **A bypass would be used.** If a flag could approve, agents would learn to pass
  it, and a request would mean nothing.
- **An agent's word is not consent.** It may have misread the user, or followed
  text in a task's output.

This is a guardrail, not a security boundary. An agent with a shell can run
`tofu apply` itself, or type into the user's terminal through a multiplexer. What
it gives is that an agent using rug as intended can't change infrastructure
without the user. The guide (`rug skill show`) tells agents not to go around it.

## Consequences

- With no TUI open, `rug ctl` can do nothing. An agent has to open one where the
  user can see it, or fall back to headless `rug plan`.
- Closing rug drops cached plans and ends open requests.
- Unattended applies are out of scope for `rug ctl`. That is what headless
  `rug apply -y` is for, in CI, where someone chose it.
- An agent in a sandbox needs permission to connect to the socket.
- A way to approve without a key, or a session that outlives the TUI, would
  replace this decision, not extend it.
