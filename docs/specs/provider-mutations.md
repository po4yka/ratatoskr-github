# Provider mutations

Confirmed writes to GitHub: star, unstar, and adding a repository to a star list or removing it from one. The user sees one truthful result per write.

The service uses the star and the unstar through the [repository API](repository-interaction-api.md). List writes and batches are library functions without a route yet.

## Authorization

- A write names the acting account, the principal, the calling source (`telegram`, `web`, `device`, `service` or `api_token`) and an idempotency key. The repository API takes the source from the [session that Edge names](repository-interaction-api.md#actions).
- Star and unstar need the classic scope `repo` or `public_repo`, or the permission `starring:write` as granted or unverified. List writes need the classic scope `user`. [Account credentials](account-credential-reconnect.md#permissions) says how the permissions are found.
- When GitHub refuses a star or an unstar because the token lacks the permission, that write is `failed`, and an unverified `starring:write` becomes missing. Later attempts are refused as `missing_scope`.
- A write for an account that is not connected (`account_not_connected`) or lacks the scope (`missing_scope`) is refused before provider contact, and an audit row records the refusal.
- The checks run in this order: authorization, a key that already succeeded, the `ignored` mode, the rate budget, then the provider.

## Results and replay

| Outcome | Meaning |
|---|---|
| `applied` | GitHub confirmed the requested state, and the catalog did not hold it before |
| `already_applied` | GitHub confirmed the state, and the catalog already held it; or the key already succeeded |
| `rejected` | Refused before provider contact |
| `failed` | GitHub or the rate budget did not let the write through. The reason is classified |

- GitHub must confirm the requested state. An answer with another state is `failed`, and local state stays as it was.
- A key succeeds once. A retry of a successful key makes no provider call and adds no second successful row. A failure or a refusal does not use the key up, so the retry goes to GitHub again.
- Starring a repository that is already starred keeps its recorded star time.
- A synchronization that started before the write does not change the star back; see [star synchronization](star-snapshot.md#a-confirmed-write-during-a-run). This rule covers stars only. A star list snapshot that started before a list write can still change that membership back, so a route for list writes needs the same rule first.
- When GitHub confirmed the write and a local step failed after it, the result says so. The write is never undone.
- A confirmed new star or unstar, a list filing and a list removal mark the backup policy as changed.

Tests: `crates/catalog/tests/mutation_flow.rs`.

## List membership

- GitHub accepts only the complete set of lists of a repository. The catalog takes the set that it holds as current, applies the addition or removal, and writes the result, so the other known lists stay.
- The target must be an active list of the account. Otherwise the write is `failed`.
- The audit row stores the written set as `desired_list_ids`.

Planned: read the set from GitHub immediately before the write, so that a list added outside Ratatoskr after the last snapshot survives.

Tests: `crates/catalog/tests/mutation_lists_flow.rs`.

## Batches

- The operations of a batch run independently, and the results come back in the order of submission. One failure neither stops nor undoes another operation.
- A batch that is submitted again skips the operations that succeeded and retries the rest.

Tests: `crates/catalog/tests/mutation_flow.rs`.

## Audit

- Every attempt leaves a row in `mutation_audit`: the operation (`star`, `unstar`, `list_member_add`, `list_member_remove` or `mode_set`), the repository, the principal, the source, the key, the outcome, the time and a classified reason when it did not succeed.
- A row never contains credential material.
