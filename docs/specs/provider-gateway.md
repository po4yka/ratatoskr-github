# Provider gateway

The only path from the catalog to GitHub's REST and GraphQL APIs: the origin, the limits of a request, conditional requests, and the shared rate-limit budget.

## Origin and transport

- `RATATOSKR__PROVIDER__BASE_URL` names the provider origin. The default is `https://api.github.com`. Only an HTTPS origin or a numeric loopback HTTP origin is accepted.
- Every request carries the `User-Agent` `ratatoskr-github-catalog/<version>`. GitHub rejects a request without one.
- The server, `connect-pat` and `reconnect-pat` all use this origin. No command names an origin of its own.
- The connect timeout is 5 s and cannot be configured. The timeout of a whole request is `RATATOSKR__PROVIDER__TIMEOUT_MS`: default 30000, allowed 1000 to 120000. A timeout is a transport error of the provider, not an answer.
- Redirects are never followed.

Tests: `crates/catalog/tests/provider_http.rs`, `crates/catalog/tests/config.rs`, `services/catalog/tests/operator_commands.rs`.

## Repository and README requests

- A stored ETag goes out as `If-None-Match`. A `304 Not Modified` is a separate outcome; no body is read.
- A `200` returns the decoded payload and the new validator.
- There are two forms of rename evidence. A permanent redirect gives the new `owner/name` and no payload. A `200` body whose full name differs from the requested alias gives the payload and the observed `owner/name`.
- A README has at most 1 MiB. A larger one is reported as too large and is not stored.

| Answer | Repository | README |
|---|---|---|
| 401 | token refused | not authorized |
| 403 | unauthorized | not authorized |
| 404 | not found | not found |

Tests: `crates/catalog/tests/provider_http.rs`, `crates/catalog/tests/readme_observations.rs`.

## Page sizes

- The starred listing uses pages of 100 with the media type `application/vnd.github.star+json`, which carries `starred_at`.
- The star-list query asks for 100 lists and for 100 items of each list.

## Rate-limit budget

- One budget exists per token reference, and every operation with that token shares it. It is updated from the provider's rate-limit headers.
- When the remaining allowance reaches the reserve floor of 1, requests are refused until the reset time. The refusal says when a request may proceed.
- `Retry-After` starts a cooldown. Requests are refused until it ends, even when the allowance is not used up.
- A budget that was never observed is not enforced.
- Provider errors carry no rate headers in this version, so a `403` or `429` answer does not update the budget.
- A token is never the key of a budget, and it is never logged or recorded.

## Parsing contract

- Synthetic GitHub payloads under `crates/catalog/tests/fixtures/` pin how provider fields map to catalog fields. The REST repository shape and the GraphQL star-list shape both have one: lists, items, continuation tokens and rate data must match exactly.

Tests: `crates/catalog/tests/fixtures_contract.rs`.
