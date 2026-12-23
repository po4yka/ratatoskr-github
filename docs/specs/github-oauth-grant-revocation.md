# OAuth grant revocation

How account erasure removes the authorization that a user gave to Ratatoskr's GitHub OAuth application. The result appears in the outcome of [account erasure](github-account-erasure.md).

## Credential provenance

- Each stored credential has the kind `pat` or `oauth`. An `oauth` credential also stores the client id of the application that issued it; a `pat` credential never does.
- The provenance is recorded when the credential is stored. It is not guessed from the form of the token.

## Application configuration

- `RATATOSKR__GITHUB_OAUTH__CLIENT_ID` and `RATATOSKR__GITHUB_OAUTH__CLIENT_SECRET` are set together or not at all. A partial pair stops the start; the error names the key and never the value.
- The client id has 1 to 255 ASCII letters, digits, `.`, `_` or `-`.
- The secret is redacted in debug output and never serialized. The access token, the secret and the provider's error body never reach a log, an error, an event or the erasure outcome.

## The revocation request

- Before the local deletion, the catalog calls `DELETE /applications/{client_id}/grant` with basic authentication and `X-GitHub-Api-Version: 2026-03-10`. This removes the whole grant, not one token.
- It does this only for an `oauth` credential whose client id is the configured one.

| Answer | Result |
|---|---|
| 204 | The grant is gone |
| 404 | The grant is gone only when `GET /user` with the same token answers 401. Any other answer, or a failed probe, leaves it unproven |
| 422, another status, or a timeout | Unproven |

- No request is made for a personal access token, for a token of another application, when the application or the encryption key is not configured, or when the credential cannot be decrypted. The result is unproven, because the owner must remove that access at GitHub.
- An unproven result gives `incomplete_external_grant_revocation`. The local credential is deleted in every case.

Tests: `crates/catalog/tests/account_erasure_revocation.rs`, `crates/catalog/tests/credentials.rs`.
