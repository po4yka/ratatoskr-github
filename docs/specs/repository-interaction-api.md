# Repository API

The routes that preview a GitHub repository and run a confirmed action on it. Edge calls them for a user.

## Boundary

- The API listens on loopback, apart from the operator listener. The default is `127.0.0.1:8092`.
- Repository routes need the header `x-ratatoskr-user-id` with a UUID, which Edge sets. Without it the request ends before any provider or database work.
- A request body has at most 16 KiB. Every response carries `Cache-Control: no-store`. No route accepts or returns a GitHub token.
- Requests and answers of both routes are in [docs/examples/repository-actions](../examples/repository-actions). A test produces the answers from the real handlers and fails when they differ. `UPDATE_EXAMPLES=1 cargo test --locked -p ratatoskr-github-catalog-service --test repository_action_examples` writes them again.
- `GET /v1/capabilities` is described in [github-bus-and-capabilities](github-bus-and-capabilities.md#capabilities).

Errors use the shared error envelope:

| Code | Status | Retryable |
|---|---|---|
| `github.request.unauthenticated` | 401 | no |
| `github.request.invalid` | 400 | no |
| `github.repository.not_found` | 404 | no |
| `github.action.idempotency_conflict` | 409 | no |
| `github.action.in_progress` | 503 | yes |
| `github.provider.rate_limited` | 429 | yes |
| `github.provider.unavailable` | 503 | yes |
| `github.catalog.unavailable` | 503 | yes |

## Preview

`POST /v1/gh/repositories/preview`

- The URL must be exactly `https://github.com/<owner>/<repository>`. Credentials, a port, a query, a fragment, or a path to issues, pull requests, a tree, a blob or a release are refused before provider contact.
- The request uses the user's account when exactly one is connected. Otherwise it is anonymous. Both take a unit of the shared rate budget.
- The answer has the numeric id, the full name, the canonical URL, the description, the star count, the primary language, the account reference `github-account:<uuid>` and the available actions.
- Every member is always there. `description`, `primary_language` and `account_ref` are `null` when there is no value. `account_ref` is there exactly when `star` is offered.
- `star` is offered only when a connected account with a usable token may star: the classic scope `repo` or `public_repo`, or the permission `starring:write` as granted or unverified.
- A repository whose name differs from the requested one (a rename) is reported as not found.
- A preview writes nothing: no metadata, mode, policy or provider change. The one exception is a token that GitHub refuses; see [account credentials](account-credential-reconnect.md#a-refused-token).

## Actions

`POST /v1/gh/repositories/actions`

- A request names one action, the previewed target and an idempotency key. More than one action, or an unknown one, gives 400 `github.request.invalid`.
- The action decides about two more members. A missing or an unexpected one gives the same 400:

  | Action | `account_ref` | `confirmation_evidence_ref` |
  |---|---|---|
  | `metadata`, `track` | refused | needed |
  | `star`, `unstar` | needed | needed |
  | `untrack` | refused | refused, because it changes nothing outside Ratatoskr |

- `untrack` and `unstar` are not in the capability document and not in the preview: the released clients read both as closed lists. A client offers them when the [read routes](catalog-read-api.md) say `tracked` or `starred`. The target follows from `github_repository_numeric_id` and `full_name` there, and `account_ref` is in the account answer.
- The header `x-ratatoskr-session-kind`, which Edge sets, names the caller. The audit row of a star or an unstar has the source that belongs to it:

  | Session kind | Source |
  |---|---|
  | `telegram_mini_app`, also the session of the Telegram bot | `telegram` |
  | `browser` | `web` |
  | `device`, a phone or a browser extension | `device` |
  | `service` | `service` |
  | `api_token` | `api_token` |

- An action without this header or with another kind gives 401 `github.request.unauthenticated`, before any provider or database work. The preview does not read the header.
- The reference to the confirmation evidence is opaque. The service does not read the caller from it.
- The provider is not contacted when the evidence is missing or the action is unknown.
- `star` and `unstar` are also refused before provider contact for these accounts:
  - an account of another user or an unknown one. The answer says only that it is not authorized, and shows no detail of the account;
  - a disconnected account, or a service without a credential key;
  - an account whose token is known to lack the permission.
- A target whose numeric id or name no longer matches is refused as changed, and no later step runs.
- `metadata` and `track` never star the repository.

## Undo

- `untrack` ends the watch of the user. It makes no provider request, so it also works for a repository that has another name now or is gone. The numeric id alone finds the repository.
  - A star at GitHub, a star list and the watch of another user stay. An analysis request that is already queued or pending still ends as usual.
  - [Repository modes](repository-modes.md#the-end-of-a-track) says when the repository leaves the backup policy.
- `unstar` removes the star of the named account at GitHub. The local state follows in the same transaction as the audit row, before the answer. A [synchronization that ran at that time](star-snapshot.md#a-confirmed-write-during-a-run) does not bring the star back.
  - It first reads the repository at GitHub, because the write names it by its name. When the number and the name no longer belong together, the star step is `refused` with `target_changed` and nothing is written.
  - It does not end a watch.
- Neither deletes anything at Vault: a mirror and its snapshots stay in any case.

## Component results

- The answer reports metadata, provider star and desired backup separately. They run in that order. The aggregate is `succeeded` when at least one step succeeded and none failed or was refused, `partial` when at least one succeeded and another failed or was refused, and `failed` when none succeeded.
- `aggregate`, `metadata`, `provider_star` and `desired_backup` are always there. A step has a `status`: `succeeded` (`accepted` for the backup), `already_applied`, `refused`, `failed` or `skipped`. The last three also have a `reason`. The other statuses have no `reason`, not even `null`, because the contract does not allow one there.
- The answer to `untrack` also has `watch`: `succeeded` when the watch ended, `already_applied` when the user had none. No other answer has this member, because the released clients refuse an unknown one.
- For `unstar`, `provider_star` is `succeeded` when the star was removed and `already_applied` when the catalog held none. `metadata` is `skipped` with `not_applicable` for both undo actions.
- After an undo, `desired_backup` says what the policy holds for this user:
  - `accepted`: the repository or the user leaves the policy;
  - `skipped` with `still_held`: the user stays in the entry, because they star the repository, track it or have it in a star list. The read routes say which. The answer never speaks of another user;
  - `already_applied`: the user was not in the entry before.
- Otherwise a step is skipped only when a step it needs did not succeed, or when it does not belong to the action. An earlier success stands. The service never undoes a star because a later step failed.
- When GitHub does not confirm the star, the star is `failed` and the backup step is `skipped`.
- When GitHub confirms the star but the local write fails, the star is reported as succeeded and the backup step as failed.
- An accepted desired backup means that the policy change was accepted for publication. It never means that a backup exists, or that one ended.
- When the database fails during an `untrack`, nothing has changed. The answer is 503 `github.catalog.unavailable`, and the key is free again.

## Replay

- The result is stored per user and idempotency key. The same request again returns the stored result and does not repeat a confirmed star or unstar.
- The same key with another user, target, action or evidence reference gives 409 `github.action.idempotency_conflict`, whether the first request has ended or not.
- The same request while the first one still runs gives 503 `github.action.in_progress`. The caller tries again later with the same key and then gets the stored result.
- An action goes on when its caller leaves, and stores its result. A stop of the process waits for it within the [shutdown limit](service-foundation.md#operator-routes).
- An action that ends with an error of the table above stores nothing and gives the key back. A repeat runs it again.
- A process that dies, or a last write that fails, leaves the key claimed without a result. A repeat of the same request can take the claim 10 minutes after it was made. That is more than the four requests to GitHub can take with the longest timeout that the configuration allows. The former run can then no longer store a result.
- To run an action again is safe. The names, the metadata, the watch, the analysis request and the tracked mode are written once for the same state. A star or an unstar whose audit row exists is not sent again; without the row GitHub gets it again, which changes nothing there while the state is still the wanted one.
- When the last write of the stored result fails, the caller still gets the observed result.

Tests: `services/catalog/tests/repository_api.rs`, `services/catalog/tests/repository_action_examples.rs`, `services/catalog/tests/mutation_source.rs`, `services/catalog/tests/action_claims.rs`, `services/catalog/tests/undo_actions.rs`, `services/catalog/tests/live_repository_api.rs`. The last one starts the real listeners against a disposable PostgreSQL and a synthetic GitHub.
