# rug test fixtures

A realistic nested terraform structure for testing `rug` locally.
Uses the `null` provider — no cloud credentials required.

## Structure

```
fixtures/
├── apps/
│   ├── api/              root  (fake lock file, for testing force-unlock)
│   └── web/              root
├── data/
│   ├── lake/             root
│   └── warehouse/        root
├── infra/
│   ├── vpc/              root
│   ├── eks/              root
│   └── modules/
│       ├── networking/       library (hidden by default)
│       └── deployable-db/    root — has a backend block despite its path
├── legacy/
│   └── monolith/         root with no backend block (state on disk)
├── platform/             root, with root modules nested beneath it
│   ├── deep-tree/        3-level child modules + a for_each key with a dot;
│   │                     exercises explorer grouping and module targeting
│   ├── dns/
│   └── networking/subnets/private/   a root module at every level
├── services/
│   ├── all-operations/   one of every change type in the plan summary
│   ├── api-gateway/      root with no backend block (lock file + state)
│   ├── big-state/        hand-written 48-resource state for the explorer;
│   │                     never init/plan it (no module sources)
│   ├── slow-plan/        plan takes ~10s  (external data source)
│   ├── slow-plan-2/      plan takes ~40s  (3 external checks + 4 resources)
│   ├── slow-deploy/      apply takes ~15s
│   └── verbose-deploy/
├── shared/modules/       library modules (compute, iam)
├── templates/            library modules (service, datastore)
└── remote-state/
    ├── docker-compose.yml   MinIO S3-compatible server
    └── demo/                S3 remote state + locking + slow plan (~30s)
```

`rug --dir fixtures/ list` shows 22 root modules; add `--show-library` for the
library ones.

State files for local-backend modules are written to `fixtures/.state/`.

## Running

```bash
# List discovered modules
cargo run -- --dir fixtures/ list

# TUI mode
cargo run -- --dir fixtures/

# Headless plan across all modules
cargo run -- --dir fixtures/ plan --all

# Headless plan with filter
cargo run -- --dir fixtures/ plan --filter vpc

# Show library modules too
cargo run -- --dir fixtures/ --show-library list
```

## Initialising

Only the `.terraform.lock.hcl` files are committed; `.terraform/` is
gitignored. On a fresh clone, initialise everything once:

```bash
cargo run -- --dir fixtures/ init --all
```

`services/big-state` and `remote-state/demo` fail that init by design (no
module sources / needs MinIO); every other module must init cleanly.

## Resetting

Running against the fixtures changes their state. Put them back with:

```bash
fixtures/reset.sh --keep-init   # restore tracked files, clear .state/, keep .terraform/
fixtures/reset.sh               # full reset; modules need re-init afterwards
```

## Remote state via MinIO

`fixtures/remote-state/` contains a MinIO S3-compatible server and a demo
module that uses it as a Terraform S3 backend. No AWS account needed.

State locking uses OpenTofu 1.7+ native S3 locking (`use_lockfile = true`),
which writes a `.tflock` object to the bucket — no DynamoDB required.

### Setup

```bash
# 1. Start MinIO (creates the rug-fixtures bucket automatically)
cd fixtures/remote-state
docker compose up -d

# 2. Initialise the module
cd demo
tofu init -reconfigure

# 3. Run from rug
cargo run -- --dir fixtures/remote-state/
```

MinIO web console: http://localhost:9001 (minioadmin / minioadmin)

### Testing lock cancellation

The demo module has a ~30s slow plan (`data "external" "config_check"`).
To produce a stale lock:

1. In rug, select `remote-state/demo` and press `p` to start a plan
2. While the plan is running, press `C` and confirm. The first cancel sends
   an interrupt, so tofu shuts down and releases the lock
3. To leave a stale lock instead, cancel a second time while the task shows
   as cancelling: that kills the process and `terraform.tfstate.tflock`
   stays behind in MinIO
4. The next plan fails with "Error acquiring the state lock" and prints the
   lock ID in the output pane
5. Press `U` to force-unlock: rug reads the lock ID from that output

### Teardown

```bash
cd fixtures/remote-state
docker compose down          # stop containers, keep state volume
docker compose down -v       # stop containers and delete state volume
```

## Locked state fixture

`fixtures/reset.sh` creates a fake lock for `apps/api` at
`fixtures/.state/apps-api.tfstate.lock.info` for testing the `U` (force-unlock) keybinding. The lock ID is
`deadbeef-1234-5678-abcd-000000000000` held by `ian@devbox`.
