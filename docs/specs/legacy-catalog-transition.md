# Legacy catalog transition

How the retired service's GitHub data enters the catalog, and how the owner can judge whether it is safe to switch. `docs/cutover/legacy-github-catalog.md` is the runbook, and `docs/plans/import-legacy-data-and-cutover.md` lists the steps that remain.

## Source

- `RATATOSKR__LEGACY__SOURCE_DATABASE_URL` names a temporary PostgreSQL source. Every session on it is read-only. Nothing depends on it after the command ends.
- A preflight checks a fixed list of columns in `public.repositories` and `public.user_github_integrations`. The column `encrypted_token` is never read, copied or reported.
- The source label (`--source-id`) starts with a lower-case letter or digit and has at most 64 characters from `a-z`, `0-9`, `.`, `_` and `-`.

## Owner mapping

- `--owner-map` names a JSON file: an array of `legacy_user_id` and `owner_ref`, where the owner is a current `user:<uuid>`.
- A missing, duplicate or invalid entry stops the import before the first write.
- A Telegram id, a user name or a GitHub login never counts as an owner.

## Import

- `import-legacy` writes in one transaction. A repository needs its GitHub numeric id; the catalog never builds an identity from an alias.
- A conflict stops the whole import with `conflicting_source_data`, `alias_conflict` or `persistence`, and no catalog data is written. Only the run row in `legacy_import_runs` stays, with that code.
- The same import again adds no repository, observation, membership, account or policy.
- The source has no star time from GitHub. An imported star therefore stores `last_synced_at` as the observation time and marks the provider time as unknown. Without `last_synced_at` the time of the import is used. The import also clears a star time that the catalog already holds for that account and repository.
- A legacy list has only a name. It is stored as a claim in `legacy_list_claims`, never as a star list.
- Every imported account starts in `reauthorization_required` without a credential; see [account-credential-reconnect](account-credential-reconnect.md).

Tests: `crates/catalog/tests/legacy_import.rs`, `crates/catalog/tests/fixtures_contract.rs`.

## Shadow report

- `shadow-legacy` runs a full star snapshot and a star-list snapshot for each connected imported account. It compares the result with the imported evidence and stores a report with its SHA-256 digest.
- The report holds counts only. It contains no credential and no source data:
  - `accounts_reauthorization_required`
  - `full_snapshots_missing` and `list_snapshots_missing`, for accounts without a completed snapshot newer than their credential
  - `star_claims_mismatched`
  - `provider_star_times_unknown`
  - `list_claims_missing_from_provider`
- `cutover_reviewable` is true only when all counts are zero.
- The command never writes to the source, never treats absence there as authority, and never switches reads or writes.

Tests: `crates/catalog/tests/legacy_shadow.rs`.

## Cutover

- `cutover-readiness` prints the id and the digest of the newest clean report. It activates nothing, and no other command does.
- The owner approves one report digest. Reads are switched first, outside this repository. Writes need a stability window and a separate approval.
- A rollback disables catalog writes first and restores the previous reads. It deletes no catalog state, repeats no import and does not use the legacy source again.

Tests: `services/catalog/tests/operator_commands.rs`.
