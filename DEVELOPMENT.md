# Developing Ratatoskr GitHub

> Status: Active  
> Last reviewed: 2026-12-23

The service foundation and repository domain API are implemented. The real process binds loopback operator and Edge-authenticated domain listeners, stores replacement PATs encrypted, serves read-only repository previews, and executes confirmed `metadata`/`track`/`star` actions with durable exact replay and truthful component outcomes. Snapshot, list, mode, mutation, watch, analysis-request, and desired-policy behavior remains as documented in the repository specs. A `track` action registers a metadata-delta watch and queues the first analysis request; a periodic observer re-evaluates watched repositories. The fleet bus relay, the observer and the result consumers run when a broker is configured; live consumption of the sync command is not implemented.

### Local process configuration

The defaults bind operator routes to `127.0.0.1:9095`, domain routes to
`127.0.0.1:8092`, the development PostgreSQL to `127.0.0.1:5435`, and the provider to
`https://api.github.com`. Deployment may override them with (the database line below is the development database; the deployed one is `ratatoskr` on port 5432, see `deploy/systemd/github.conf.example`):

```bash
RATATOSKR__ADMIN__LISTEN_ADDRESS=127.0.0.1:9095
RATATOSKR__API__LISTEN_ADDRESS=127.0.0.1:8092
RATATOSKR__STORAGE__DATABASE_URL=postgres://github:github@127.0.0.1:5435/github
RATATOSKR__PROVIDER__BASE_URL=https://api.github.com
RATATOSKR__PROVIDER__TIMEOUT_MS=30000
RATATOSKR__CREDENTIALS__ENCRYPTION_KEY_HEX=<64 lowercase or uppercase hex characters>
RATATOSKR__CREDENTIALS__KEY_VERSION=<non-secret key label>
```

The fleet bus is configured separately and is optional for a local process:

```bash
RATATOSKR__BUS__URL=nats://127.0.0.1:4222
RATATOSKR__BUS__NKEY_SEED_PATH=/etc/ratatoskr/github.nkey
RATATOSKR__INTERNAL__READER_SERVICE_SECRET=<shared bearer secret for the README byte route>
```

`RATATOSKR__WATCH__OBSERVE_INTERVAL_SECONDS` (default 3600, `0` disables the observer) and `RATATOSKR__WATCH__BATCH` (default 10) drive the periodic observer. `deploy/systemd/github.conf.example` carries every setting a deployment needs; `services/catalog/tests/deployment_profile.rs` loads it, so it cannot drift.

Both listeners must remain distinct loopback sockets. Provider HTTP is accepted
only for a numeric loopback origin in synthetic tests. The server and the `connect-pat`
and `reconnect-pat` commands all reach the provider through `RATATOSKR__PROVIDER__BASE_URL`. The database URL and
encryption key are secrets and must come from the deployment secret store, not
arguments or logs.

## Toolchain and gate

`rust-toolchain.toml` pins Rust 1.100.1. Every command uses the committed lock file.

### Rust - the CI gate

```bash
cargo fetch --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --locked
cargo test --workspace --locked
cargo test --workspace --locked --doc
cargo build --workspace --locked --release
```

`cargo deny --locked check` runs in its own `deny` job in `.github/workflows/ci.yml`, separate from
the gate above, so a new RustSec advisory cannot hide a clippy or test failure behind it.

The `artifact` job builds the `Dockerfile` on an arm64 runner and starts the result once. To see what it
publishes, build the `export` stage; on an x86-64 machine this proves the build and the file list, not the target:

```bash
docker buildx build --target export --output type=local,dest=target/export .
```

The file-size ratchet is the one check that Cargo cannot express:

```bash
git ls-files -z "*.rs" | xargs -0 -r wc -l | awk '$2 != "total" && $1 > 850 { print; bad = 1 } END { exit bad }'
```

Database tests create disposable databases from the current `schema.sql`. Locally they need the compose stack:

```bash
docker compose up -d --wait
```

Tests use `GITHUB_CATALOG_TEST_DATABASE_URL`, which defaults to the development database `postgres://github:github@127.0.0.1:5435/github`; CI provisions its own service container.

The bus tests need a JetStream broker: `GITHUB_TEST_NATS_URL` defaults to `nats://127.0.0.1:4225`, which the compose stack publishes. The authorization test also starts its own `nats-server` from `deploy/nats/identity.conf`, so a `nats-server` binary must be on `PATH`; it takes a port as described below. A missing broker or binary fails those tests rather than skipping them. CI installs a pinned, checksummed `nats-server` and starts a broker on 4225.

A test that starts a server reserves its port with `services/catalog/tests/reserved_port`: a port from 21000 to 28999, below the range that the kernel gives out by itself, and a file lock that keeps it from every other test process until the server ended. Do not pick a port by binding port 0 and closing the listener, because another program can take it before the server does.

## Code size limits

`clippy.toml` enforces the current function, nesting, signature, and type limits. CI also rejects a
tracked Rust source file above 850 lines.

`ratatoskr-workspace/docs/QUALITY_GATES.md` holds the numbers the repositories with code use today, the command that measured each one, and the limits that were rejected with the reason. Read it before you choose numbers, then measure this tree. Each limit is set at the worst case the tree already has, so that the check fails on a regression and not on work that has not been done yet.

## Workflow

1. Identify provider capability, required scope, mutation/consent, rate-limit cost, and authority semantics.
2. Preserve GitHub numeric IDs and treat names as mutable aliases.
3. Never infer removal from an incomplete scan.
4. Add pagination, checkpoint, redelivery, partial-success, and rate-limit tests.
5. Delegate Git execution to Vault and analysis to Knowledge through contracts.

The service-foundation change supplied the exact build, test, current-schema, and local-stack
commands above. This development repository has no database migrations. Default tests use
synthetic fixtures and never personal tokens.

## After you clone

Turn on the pre-commit hook, which refuses a private key or a credential in a URL. Git cannot turn it on
for you, so each clone does it once:

```bash
git config core.hooksPath .githooks
```

## The Rust skills in this repository

`.agents/skills/` holds eighteen Rust skills vendored from `po4yka/rust-skills`, and
`.claude/skills/` symlinks to them. Unlike the steps above this needs nothing from your machine: the
files are in the tree, so a fresh clone already has them.

Update them with the catalogue and never by hand:

```bash
npx skills update
```

That rewrites `.agents/skills/` and `skills-lock.json` from the catalogue. Run it in one repository,
read the diff, then apply the same change to every Ratatoskr repository whose stack is Rust.
`ratatoskr-workspace/.github/workflows/drift.yml` fails when one copy differs from the others.
