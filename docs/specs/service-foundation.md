# Service foundation

What the process does before and around the domain work: configuration, telemetry, operator routes, the owned schema, start and stop. The operator sees it, and so does CI.

## Configuration

- Configuration comes only from environment entries with the prefix `RATATOSKR__`, against a closed set of keys.
- An unknown or invalid entry stops the load. The error names the key and never repeats the supplied value.
- `RATATOSKR__STORAGE__DATABASE_URL` must be a PostgreSQL connection URL. It is never serialized.
- Every default is finite. The addresses are loopback with a nonzero port, and the limits are positive.

| Key | Default |
|---|---|
| Admin listener | `127.0.0.1:9095` |
| Domain listener | `127.0.0.1:8092` |
| `RATATOSKR__LIMITS__DATABASE_CONNECTIONS` | 8 |
| `RATATOSKR__LIMITS__DATABASE_ACQUIRE_TIMEOUT_MS` | 5000 |
| `RATATOSKR__LIMITS__SHUTDOWN_TIMEOUT_MS` | 10000 |

Both listeners must stay on loopback, and their addresses must differ.

Tests: `crates/catalog/tests/config.rs`.

## Commands

- Without a subcommand the binary serves.
- `check-config` validates the configuration and exits with success. It binds no port.
- `connect-pat` and `reconnect-pat` are operator commands; see [account-credential-reconnect](account-credential-reconnect.md).
- The arguments `--pat`, `--token` and `--database-url` are refused, because a secret must not enter the process list.

Tests: `services/catalog/tests/operator_commands.rs`.

## Telemetry

- The service installs exactly one structured telemetry subscriber for the process. A second initialization returns a typed error; it does not replace the first one and does not panic.
- Records are structured events, not prose.

Tests: `crates/catalog/tests/telemetry.rs`.

## Operator routes

| Route | Behaviour |
|---|---|
| `/live` | Succeeds while the process serves, also while it starts and drains |
| `/ready` | Fails until storage startup is complete, when a [component of the bus](github-bus-and-capabilities.md#readiness) does not work, and again once draining begins. The JSON body is `{ready, failing}` |
| `/metrics` | Prometheus text |
| `/version` | The running version |

- Every operator response carries `Cache-Control: no-store`. An unknown path fails.
- The metrics are the gauges `github_catalog_process_info` and `github_catalog_outbox_undeliverable`. The second one counts the outbox rows that can never be published. It is absent while the database does not answer.
- After SIGTERM the process stops within the shutdown limit. A request, a repository action whose caller left, or a bus task that is still running then ends the process with an error.

Tests: `services/catalog/tests/admin.rs`, `services/catalog/tests/boot.rs`.

## Schema

- One editable definition, `schema.sql`, describes the database.
- Applying it to an empty database creates only `github_catalog` objects, and no table in another schema. The whole definition is applied in one transaction, so a failure leaves nothing behind.
- The service and the commands `connect-pat` and `reconnect-pat` apply it at each start. When `github_catalog` holds a table, they apply nothing: they lock no table and wait for no transaction that writes. An advisory lock lets only one process apply it at a time.
- A database from an older `schema.sql` is therefore not changed, and nothing reports the difference. Recreate it.

Tests: `crates/catalog/tests/schema.rs`.

## Deployment files

- `deploy/systemd/ratatoskr-github.service` runs the binary as the user `ratatoskr-github`, restarts it always, and is part of `ratatoskr.target`. It reads `/etc/ratatoskr/github.conf` and runs `check-config` before each start. It can write no file except its log, and its stop timeout is longer than the default shutdown limit.
- `deploy/sysusers.d/ratatoskr-github.conf` declares that user and its group, without a home and a shell.
- The operator example `deploy/systemd/github.conf.example` uses `postgres://ratatoskr_github:CHANGE-ME@127.0.0.1:5432/ratatoskr`.
- `deploy/postgres/role.sql` creates the role `ratatoskr_github` and grants it `connect, create` on the database `ratatoskr`.
- `deploy/nats/identity.conf` is the NATS identity of the service. It allows subscription to `_INBOX_github.>` and nothing else; see [github-bus-and-capabilities](github-bus-and-capabilities.md).

Tests: `services/catalog/tests/deployment_profile.rs`, `services/catalog/tests/authorized_bus.rs`.

## Release artifact

- The `Dockerfile` builds the binary on Debian 12 (glibc 2.36). Its stage `export` holds exactly `ratatoskr-github-catalog`, the one program that the unit starts.
- The CI job `artifact` builds it natively on `aarch64` for each pull request and each push, and fails when `export` holds another set of files. It then starts the binary against a PostgreSQL prepared with `deploy/postgres/role.sql`: `check-config`, `/ready`, the schema, SIGTERM and exit code 0. That run has no bus and no way to reach GitHub.
- On a push to `main`, the job `release-artifact` runs after `gate` and `artifact` passed. It calls the one reusable workflow of `ratatoskr-workspace`, which publishes `ghcr.io/po4yka/ratatoskr-github:sha-<commit>`. The [release-artifacts](https://github.com/po4yka/ratatoskr-workspace/blob/main/docs/specs/release-artifacts.md) spec says what the artifact holds and how to verify it.

## The gate

- The Cargo commands in the `gate` job of `.github/workflows/ci.yml` and the fenced gate block in `DEVELOPMENT.md` are the same list. CI compares them.
- `clippy.toml` carries the size limits, and `deny.toml` carries the dependency policy.
