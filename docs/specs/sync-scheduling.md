# Sync commands

How a command from Platform's scheduler starts a synchronization, and what the Platform operation is told. This service owns no scheduler; it registers its schedules with Platform.

## Command

- Platform publishes a `CommandEnvelope` around `GitHubSyncRequested` to `cmd.github.sync.requested.v1`. `ratatoskr-contracts` owns both ([github-sync-command](https://github.com/po4yka/ratatoskr-contracts/blob/main/docs/specs/github-sync-command.md)).
- `aggregate_id` is `operation:<uuid>` and names the operation that the reports are about. `tenant_id` is required.
- The command covers every connected account of the tenant. A user has at most one here, so that is one account.
- `mode` is `incremental` or `full`. It has no default. A payload without it, with another mode or with another member is refused, so a mistake in a schedule row is visible in its operation.

## Acceptance

- The service reads the durable `ratatoskr_github_sync_requests`. [github-bus-and-capabilities](github-bus-and-capabilities.md) has its configuration.
- One transaction stores the inbox row, the row in `pending_sync_commands` and the first operation report. The message is acknowledged after the commit and before any scan, so a scan is never limited by the acknowledgement wait.
- The same command id again is a duplicate: no second scan and no second report.
- A message that is not a valid envelope, that has another producer than `ratatoskr-platform`, or that names no user or no operation, is terminated. It leaves no queued command and no report.
- A payload outside the contract, and a user without a connected account, get a `failed` report and no scan.

## Execution

- One worker runs one command at a time, the oldest first. It looks for a due command every second. The service must not run twice against one database.
- The star scan of the requested mode runs first. When an incremental scan finds an ordering gap, a full snapshot runs in the same command.
- A star-list snapshot follows, also when the star scan failed. Neither result changes the other. Only a [refused token](account-credential-reconnect.md#a-refused-token) in the star scan ends the command, because the lists need the same token.
- When the rate limit is exhausted, the command waits until the reset and then continues at the next page. A star scan that ended is not repeated.
- A restart continues the command. The scans resume from their checkpoints.
- A failure inside the service, such as a failed query, is retried after 30, 60, 120 and 240 seconds. The fifth one ends the command.
- When the state of the command cannot be stored, the worker stops, the component `sync_worker` withdraws readiness, and the worker starts again after a delay. The command stays queued.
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
| GitHub refused the token, or the account waits for a new one | `failed` | `github.sync.reauthorization_required` | no |
| The account has no usable token for another reason | `failed` | `github.sync.credential_unavailable` | no |
| Five internal failures | `failed` | `github.sync.internal_error` | yes |
| The user has no connected account | `failed` | `github.sync.account_not_connected` | no |
| The payload is not supported | `failed` | `github.sync.command_invalid` | no |

- "Retryable" is the `retryable` member of the error. A warning has no such member; there the column says that a new command can succeed.
- An account that waits for a new token refuses each later command with `github.sync.reauthorization_required` and no request to GitHub. The owner has already been told by the notification of the refusal.
- A token that cannot read the star lists gives `github.sync.star_lists_failed` on every command.
- A report has no percentage, because GitHub does not say how many pages remain.

Tests: `crates/catalog/tests/sync_commands.rs`, `services/catalog/tests/sync_bus.rs`.

## Schedules

The service registers two schedules for each Ratatoskr user who has an account. It sends `platform.schedule.registration_requested.v1` on `cmd.platform.schedule.registration_requested.v1`. Platform owns [the rules](https://github.com/po4yka/ratatoskr-platform/blob/main/docs/specs/schedule-registration.md).

| Name | Cron, UTC | Payload |
|---|---|---|
| `incremental-sync-<user uuid>` | `*/5 * * * *` | `{"mode": "incremental"}` |
| `full-sync-<user uuid>` | `30 4 * * *` | `{"mode": "full"}` |

- The name holds the user and not the account, because one command covers every connected account of the user. Two users never share a schedule.
- A schedule is enabled while the user has a connected account. A [refused token](account-credential-reconnect.md#a-refused-token) disables both, and a reconnect enables them.
- The registration commits together with the change of the account: at a connect, a reconnect and a refused token.
- The service with a bus registers the schedules of all accounts again at each start and once a day. This restores a registration that was lost, and one that Platform refused because the user did not exist yet. A repetition changes nothing at Platform.
- A registration that still waits in the outbox is replaced by the next one of the same name, because the relay does not keep the order.
- Account erasure sends no registration, because its message would name the erased user. A schedule that is still enabled at Platform then gives operations that fail with `github.sync.account_not_connected`.

### When Platform refuses

Platform refuses a registration when it has no active user with that id, and it sends no answer. `connect-pat` and `reconnect-pat` therefore never report a working synchronization:

- The report on standard output has `"sync_schedules": "requested"`.
- Standard error says that Platform has not confirmed the schedules, and names the view `operations.schedule_status` in Platform's database. A refused schedule has no row there, and Platform logs the class `schedule_owner_unknown`.
- To correct a wrong user id, create that user in Platform. The next registration is then accepted, at the latest after a day or a restart of the service.

### Why five minutes

A pass costs one REST request when fewer than 100 stars are new. The GitHub lists are read 100 at a time until a page is empty, so an account without a list costs one GraphQL request, and an account with 1 to 100 lists costs two. That is 12 REST requests and at most 24 GraphQL requests an hour. GitHub allows 5000 REST requests and 5000 GraphQL points an hour for a personal access token. A pass that needs a full snapshot reads one page for each 100 stars, and an empty page at the end. The rate budget pauses a command before the limit is exhausted.

Tests: `crates/catalog/tests/sync_schedules.rs`, `services/catalog/tests/authorized_bus.rs`, `services/catalog/tests/operator_commands.rs`.
