# Sync commands

How a command from Platform's scheduler starts a synchronization, and what the Platform operation is told. This service owns no scheduler.

## Command

- Platform publishes `cmd.github.sync.requested.v1`. The envelope type is `github.sync.requested.v1`.
- The service reads `command_type`, `command_id` (a UUID), `operation_id` (a UUID), `tenant_id` in the form `user:<uuid>`, and `payload`. It ignores the other members.
- The tenant decides the account, because a user has at most one.
- The payload is an object with one optional member: `mode`, which is `incremental` (the default) or `full`. A payload with any other member is refused, so a mistake in a schedule row is visible in its operation.

## Acceptance

- The service reads the durable `ratatoskr_github_sync_requests`. [github-bus-and-capabilities](github-bus-and-capabilities.md) has its configuration.
- One transaction stores the inbox row, the row in `pending_sync_commands` and the first operation report. The message is acknowledged after the commit and before any scan, so a scan is never limited by the acknowledgement wait.
- The same command id again is a duplicate: no second scan and no second report.
- An envelope that does not name a command, a user and an operation is terminated without a row, because nobody can be told.
- A payload outside the grammar, and a user without a connected account, get a `failed` report and no scan.

## Execution

- One worker runs one command at a time, the oldest first. It looks for a due command every second. The service must not run twice against one database.
- The star scan of the requested mode runs first. When an incremental scan finds an ordering gap, a full snapshot runs in the same command.
- A star-list snapshot follows, also when the star scan failed. Neither result changes the other.
- When the rate limit is exhausted, the command waits until the reset and then continues at the next page. A star scan that ended is not repeated.
- A restart continues the command. The scans resume from their checkpoints.
- A failure inside the service, such as a failed query, is retried after 30, 60, 120 and 240 seconds. The fifth one ends the command.
- When the state of the command cannot be stored, the worker stops and the process ends with an error. The command stays queued.
- A finished command leaves `pending_sync_commands`. Account erasure deletes the commands of the owner.

## Operation reports

Each report is `platform.operation.reported.v1` on `evt.platform.operation.reported.v1`, with the producer `ratatoskr-github` and the tenant of the command. It is stored together with the change that it reports.

| Moment | Status | Stage |
|---|---|---|
| The command is accepted | `queued` | none |
| The star scan starts | `running` | `stars` |
| The star scan ended | `running` | `star_lists` |
| The rate limit is exhausted | `running` | `waiting_for_rate_limit` |

| End | Status | Code | Retryable |
|---|---|---|---|
| Both scans completed | `succeeded` | none | |
| Only the star lists completed | `partially_succeeded` | warning `github.sync.stars_failed` | yes |
| Only the stars completed | `partially_succeeded` | warning `github.sync.star_lists_failed` | yes |
| GitHub completed neither | `failed` | `github.sync.provider_failed` | yes |
| The account has no usable token | `failed` | `github.sync.credential_unavailable` | no |
| Five internal failures | `failed` | `github.sync.internal_error` | yes |
| The user has no connected account | `failed` | `github.sync.account_not_connected` | no |
| The payload is not supported | `failed` | `github.sync.command_invalid` | no |

- "Retryable" is the `retryable` member of the error. A warning has no such member; there the column says that a new command can succeed.
- A token that cannot read the star lists gives `github.sync.star_lists_failed` on every command.
- A report has no percentage, because GitHub does not say how many pages remain.

Tests: `crates/catalog/tests/sync_commands.rs`, `services/catalog/tests/sync_bus.rs`.

## Schedules

- This service has no code that registers a schedule. An operator inserts the rows into Platform's schedule table, created disabled and enabled explicitly.
- The two schedules are a frequent incremental sync and a less frequent full reconciliation. The `README.md` section "Scheduled synchronization" holds the statements.
