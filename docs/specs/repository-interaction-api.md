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

- A request names the previewed target, the action (`metadata`, `track` or `star`), a reference to the confirmation evidence and an idempotency key. `star` also names the account.
- The header `x-ratatoskr-session-kind`, which Edge sets, names the caller. The audit row of a star has the source that belongs to it:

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
- `star` is also refused before provider contact for these accounts:
  - an account of another user or an unknown one. The answer says only that it is not authorized, and shows no detail of the account;
  - a disconnected account, or a service without a credential key;
  - an account whose token is known to lack the permission.
- A target whose numeric id or name no longer matches is refused as changed, and no later step runs.
- `metadata` and `track` never star the repository.

## Component results

- The answer reports metadata, provider star and desired backup separately. They run in that order. The aggregate is `succeeded` when at least one step succeeded and none failed or was refused, `partial` when at least one succeeded and another failed or was refused, and `failed` when none succeeded.
- `aggregate`, `metadata`, `provider_star` and `desired_backup` are always there. A step has a `status`: `succeeded` (`accepted` for the backup), `already_applied`, `refused`, `failed` or `skipped`. The last three also have a `reason`. The other statuses have no `reason`, not even `null`, because the contract does not allow one there.
- A step is skipped only when a step it needs did not succeed, or when it does not belong to the action. An earlier success stands. The service never undoes a star.
- When GitHub does not confirm the star, the star is `failed` and the backup step is `skipped`.
- When GitHub confirms the star but the local write fails, the star is reported as succeeded and the backup step as failed.
- An accepted desired backup means that the policy change was accepted for publication. It never means that a backup exists.

## Replay

- The result is stored per user and idempotency key. The same request again returns the stored result and does not repeat a confirmed star.
- The same key with another user, target, action or evidence reference gives 409 `github.action.idempotency_conflict`, whether the first request has ended or not.
- The same request while the first one still runs gives 503 `github.action.in_progress`. The caller tries again later with the same key and then gets the stored result.
- An action goes on when its caller leaves, and stores its result. A stop of the process waits for it within the [shutdown limit](service-foundation.md#operator-routes).
- An action that ends with an error of the table above stores nothing and gives the key back. A repeat runs it again.
- A process that dies, or a last write that fails, leaves the key claimed without a result. A repeat of the same request can take the claim 10 minutes after it was made. That is more than the four requests to GitHub can take with the longest timeout that the configuration allows. The former run can then no longer store a result.
- To run an action again is safe. The names, the metadata, the watch, the analysis request and the tracked mode are written once for the same state. A star whose audit row exists is not sent again; without the row GitHub gets it again, which changes nothing there while the repository is still starred.
- When the last write of the stored result fails, the caller still gets the observed result.

Tests: `services/catalog/tests/repository_api.rs`, `services/catalog/tests/repository_action_examples.rs`, `services/catalog/tests/mutation_source.rs`, `services/catalog/tests/action_claims.rs`, `services/catalog/tests/live_repository_api.rs`. The last one starts the real listeners against a disposable PostgreSQL and a synthetic GitHub.
