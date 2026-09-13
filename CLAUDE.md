When making changes that affect user-visible behaviour (commands, flags, key bindings, config fields, install process, or supported platforms), update README.md to reflect the change. Don't document internal implementation details in the README; keep it focused on what a user needs to install, configure, and operate the tool.

Repo conventions and the release process are documented in AGENTS.md (with full release mechanics in scripts/README.md). Project vocabulary and constraints live in CONTEXT.md; coding standards that `/code-review` checks against live in docs/agents/standards.md.

## Agent skills

### Issue tracker

Issues live as GitHub issues on `terrabyteian/rug`, driven by the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

The five canonical triage roles, used verbatim as label strings. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: `CONTEXT.md` and `docs/adr/` at the repo root, both created lazily. See `docs/agents/domain.md`.
