# Bus and internal routes

How the service talks to the fleet bus, the capability route it offers to clients, and the byte route it offers to Knowledge.

The relay, the inbox, the consumers and their supervision come from the crate `ratatoskr-service-runtime`. [Service runtime](https://github.com/po4yka/ratatoskr-contracts/blob/main/docs/specs/service-runtime.md) says how they behave: batches, delays, restarts and cleanup. This file says what the catalog adds.

## Connection

- `RATATOSKR__BUS__URL` turns the bus on. Without it, outbox rows are stored and wait: nothing is relayed, consumed or observed.
- A loopback broker may use `nats://`. Any other host needs `tls://` and `RATATOSKR__BUS__NKEY_SEED_PATH`, an absolute path. The URL carries no credentials, path or query.
- The connection uses the inbox prefix `_INBOX_github`. The identity of the service may subscribe to `_INBOX_github.>` and to nothing else.
- One connection attempt takes 3 s at most, and reads the seed again. While the broker does not answer, the service serves its routes, is not ready, and tries again.
- The first connection starts the relay and the consumers. The dispatch of due work, the watch observer and the sync worker need no broker and start at once.
- A bus task that fails starts again after a delay. It never ends the process. At a stop, the bus tasks and the open requests share the shutdown limit.

Tests: `services/catalog/tests/authorized_bus.rs`, `services/catalog/tests/bus_process.rs`, `crates/catalog/tests/config.rs`.

## Published messages

Each outbox row stores the complete canonical envelope. The envelope id is the row id, and the relay sends it as `Nats-Msg-Id`.

| Subject | Envelope | Tenant |
|---|---|---|
| `evt.knowledge.repository_analysis.requested.v1` | `EventEnvelope`, producer `ratatoskr-github` | the owner |
| `cmd.vault.backup_policy.apply_requested.v1` | `CommandEnvelope` around `VaultBackupPolicyApplyRequested` | none, because the policy covers the whole catalog |
| `cmd.platform.schedule.registration_requested.v1` | `CommandEnvelope` around `PlatformScheduleRegistrationRequested`, producer `ratatoskr-github` ([schedules](sync-scheduling.md#schedules)) | the owner |
| `evt.platform.operation.reported.v1` | `EventEnvelope` around `OperationReported`, producer `ratatoskr-github` ([sync-scheduling](sync-scheduling.md)) | the owner |
| `evt.platform.notification.raised.v1` | `EventEnvelope` around `NotificationRaised`, producer `ratatoskr-github` ([a refused token](account-credential-reconnect.md#a-refused-token)) | the owner |

- The table `outbox` accepts these five subjects only. A message with another subject fails the transaction that queues it.
- The order is independent: a message that fails does not hold the later ones back.
- `published_at` is set only after the broker acknowledges the publish.
- An envelope that does not fit the server's `max_payload` minus 1024 bytes gets `undeliverable_at` at once. It is not retried, and it never affects readiness. The gauge `github_catalog_outbox_undeliverable` counts such rows, and a person must repair them.
- A denied publish looks like a missing acknowledgement. The NATS server log names it a `Publish Violation`.

Tests: `crates/catalog/tests/messaging_tables.rs`, `services/catalog/tests/bus.rs`, `services/catalog/tests/bus_health.rs`.

## Readiness

With a bus URL, `/ready` answers 200 only when every component works. `failing` holds one entry `<component>: <reason>` for each that does not. Without a bus URL there is no component.

| Component | Works when |
|---|---|
| `bus` | The first connection was made. It does not follow the connection later; the consumers do |
| `outbox` | The relay runs, and its oldest waiting message is not stuck |
| `dispatch` | Due analysis requests, the changed backup policy and the registrations of the sync schedules reach the outbox |
| `watch_observer` | The observer runs. It does not exist when the observer is disabled |
| `sync_worker` | The worker for the sync commands runs |
| the name of each durable below | Its consumer found the durable as expected and has a connection |

Tests: `services/catalog/tests/bus_health.rs`, `services/catalog/tests/bus_process.rs`, `services/catalog/tests/admin.rs`.

## Consumed messages

The service reads four durables and never creates one. When a durable is missing or has another configuration, only its own consumer waits. It looks again after a delay, and the other tasks work.

| Stream | Durable | Subject | Producer |
|---|---|---|---|
| `ratatoskr_events` | `ratatoskr_github_analysis_completed` | `evt.knowledge.repository_analysis.completed.v1` | `ratatoskr-knowledge` |
| `ratatoskr_events` | `ratatoskr_github_analysis_failed` | `evt.knowledge.repository_analysis.failed.v1` | `ratatoskr-knowledge` |
| `ratatoskr_events` | `ratatoskr_github_policy_acknowledged` | `evt.vault.backup_policy.acknowledged.v1` | `ratatoskr-vault` |
| `ratatoskr_commands` | `ratatoskr_github_sync_requests` | `cmd.github.sync.requested.v1` | `ratatoskr-platform` |

- The expected configuration is pull, the one subject as the filter, explicit acknowledgement, an ack wait of 30 s (300 s for `ratatoskr_github_sync_requests`), and unlimited deliveries. The deliver policy is not compared.
- A message is acknowledged only after its outcome is committed. The inbox key is the durable with the envelope event id or command id, so a redelivery changes nothing.
- A message that can never be processed is terminated: a broken envelope, a wrong type or producer, or a tenant that differs from the payload owner. When it has an id, the inbox records it as `rejected`.
- A sync command is acknowledged when it is queued. [sync-scheduling](sync-scheduling.md) says what follows.
- A persistence failure rolls everything back and asks for redelivery after 2 s.

Tests: `services/catalog/tests/bus.rs`, `services/catalog/tests/sync_bus.rs`, `services/catalog/tests/authorized_bus.rs`.

## Capabilities

- `GET /v1/capabilities` needs no identity and returns exactly `{"repository_preview":true,"repository_actions":["metadata","track","star"]}`.
- Neither the shape nor the list of actions changes, because the browser extension and the mobile client read them as closed. `untrack` and `unstar` exist and are not named here. It shows no account or credential data.

Tests: `services/catalog/tests/repository_api.rs`.

## README bytes for Knowledge

`GET /internal/v1/readme-blobs/{sha256_hex}` on the domain listener returns the stored bytes of one README.

- The caller sends `RATATOSKR__INTERNAL__READER_SERVICE_SECRET` as a bearer token. The secret has 1 to 256 characters without whitespace or control characters. The comparison takes constant time and happens before any lookup.
- While the secret is not configured, the route does not exist.

| Status | Meaning |
|---|---|
| 200 | The bytes, with `X-Content-SHA256` and the media type `text/markdown` |
| 401 | The bearer token is missing or wrong |
| 404 | The digest is unknown or malformed |
| 503 | The database does not answer |

Tests: `services/catalog/tests/readme_blob_route.rs`.
