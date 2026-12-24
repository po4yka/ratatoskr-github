# Account erasure

How the catalog removes everything it holds for one owner. The caller gets an outcome that says whether a GitHub token of the owner can still be valid.

`erase_account` is a library function. No route and no bus consumer calls it yet.

## What is deleted

- One transaction deletes the owner's accounts, credentials, stars, lists, queued sync commands, sync runs, checkpoints, staging rows, watermarks, watches, analysis requests and links, audit rows and action attempts.
- Outbox rows of the owner go too. They are matched by the `tenant_id` of the envelope. The backup policy command has none. It is deleted when its policy names the owner, and it stays otherwise.
- Inbox rows stay. A row holds the id of a message and its outcome, and names no owner.
- Rows of other owners stay.

## Shared repositories

- A repository that the owner reached is deleted with its aliases, metadata, revisions and backup policy only when no row of another owner refers to it. Another owner's action attempt counts as such a row.
- A repository that the owner never reached stays, even when nobody refers to it.
- README bytes are deleted only when no remaining metadata and no remaining analysis request names their digest.
- The stored backup policies lose the id of the owner, and the policy is marked as changed, so Vault receives a state without the owner. See [Backup policy publication](vault-backup-policy-publication.md#erasure-of-a-user).
- A policy command that was already sent stays in the stream of the broker until its retention ends.

## Operation record

- `account_erasure_operations` stores the `operation_id`, the SHA-256 of the owner reference and the outcome. It never stores the owner itself. The row commits together with the deletion.
- The same `operation_id` again returns the stored outcome. The same id for another owner is refused.
- Of two concurrent deliveries one does the work. The other rolls back and returns the stored outcome.

## Outcome

| Outcome | Meaning |
|---|---|
| `verified` | The local data is gone, and the owner had no stored token |
| `incomplete_external_grant_revocation` | The local data and the stored token are gone, but the token stays valid at GitHub until the owner deletes it there |

Erasure makes no call to GitHub and revokes nothing there. So every owner with a stored token gets the second outcome.

Tests: `crates/catalog/tests/account_erasure.rs`, `crates/catalog/tests/account_erasure_collection.rs`, `crates/catalog/tests/account_erasure_state.rs`.
