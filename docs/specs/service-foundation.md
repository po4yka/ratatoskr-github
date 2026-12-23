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
- `reconnect-pat`, `import-legacy`, `shadow-legacy` and `cutover-readiness` are operator commands; see [account-credential-reconnect](account-credential-reconnect.md) and [legacy-catalog-transition](legacy-catalog-transition.md).
- The arguments `--pat`, `--token`, `--source-url` and `--database-url` are refused, because a secret must not enter the process list.

Tests: `services/catalog/tests/operator_commands.rs`.

## Telemetry

- The service installs exactly one structured telemetry subscriber for the process. A second initialization returns a typed error; it does not replace the first one and does not panic.
- Records are structured events, not prose.

Tests: `crates/catalog/tests/telemetry.rs`.

## Operator routes

| Route | Behaviour |
|---|---|
| `/live` | Succeeds while the process serves, also while it starts and drains |
| `/ready` | Fails until storage startup is complete, when a required part is unhealthy, and again once draining begins. The JSON body is `{ready, failing}` |
| `/metrics` | Prometheus text |
| `/version` | The running version |

- Every operator response carries `Cache-Control: no-store`. An unknown path fails.
- The metrics are `github_catalog_process_info`, `github_catalog_outbox_publications_total` with the label `outcome`, and `github_catalog_outbox_undeliverable_total` with the class `payload_too_large`.
- After SIGTERM the process stops within the shutdown limit.

Tests: `services/catalog/tests/admin.rs`, `services/catalog/tests/boot.rs`.

## Schema

- One editable definition, `schema.sql`, describes the database.
- Applying it to an empty database creates only `github_catalog` objects, and no table in another schema. Applying it again succeeds and changes nothing.

Tests: `crates/catalog/tests/schema.rs`.

## Deployment files

- The operator example `deploy/systemd/github.conf.example` uses `postgres://ratatoskr_github:CHANGE-ME@127.0.0.1:5432/ratatoskr`.
- `deploy/postgres/role.sql` creates the role `ratatoskr_github` and grants it `connect, create` on the database `ratatoskr`.
- `deploy/nats/identity.conf` is the NATS identity of the service. It allows subscription to `_INBOX_github.>` and nothing else; see [github-bus-and-capabilities](github-bus-and-capabilities.md).

Tests: `services/catalog/tests/deployment_profile.rs`, `services/catalog/tests/authorized_bus.rs`.

## The gate

- The Cargo commands in the `gate` job of `.github/workflows/ci.yml` and the fenced gate block in `DEVELOPMENT.md` are the same list. CI compares them.
- `clippy.toml` carries the size limits, and `deny.toml` carries the dependency policy.
