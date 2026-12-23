# Account erasure

How the catalog removes everything it holds for one owner. The caller gets an outcome that says whether the external GitHub grant is also gone.

`erase_account` is a library function. No route and no bus consumer calls it yet.

## What is deleted

- One transaction deletes the owner's accounts, credentials, stars, lists, sync runs, checkpoints, staging rows, watermarks, watches, analysis requests and links, audit rows, action attempts and import records.
- Outbox and inbox rows of the owner go too. They are matched by the payload's `owner`, `tenant_id` or `payload.account`.
- Rows without an owner stay: the catalog-wide backup policy command and its acknowledgement.
- Rows of other owners stay.

## Shared repositories

- A repository that the owner reached is deleted with its aliases, metadata, revisions and backup policy only when no row of another owner refers to it. Another owner's action attempt counts as such a row.
- A repository that the owner never reached stays, even when nobody refers to it.
- README bytes are deleted only when no remaining metadata and no remaining analysis request names their digest.
- When at least one repository was deleted, the backup policy is marked as changed, so Vault receives a new desired state.

## Operation record

- `account_erasure_operations` stores the `operation_id`, the SHA-256 of the owner reference and the outcome. It never stores the owner itself. The row commits together with the deletion.
- The same `operation_id` again returns the stored outcome and makes no provider call. The same id for another owner is refused.
- Of two concurrent deliveries one does the work. The other rolls back and returns the stored outcome.

## Outcome

| Outcome | Meaning |
|---|---|
| `verified` | The local data is gone, and every external grant is proven gone. An owner without credentials gets this outcome |
| `incomplete_external_grant_revocation` | The local data is gone, but at least one GitHub grant could not be proven gone |

A failed revocation never stops the local deletion. [github-oauth-grant-revocation](github-oauth-grant-revocation.md) says when a grant counts as gone.

Tests: `crates/catalog/tests/account_erasure.rs`, `crates/catalog/tests/account_erasure_collection.rs`, `crates/catalog/tests/account_erasure_state.rs`, `crates/catalog/tests/account_erasure_stalled.rs`.
