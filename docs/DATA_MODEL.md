# GitHub Catalog data model

## Owned schema: `github_catalog.*`

- `github_accounts` with status and the granted, missing and unverified permissions, and encrypted `github_account_credentials`. Rate-limit state is held in memory.
- `repositories`, `repository_aliases` (with live/superseded status and redirect targets), owner/visibility/metadata revisions.
- `repository_metadata`, one current projection plus conditional-request validator, and `repository_metadata_revisions`, raw observed bodies pruned to a bounded recent window.
- `repository_profiles`, what GitHub last said about a repository, for the read routes. It is not the analysed source.
- `user_repositories`, when a repository entered the catalog of a user. It gives the listing a stable order and is deleted with the account.
- `repository_readme_blobs`, the exact README bytes under their SHA-256 digest.
- `sync_runs`, `sync_checkpoints`, and the staging tables `snapshot_items` and `list_snapshot_items`.
- `star_observations`, `current_star_state`, `star_watermarks`, `reconciliation_repairs`.
- `star_lists`, `star_list_memberships`, `star_list_membership_observations`.
- `repositories.mode`, `repository_watches`, `backup_policies` with its publication and feedback tables, `repository_analysis_requests` and `repository_analysis_links`.
- `mutation_audit`, `account_erasure_operations`, `outbox`, `inbox` (both in the form of
  `ratatoskr-service-runtime`) and
  `pending_sync_commands` (accepted sync commands that have no terminal report yet).
- `repository_action_attempts`, the owner-bound request fingerprint and exact safe terminal result used for action replay.

## Implemented tables

`repositories` and `repository_aliases` (implementation plan item 3): the provider numeric ID is unique; exactly one repository may hold an alias value live (`status = 'active'`) at a time, enforced by a partial unique index; superseded rows keep redirect history resolvable after renames, transfers, or name reuse. `repository_metadata` and `repository_metadata_revisions`: the projection carries description, language, stargazer count, topics, default branch, `pushed_at`, and the stored ETag; every distinct observed body appends one revision and history is pruned to the most recent window per repository.

Full star snapshots (item 4) use `sync_runs` (account reference, terminal status, failure reason, item statistics), `sync_checkpoints` (the next page to fetch after each durably processed page), and the per-run staging table `snapshot_items`; the authority swap promotes a completed snapshot into `current_star_state` - whose `starred_at` preserves the earliest established provider value - and appends evidenced unstars to `star_observations` in one transaction.

Incremental scans and scheduled reconciliation (item 5) extend the same tables in place: `sync_runs.mode = 'incremental'` marks windowed passes; `sync_checkpoints.boundary_starred_at` carries each checkpoint's smallest seen provider `starred_at`, restoring the ordering guard across resumed runs; `star_watermarks` holds one high-water mark per account, advanced only on durable success and re-anchored by a completed snapshot to its newest observation; `reconciliation_repairs` records one named action per drifted repository per completing run (`unstar_after_drift` for locally starred but absent, `restore_after_miss` for locally unstarred but listed again), keyed `(sync_run_id, repository_id)` so repetition cannot duplicate a repair. Command consumption claims deliveries through `inbox_events`, keyed by the platform command identity.

Native star-list snapshots (item 6) extend the schema in place as a peer authority: `sync_runs.mode = 'star_lists'` marks list runs with their own `lists_observed` and `removals` statistics; `sync_checkpoints.graphql_cursor` carries the Relay continuation token of cursor-paginated GraphQL enumeration; `list_snapshot_items` stages one flat row per observed membership per run. `star_lists` holds provider list identity keyed `(account_id, provider_list_id)` with tombstone state (`status`, `observed_removed_at`, `evidence_run_id`) instead of deletion. `star_list_memberships` is the current membership projection - `member`, `last_observed_at`, `observed_removed_at`, `evidence_run_id` - where rows persist across removals so every transition stays explainable; the provider supplies no per-item added-at, so membership timing is modeled purely as observation times. `star_list_membership_observations` is append-only evidence: one row per membership seen by a completed enumeration plus one row per evidenced removal, all bound to the completing run.

Repository modes and mutations (item 7) extend the schema in place: `repositories.mode` carries the `auto`/`tracked`/`ignored` vocabulary (null is unclassified), `github_accounts.granted_scopes` records observed provider scopes for capability enforcement, and `mutation_audit` is the append-only trail of every mode transition and provider mutation attempt - principal, calling source, target, outcome, detail, idempotency key - where only successful outcomes claim a key (partial unique index), failures never consume one, and refusals keep their account claim without a foreign key because the trail records claims rather than vouching for them.

Repository interaction API actions use `repository_action_attempts`. Its opaque
idempotency key is globally bound to one `user:<uuid>` owner and one complete
request fingerprint (target, mode, account, confirmation reference). A terminal
row contains the exact shared result JSON. An in-progress row contains no result;
a completed row must contain one. `claim_id` names the run that holds the key and
`claimed_at` when it took it, so that a repeat can take over the claim of a dead
process. This is replay authority, not provider-token or
Telegram callback storage.

Watches and Knowledge requests (item 9) replace the placeholder `repository_watches` with a
user-scoped `metadata_changed` policy, downstream action, enabled/paused state, and metadata-hash
checkpoint. `repository_analysis_requests` stores the immutable typed payload and its SHA-256
deduplication identity in `queued`, `pending`, `completed`, or `failed` state. A singleton dispatch
cursor paces only Catalog outbox delivery; it is not a Knowledge budget. `repository_analysis_links`
projects a matching completion's opaque result reference back to `(owner_ref, repository_id)`.

## Constraints

Repository provider ID is unique. Credentials are encrypted and excluded from events/logs. A snapshot becomes authoritative atomically only after complete enumeration. Observed timestamps are named honestly. Desired policy is versioned and distinct from Vault actual status. Cross-schema writes/foreign keys are forbidden.

Retention preserves audit and historical observations while respecting account disconnect, privacy deletion, and local backup retention policy.
