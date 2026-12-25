# Catalog read API

The routes that show a user their own catalog: the repositories, the star lists and the GitHub account. Edge calls them for a user, on the listener that [repository-interaction-api](repository-interaction-api.md#boundary) describes.

| Route | Answer |
|---|---|
| `GET /v1/gh/repositories` | the repositories of the user, one page at a time |
| `GET /v1/gh/repositories/{id}` | one repository |
| `GET /v1/gh/lists` | the star lists, one page at a time |
| `GET /v1/gh/account` | the account and the state of its synchronization |

One answer of each route is in [docs/examples/catalog-read](../examples/catalog-read). A test produces them from the real handlers and fails when they differ. `UPDATE_EXAMPLES=1 cargo test --locked -p ratatoskr-github-catalog-service --test repository_reads` writes them again.

## Rules for every route

- The header `x-ratatoskr-user-id` names the user. Without it the answer is 401.
- The routes only read the database. They call neither GitHub nor Knowledge.
- An unknown parameter, a parameter given twice, a value outside its rule and a cursor that this service did not write give 400 `github.request.invalid`.
- An object of another user and a missing one give the same 404: `github.repository.not_found`, `github.list.not_found` or `github.account.not_found`.
- Errors use the shared envelope. A database failure is 503 `github.catalog.unavailable`, and may be tried again.
- A time is RFC 3339 in UTC with `Z`, without trailing zeros in the fraction. Every answer carries `Cache-Control: no-store`.
- A value that the catalog does not have is `null`. The field is always there.
- `full_name`, `description`, `language`, `login` and the names of lists are plain text from GitHub. They can contain markup, so a client escapes them.
- No answer has a credential, a local path or an error text of GitHub.

## Pages

- A listing answers `{"items": [...], "next_cursor": "..."}`. `next_cursor` is `null` on the last page.
- `limit` is 1 to 100, and 25 when it is missing. `cursor` is the `next_cursor` of the page before. Its content has no meaning for a client.
- A cursor stands for the time and the id of the last entry, not for an offset. A walk with the same filters shows each entry that stays in the listing once, also while a synchronization writes. An entry that arrives during the walk can be missing from it.
- A page of repositories and a page of lists are one query each. The filter `list_id` adds one that checks the list.

## Repositories

A repository belongs to the user while the user stars it, tracks it (an enabled watch) or has it in a star list. The metadata of a repository is shared between the users of the catalog; the relation, the lists and the analysis are those of the caller.

- The order is `added_at`, newest first, then the id. `added_at` is when the repository entered the catalog of the user: the time of the star at GitHub, or the time at which the service tracked it or saw it in a list. It stays the same while any of the three relations holds. A repository that lost all of them and came back gets a new time.
- `relation=starred` or `relation=tracked` and `list_id=<id>` narrow the listing. Both hold when both are given. A filter does not use an index of its own: the query reads the entries of the user in order until the page is full.
- `source_id` is the identity with which the facts of this service name the repository for Knowledge (`repository_id` in `evt.knowledge.repository_analysis.requested.v1`). Use it to look up the analysis.
- `description`, `language`, `stars`, `forks` and `pushed_at` are what GitHub said at `fetched_at`. They are `null` when only a star list named the repository. See [repository-metadata](repository-metadata.md#profile).
- `pushed_at` is the last push. GitHub gives no other time of a change that the catalog keeps.
- `analysis` is the newest analysis request of the user for this repository: `queued`, `pending`, `completed` or `failed`, with the failure code, the time of the request and the time of its end. It is `null` when there was none. It has no id of a request or a run.

## Star lists

A list has its id, its name, the number of its repositories and `first_observed_at`, when the catalog first saw it. The order is that time, newest first, then the id. A list that GitHub no longer has is not shown.

## Account

- `account_ref` is the value that a star action takes as `account_ref`, `github-account:<uuid>`. It is `null` unless `status` is `connected`.
- `status` is `connected` or `reauthorization_required`. The schema also knows `revoked`, which no code writes today.
- `missing_permissions` and `unverified_permissions` are described in [account-credential-reconnect](account-credential-reconnect.md).
- `syncs` has `full`, `incremental` and `star_lists`. Each is `null` until a run ended. A run that is still going, or paused by the rate limit, is not shown.
- `status` of a run is `completed`, `failed` or `cancelled`, and `ended_at` is its end. `last_completed_at` is the end of the last run that completed.
- `failure_code` says why the last run failed:

| Code | Meaning |
|---|---|
| `token_refused` | GitHub refused the token (`401`). The account then needs a new one |
| `access_refused` | GitHub refused the access (`403`), or a permission is missing |
| `provider_unavailable` | another failure of the request to GitHub, or an answer that cannot be used |
| `ordering_gap` | the listing was not in the order that an incremental scan needs |
| `list_too_large` | a star list has more items than one page; `failed_list_name` names it |

- `left_out` says what the last run did not bring up to date:

| Run | Completed | Failed or cancelled |
|---|---|---|
| `full` | nothing | `stars`, `removed_stars` |
| `incremental` | `removed_stars` | `stars`, `removed_stars` |
| `star_lists` | `empty_star_lists` | `star_lists` |

A star list without repositories is not recorded, so the catalog does not show it.

Tests: `services/catalog/tests/repository_reads.rs`, `crates/catalog/tests/user_catalog.rs`.
