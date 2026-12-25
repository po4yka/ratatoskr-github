# Account credentials

How a Ratatoskr user gets a GitHub account, how that account gets a new token, and how credentials are stored. An operator runs the commands for the account holder.

## Account states

An account is `connected`, `reauthorization_required` or `revoked`. Synchronization and provider writes are refused unless it is connected. A Ratatoskr user has one account.

## A refused token

- When GitHub answers `401` to a request with the token of a connected account, the account becomes `reauthorization_required`. This holds for a synchronization, a preview, an action, and a star or list write. A `403`, a limit or an outage changes nothing.
- A refusal of a token that was replaced in the meantime changes nothing.
- The same transaction queues `platform.notification.raised.v1` on `evt.platform.notification.raised.v1` for the owner, with the class `operation_failed`. The text names the GitHub login and the command to run: `reconnect-pat <account-uuid>`. It has no `operation_ref`.
- No request uses the token afterwards, so there is one notification for each refused token. Another one needs a reconnect and a new refusal.
- The same transaction disables the [sync schedules](sync-scheduling.md#schedules) of the user.
- A preview that finds the refusal answers 503. The next one is anonymous.

Tests: `crates/catalog/tests/reauthorization.rs`, `services/catalog/tests/refused_token.rs`.

## Connecting

- `connect-pat <user-uuid>` reads a personal access token from standard input and creates the account of that Ratatoskr user as `connected`. The token is meant to be a fine-grained one.
- A user who already has an account is refused before any contact with GitHub. The diagnostic names the command to run: `reconnect-pat <account-uuid>`.
- The account, its encrypted credential and the registration of the [sync schedules](sync-scheduling.md#schedules) are stored in one step.
- The command does not know the users of Platform. It accepts a user id that does not exist there, and then [nothing is synchronized](sync-scheduling.md#when-platform-refuses).

## Reconnecting

- `reconnect-pat <account-uuid>` reads a new token from standard input and replaces the stored one. It takes an account that is `connected` or `reauthorization_required`, so it also rotates a token before it expires. A `revoked` or unknown account is refused.
- The token must belong to the GitHub user of the account. A token of another GitHub user is refused. An account without a recorded GitHub user takes the identity of the token.
- The account becomes `connected`, the login and the recorded permissions are replaced, and the sync schedules are enabled.

## Rules for both commands

- The token comes only from standard input. An argument beyond the identifier is refused, and no diagnostic repeats an argument or the token.
- The token is checked with GitHub before anything is stored. When GitHub refuses it, limits the rate or cannot be reached, nothing changes.
- On success the command prints one JSON object with `account_id`, `github_user_id`, `github_login`, the permission names in `granted`, `missing` and `unverified`, and `"sync_schedules": "requested"`. Standard error says that Platform has not confirmed the schedules. A missing permission does not stop the command.

## Permissions

The check sends `GET /user` and three small reads, and no write.

| Permission | How it is established |
|---|---|
| `starring:read` | `GET /user/starred` |
| `starring:write` | Classic token: the scope `repo` or `public_repo`. Fine-grained token: `unverified` when `starring:read` is granted, because only a write could prove it, and `missing` otherwise |
| `lists:read` | A GraphQL query for the number of the viewer's lists. A refusal is `missing`; another GraphQL error is `unverified` |
| `lists:write` | Classic token: the scope `user`. Fine-grained token: always `missing` |
| `private_metadata:read` | `GET /user/repos?visibility=private`. A repository in the answer is `granted`; an empty answer is `unverified`, because it can also mean that the user has no private repository |

- GitHub names the scopes of a classic token in the header `x-oauth-scopes`. A fine-grained token has no such header.
- A `403` with an exhausted rate limit or `Retry-After` is not a missing permission. It stops the command.
- The account stores the classic scopes and the granted permissions in `granted_scopes`, and the others in `missing_permissions` and `unverified_permissions`.
- [Provider mutations](provider-mutations.md#authorization) says what a write needs, and what happens to an unverified permission that GitHub refuses.

### The token to create

A fine-grained token has one resource owner, which is a user or an organization. Choose the user's own account.

| Feature | Setting of the fine-grained token |
|---|---|
| Read stars | Account permission "Starring": read |
| Star and unstar | Account permission "Starring": read and write |
| Metadata and README of public repositories | None. Every token reads public repositories |
| Metadata of private repositories | Repository access that includes them, and the repository permission "Metadata": read |
| README of private repositories | The same, and the repository permission "Contents": read |

A fine-grained token cannot do these things:

- Write native star lists. GitHub's permission reference has no permission for them, and the lists exist only in the GraphQL API. Whether the token can read lists is not documented, so the check asks GitHub.
- Read private repositories of a second owner, or of an organization that has not approved the token.
- Read a private repository in which the user is only an outside collaborator.

A classic token with the scopes `repo` and `user` covers the lists, and it also grants write access to every repository of the user. The commands accept one.

Tests: `crates/catalog/tests/credentials.rs`, `crates/catalog/tests/token_permissions.rs`, `services/catalog/tests/operator_commands.rs`.

## Storage

- `RATATOSKR__CREDENTIALS__ENCRYPTION_KEY_HEX` (64 hexadecimal digits) and `RATATOSKR__CREDENTIALS__KEY_VERSION` (1 to 64 letters, digits, `.`, `_` or `-`) are set together or not at all.
- A credential is encrypted with AES-256-GCM and a 12-byte nonce. The account id is bound to the ciphertext, so a row cannot be moved to another account.
- Each credential stores the key version that encrypted it. After a new key is configured, new credentials use it, and older ones stay recognizable by their version.
- Plaintext, ciphertext, authorization headers and key material never appear in a log, a report, an error, an event, a fixture or serialized configuration.

Tests: `crates/catalog/tests/credentials.rs`, `crates/catalog/tests/config.rs`.
