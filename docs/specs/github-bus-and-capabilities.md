# Bus and internal routes

How the service talks to the fleet bus, the capability route it offers to clients, and the byte route it offers to Knowledge.

## Connection

- `RATATOSKR__BUS__URL` turns the bus on. Without it, outbox rows are stored and wait: nothing is relayed, consumed or observed.
- A loopback broker may use `nats://`. Any other host needs `tls://` and `RATATOSKR__BUS__NKEY_SEED_PATH`, an absolute path. The URL carries no credentials, path or query.
- The connection uses the inbox prefix `_INBOX_github`. The identity of the service may subscribe to `_INBOX_github.>` and to nothing else.
- When the broker connection is lost, or a supervised bus task stops, the service stops being ready and the process ends with an error. Bus tasks get 5 s to finish at shutdown.

Tests: `services/catalog/tests/authorized_bus.rs`, `services/catalog/tests/bus_process.rs`, `crates/catalog/tests/config.rs`.

## Published messages

Each outbox row stores the complete canonical envelope. The envelope id is the row id, and the relay sends it as `Nats-Msg-Id`.

| Subject | Envelope | Tenant |
|---|---|---|
| `evt.knowledge.repository_analysis.requested.v1` | `EventEnvelope`, producer `ratatoskr-github` | the owner |
| `cmd.vault.backup_policy.apply_requested.v1` | `CommandEnvelope` around `VaultBackupPolicyApplyRequested` | none, because the policy covers the whole catalog |
| `evt.platform.operation.reported.v1` | `EventEnvelope` around `OperationReported`, producer `ratatoskr-github` ([sync-scheduling](sync-scheduling.md)) | the owner |
| `evt.platform.notification.raised.v1` | `EventEnvelope` around `NotificationRaised`, producer `ratatoskr-github` ([a refused token](account-credential-reconnect.md#a-refused-token)) | the owner |

- The relay publishes these four subjects only. A row with another subject stops the relay with an error.
- The relay looks for work every second, takes up to 32 rows and dispatches up to 64 per tick.
- `published_at` is set only after the broker acknowledges the publish. The wait for that acknowledgement is 5 s.
- A failure increments `attempt_count`, stores `last_error` (`publish_failed`, `ack_failed`, `ack_timeout` or `payload_too_large`) and moves `next_attempt_at` forward by an exponential delay of at most 300 s.
- An envelope that does not fit the server's `max_payload` minus 1024 bytes gets `undeliverable_at` at once. It is not retried, it is counted in `github_catalog_outbox_undeliverable_total`, and it never affects readiness.

Tests: `services/catalog/tests/bus.rs`, `services/catalog/tests/bus_health.rs`.

## Publisher health

- `/ready` reports `bus_publish` as failing when a pass had a failed publish and the oldest publishable row has at least 3 attempts or is older than 300 s.
- It recovers when that row is no longer stuck, or when no row waits. A pass without a failure behind a row that is still stuck does not clear the report.
- An unhealthy publisher does not stop the relay. It keeps trying.

Tests: `services/catalog/tests/bus_health.rs`.

## Consumed messages

The service verifies four durables at start and never creates one. A missing durable, or one with another configuration, stops the start.

| Stream | Durable | Subject | Producer |
|---|---|---|---|
| `ratatoskr_events` | `ratatoskr_github_analysis_completed` | `evt.knowledge.repository_analysis.completed.v1` | `ratatoskr-knowledge` |
| `ratatoskr_events` | `ratatoskr_github_analysis_failed` | `evt.knowledge.repository_analysis.failed.v1` | `ratatoskr-knowledge` |
| `ratatoskr_events` | `ratatoskr_github_policy_acknowledged` | `evt.vault.backup_policy.acknowledged.v1` | `ratatoskr-vault` |
| `ratatoskr_commands` | `ratatoskr_github_sync_requests` | `cmd.github.sync.requested.v1` | `ratatoskr-platform` |

- The expected configuration is pull, explicit acknowledgement, an ack wait of 30 s (300 s for `ratatoskr_github_sync_requests`), deliver all, and unlimited deliveries.
- A message is acknowledged only after its outcome is committed. The inbox key is the envelope event id or command id, so a redelivery changes nothing.
- A message that can never be processed is terminated: a broken envelope, a wrong type or producer, or a tenant that differs from the payload owner.
- A sync command is acknowledged when it is queued. [sync-scheduling](sync-scheduling.md) says what follows.
- A persistence failure asks for redelivery after 2 s.

Tests: `services/catalog/tests/bus.rs`, `services/catalog/tests/sync_bus.rs`, `services/catalog/tests/authorized_bus.rs`.

## Capabilities

- `GET /v1/capabilities` needs no identity and returns exactly `{"repository_preview":true,"repository_actions":["metadata","track","star"]}`.
- The shape does not change, because the browser extension reads it key by key. It shows no account or credential data.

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
