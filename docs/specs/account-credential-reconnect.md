# Account credentials

How a GitHub account gets a working credential again, and how credentials are stored. The operator runs the command for the account holder.

## Account states

An account is `connected`, `reauthorization_required` or `revoked`. An imported account starts as `reauthorization_required` and has no credential. Synchronization and provider writes are refused until it is connected.

## Reconnecting

- `reconnect-pat <account-uuid>` reads a replacement personal access token from standard input. A token on the command line is refused before any contact with GitHub, and the diagnostic does not repeat it.
- The catalog checks the token with `GET /user` before it changes anything. The granted scopes come from the header `x-oauth-scopes`.
- Only an account in `reauthorization_required` can be reconnected. In one step the catalog stores the GitHub user id, the login, the scopes and the encrypted credential, and sets the account to `connected`.
- When GitHub refuses the token, the account stays as it was and no credential is stored.

Planned: refuse a token whose GitHub user id differs from the one that was imported. Today the verified id replaces the imported one.

Tests: `crates/catalog/tests/credentials.rs`, `services/catalog/tests/operator_commands.rs`.

## Storage

- `RATATOSKR__CREDENTIALS__ENCRYPTION_KEY_HEX` (64 hexadecimal digits) and `RATATOSKR__CREDENTIALS__KEY_VERSION` (1 to 64 letters, digits, `.`, `_` or `-`) are set together or not at all.
- A credential is encrypted with AES-256-GCM and a 12-byte nonce. The account id is bound to the ciphertext, so a row cannot be moved to another account.
- Each credential stores the key version that encrypted it. After a new key is configured, new credentials use it, and older ones stay recognizable by their version.
- Plaintext, ciphertext, authorization headers and key material never appear in a log, a report, an error, an event, a fixture or serialized configuration.

Tests: `crates/catalog/tests/credentials.rs`, `crates/catalog/tests/config.rs`.
