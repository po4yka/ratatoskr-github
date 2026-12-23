# Sync commands

How a command from Platform's scheduler starts a synchronization. This service owns no scheduler.

`handle_sync_command` is a library function. The running service does not consume the subject yet, so a scheduled command has no effect today.

## Command

- Platform publishes `cmd.github.sync.requested.v1`. The envelope type is `github.sync.requested.v1`.
- The envelope must have `command_type`, `command_id` (a UUID), `tenant_id` in the form `user:<uuid>`, `requested_at`, `operation_id`, `correlation_id`, `idempotency_key` and `payload`.
- The payload has `account`, the owner reference of a connected account, and an optional `mode`: `incremental` (the default) or `full`.
- `account` accepts only the old form of an owner reference: 2 to 64 characters from `a-z`, `0-9` and `-`, starting with a letter. An account stored as `user:<uuid>`, which is how the service stores its current owners, is therefore refused today.
- Any other shape, and an account that is unknown or not connected, is refused with the reason. No row is written and no scan starts.

## Handling

- The command id is claimed in the inbox before the scan starts. The same command again is a duplicate: no second scan, no second row. This also holds when the first scan ended with an error, so only a new command repeats the work.
- When an incremental scan finds an ordering gap, a full snapshot for the same account runs at once as part of the same command. The report names both runs.
- After the star scan a star-list snapshot runs, also when the star scan paused, failed at GitHub or found a gap. The two outcomes are reported separately, and neither changes the other. Only an internal error, such as a lost database, ends the command before the second scan.

Tests: `crates/catalog/tests/sync_commands.rs`.

## Schedules

- This service has no code that registers a schedule. An operator inserts the rows into Platform's schedule table, created disabled and enabled explicitly.
- The two schedules are a frequent incremental sync and a less frequent full reconciliation. The `README.md` section "Scheduled synchronization" holds the statements.
