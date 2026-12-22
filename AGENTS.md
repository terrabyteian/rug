# Agent notes for rug

rug is a terraform/tofu multiplexer: single-crate Rust binary (`rug`), TUI +
headless CLI. Default branch is **master** (not main).

- `CONTEXT.md` (repo root) holds the project's vocabulary, its architectural
  commitments, and its deliberate non-goals. Read it before proposing a
  design; update it when a term or constraint actually changes. It is not a
  work log — what shipped when lives in git history.
- `docs/agents/standards.md` documents this repo's coding standards — test
  placement, error layering, visibility defaults, dependency policy.
  `/code-review` reviews against it.
- When changing user-visible behavior (commands, flags, key bindings, config
  fields, install process, supported platforms), update `README.md` — user
  docs only, no internal implementation details there.
- The docs site at <https://terrabyteian.github.io/rug/> is built from the
  `terrabyteian/terrabyteian.github.io` repo (`docs/rug/`). It covers the
  same ground as the README in more depth, plus a changelog. A change that
  touches the README usually needs the matching page there updated too, and
  every release needs an entry in `docs/rug/changelog.md`. The version the
  site shows comes from the newest entry there.
- `scripts/record-demos.sh` records the demos from `tapes/`. When one changes,
  copy it to the site with its `scripts/sync-rug-demos.sh`.

## Release process

To take a change all the way from the working tree to a release, the docs site
and the local install, the user calls `/release` (`.claude/skills/release/`).

`scripts/release.sh X.Y.Z` is the whole process; full mechanics are in
`scripts/README.md`. Never release by hand. The `Release` workflow
(`gh workflow run release.yml -f version=X.Y.Z`) runs the same script on a
GitHub macOS runner; prefer it, and use a local run as the fallback. From a clean, up-to-date
`master` checkout it bumps `Cargo.toml`/`Cargo.lock`, runs
fmt/clippy/test, builds darwin-arm64 natively and both Linux targets via
`cargo zigbuild`, packages `dist/*.tar.gz` plus `dist/SHA256SUMS`, and only
then commits the bump (`chore: bump version to X.Y.Z`), creates the annotated
tag `vX.Y.Z`, pushes branch + tag, and creates the GitHub release with
`--generate-notes` and the three archives plus `SHA256SUMS` attached. Release notes are generated from commit messages,
so write them for a changelog reader.

- `--dry-run [X.Y.Z]`: checks + build + package only; a bump is reverted on
  exit.
- `--assets-only vX.Y.Z`: rebuild and re-upload archives and `SHA256SUMS`
  to an existing release (recovery path for wrong/missing assets).
- `--tap-only vX.Y.Z`: regenerate and push the Homebrew formula
  (`terrabyteian/homebrew-tap`, `Formula/rug.rb`) for an existing release.
  A normal release and `--assets-only` already do this as their last step;
  never edit the formula by hand.
- `--skip-checks`: bypass fmt/clippy/test.

Archive names are load-bearing: `install.sh` reconstructs
`rug-<tag>-<os>-<arch>.tar.gz` (`darwin-arm64`, `linux-x86_64`,
`linux-arm64`) to build its download URL, and verifies it against the
release's `SHA256SUMS` (warning, not failing, on older releases that have
none).

### Toolchain (host: darwin-arm64)

- `zig` (homebrew) + `cargo-zigbuild` do the Linux cross-builds; requires
  rustup targets `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu`,
  `aarch64-unknown-linux-gnu`. No cross/Docker on this machine — do not
  reintroduce them.
- `cargo-zigbuild` lives in `~/.cargo/bin`, which non-interactive shells may
  not have on PATH; the script exports it itself.
