# Repository modes

A mode says whose intent governs a repository: the star state, an explicit wish to keep it, or an explicit wish to leave it out. Synchronization, the backup policy and the actions respect it.

## Modes

| Mode | Meaning |
|---|---|
| `auto` | The star state decides |
| `tracked` | Kept on purpose, with or without a star |
| `ignored` | Left out on purpose |
| none (unclassified) | Known, but nobody decided. A repository that arrives only through metadata has no mode |

## Explicit requests

- A caller can request only `tracked` and `ignored`. A request for `auto` is refused with `auto_not_directly_requestable` and changes nothing.
- A request for the current mode succeeds as `already_applied`.
- `ignored` is refused with `repository_currently_starred` while the acting account stars the repository. Neither the mode nor the star changes; the user unstars first.
- To star an `ignored` repository, the user changes its mode first. The star is refused with `repository_ignored`, without a provider call.

Tests: `crates/catalog/tests/mode_flow.rs`, `crates/catalog/tests/mutation_flow.rs`.

## Effects of stars

- Star evidence moves only an unclassified repository to `auto`.
- When the last star of an `auto` repository goes away, the repository becomes unclassified again. While another account still stars it, it stays `auto`, so the unstar of one user does not end the backup of another.
- `tracked` survives a star and an unstar.
- A snapshot or a scan never changes `tracked` or `ignored`. The star state of an ignored repository still follows what GitHub reports.

Tests: `crates/catalog/tests/mode_flow.rs`, `crates/catalog/tests/incremental_mode_flow.rs`, `crates/catalog/tests/confirmed_star_writes.rs`.

## The end of a track

- `tracked` is one value for all users. When a user [untracks](repository-interaction-api.md#undo) and no user has an enabled watch any more, the repository becomes `auto` if any account stars it, and unclassified otherwise.
- A star list alone does not keep a repository in the backup policy. A repository that was tracked and is only in a list leaves the policy.
- The mirror and its snapshots stay in Vault. Leaving the policy deletes neither.
- Only a user who has or had a watch on the repository can end the mode this way.

Tests: `services/catalog/tests/undo_actions.rs`.

## Audit

- Each accepted mode request, also one that changes nothing, writes one `mode_set` audit row with the principal, the source, the old and the new mode, the time and the idempotency key.
- The same request with the same key ends in the same state and leaves one row.
- The `track` action of the [repository API](repository-interaction-api.md) records its evidence in `repository_action_attempts` instead of an audit row.

`set_repository_mode` is a library function. No route calls it yet, so `ignored` cannot be set through the running service.

Tests: `crates/catalog/tests/mode_flow.rs`.
