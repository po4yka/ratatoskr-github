# Ratatoskr GitHub

`ratatoskr-github` is the GitHub Catalog bounded context for Ratatoskr. It records what repositories a user has starred or chosen to track, preserves GitHub metadata and list membership, coordinates repository analysis, and publishes the desired backup state consumed by Git Vault.

> **Status:** a Rust service runs locally with strict configuration, structured process telemetry, operator health routes (`/live`, `/ready`, `/metrics`, `/version`), stable repository identity and star/list synchronization, encrypted replacement-PAT storage, audited repository modes and provider mutations, and desired-backup-policy publication. A separate loopback domain listener serves Edge-authenticated repository preview and confirmed `metadata`/`track`/`star` actions with durable replay and component-level partial results. The service takes part in the fleet bus: an outbox relay, three supervised result consumers and the dispatch loops run under its own narrow NATS identity, and a bearer-authorized byte route serves stored README bytes to Knowledge. A `track` action registers a metadata-delta watch, a periodic observer re-evaluates watched repositories, and the resulting repository-analysis requests reach Knowledge. Every provider call is time-bounded. An internet-facing API remains planned.

> [!IMPORTANT]
> **Ratatoskr is in development.** No database holds data that has to survive a schema change.
> While this status holds, these two rules replace what the documents below plan:
>
> - the API and the database keep their first version. There is no `v2` and no later major
>   version.
> - the database has no migrations. One schema definition exists, and a schema change edits it in
>   place.
>
> Only the repository owner changes this status.

## Role in Ratatoskr

This service answers questions such as:

- Which GitHub accounts are connected?
- Which repositories are currently starred?
- When was a star first observed?
- Which native GitHub star lists contain a repository?
- Which repositories are explicitly tracked without being starred?
- Which README or metadata version was last seen?
- Which repository changes should trigger analysis or notifications?
- What backup policy should Git Vault converge toward?

It does **not** execute `git clone`, manage local disk paths, create bundles, retain LFS objects, or verify restores. Those responsibilities belong to `ratatoskr-vault`.

## Core responsibilities

- GitHub account connection through fine-grained PAT or OAuth where appropriate;
- encrypted credential lifecycle and scope auditing;
- repository identity and mutable aliases;
- starred-repository synchronization;
- incremental scans bounded by a watermark, full-snapshot reconciliation, and observed unstars;
- native GitHub star-list synchronization;
- repository metadata, languages, topics, README metadata, and content hashes;
- manual repository tracking;
- explicit star and list mutations with user consent;
- repository watch policies;
- desired backup policies;
- requests for versioned repository analysis in `ratatoskr-knowledge`;
- provider rate-limit and reauthorization state;
- audit and operation events.

## Repository identity

GitHub's numeric repository ID is the stable upstream identity. `owner/name`, canonical URL, and clone URL are mutable aliases and must not serve as the primary key.

A repository may be:

- manually indexed for metadata;
- explicitly tracked for backup;
- starred through GitHub;
- both manually tracked and starred;
- renamed or transferred;
- archived, deleted, made private, or no longer accessible.

The local model converges these observations on the stable GitHub ID rather than creating duplicate records.

## Current foundation schema

The service owns a `github_catalog.*` PostgreSQL schema. Its tables encode the
identities and constraints already decided by the bounded context:

```text
github_accounts
github_account_credentials
repositories
repository_aliases (live/superseded/released status, redirect history)
repository_metadata
repository_metadata_revisions
repository_readme_blobs
sync_runs
sync_checkpoints
snapshot_items
list_snapshot_items
star_observations
current_star_state
star_watermarks
reconciliation_repairs
star_lists
star_list_memberships
star_list_membership_observations
repository_watches
repository_analysis_requests
repository_analysis_dispatch_cursor
repository_analysis_links
backup_policies
backup_policy_publication_cursor
backup_policy_publications
backup_policy_feedback
mutation_audit
repository_action_attempts
account_erasure_operations
legacy_import_runs
legacy_import_accounts
legacy_import_repository_records
legacy_list_claims
legacy_shadow_reports
outbox_events
inbox_events
```

Repository identity, aliases, metadata projection with conditional requests,
per-token rate-limit accounting, bounded revision history, encrypted replacement
credentials, action replay, and mutation auditing are implemented. The OAuth authorization flow and
rate-limit persistence remain planned.

Typical repository metadata includes:

- GitHub ID;
- owner and name aliases;
- canonical and clone URLs;
- description and homepage;
- default branch;
- primary and detailed language data;
- topics;
- star, fork, and watcher counts;
- license identifier;
- archived/fork/template/private flags;
- creation and push timestamps;
- README ETag, hash, and blob reference;
- metadata content hash;
- first and last observation timestamps.

README bytes are stored once under their SHA-256 digest in `repository_readme_blobs`, and a bounded window of raw repository bodies is kept in `repository_metadata_revisions`. Events carry a reference to the bytes, never the bytes.

## Star synchronization

GitHub star synchronization uses two complementary modes.

### Incremental scan

- fetch starred repositories ordered by `starred_at` descending (`sort=created&direction=desc`);
- ingest exactly the items strictly newer than the account's persisted high-water mark, upserting identity and star state without touching anything else;
- stop once an item at or below the watermark proves the rest of the listing was already covered, or when the provider reports exhaustion;
- advance the watermark to the oldest ingested timestamp only after durable success; a completed full snapshot re-anchors it to its newest observation;
- never infer an unstar from an incomplete listing;
- treat a missing or unparsable `starred_at`, or any increase in the `starred_at` sequence across pages - including across a resumed run, whose ordering boundary travels in the checkpoint - as a gap: the run fails with the reason recorded and a full rescan is required;
- defer to a full snapshot when no baseline exists yet.

### Full snapshot

- periodically enumerate the complete starred-repository set;
- record the successful snapshot boundary;
- only after the complete traversal, mark previously starred but absent repositories as no longer starred;
- preserve the time as `observed_unstarred_at`, because the exact upstream removal time may be unknown;
- record each drift repair explicitly - `unstar_after_drift` for locally starred but absent, `restore_after_miss` for locally unstarred but listed again - inside the same atomic swap transaction, keyed so repeating reconciliation on converged state records nothing and changes nothing.

The central invariant is:

> Absence from a partial scan proves nothing. Only a successful full snapshot can establish removal.

This protects the catalog from false unstars caused by pagination errors, rate limits, transient authorization failures, or interrupted jobs.

### Scheduled synchronization

Synchronization runs on a schedule owned by the platform scheduler. The scheduler publishes this service's sync commands to `cmd.github.sync.requested.v1` using the platform command grammar (see platform ADR-0005 and the scheduler architecture notes); the catalog validates the envelope strictly, claims the command durably in `inbox_events` keyed by the command identity so at-least-once redelivery performs no second effect, dispatches the payload's requested mode (`incremental` by default, `full` for periodic reconciliation), and escalates an ordering gap into an immediate full rescan.

This service implements no registration API. Schedules are registered through the mechanism platform documents: an operator inserts disabled rows into platform's schedule table following platform's published statement form (see `ratatoskr-platform/deploy/README.md`, "Registering a schedule"), then enables them explicitly. This repository's two schedules:

```sql
-- Frequent incremental sync (every 5 minutes), created disabled.
insert into operations.schedules
    (owner_user_id, subject, payload, schedule_expression, enabled)
values
    (<user uuid>, 'github.sync.requested.v1', '{"account": "<github-login>"}',
     '0 */5 * * * *', false);

-- Periodic full reconciliation (daily at 04:30), created disabled.
insert into operations.schedules
    (owner_user_id, subject, payload, schedule_expression, enabled)
values
    (<user uuid>, 'github.sync.requested.v1', '{"account": "<github-login>", "mode": "full"}',
     '0 30 4 * * *', false);

-- Enable both after verification.
update operations.schedules set enabled = true
where subject = 'github.sync.requested.v1' and owner_user_id = <user uuid>;
```

Column names follow platform's documented schema; if platform's statement form changes, platform's documentation wins over this example.

## Native star lists

GitHub star lists are provider-owned organization, separate from Ratatoskr collections and tags.

The service mirrors:

```text
star_lists
star_list_memberships
```

Lists are read through GitHub GraphQL only - REST v3 offers no list endpoints - via `User.lists` with each list's item connection requested inline. Enumeration pages stage durably under cursor checkpoints, and one atomic transaction promotes a completed enumeration into list authority: renames propagate, staged pairs become members, absent pairs become evidenced removals, and lists that vanished upstream are tombstoned with an inferred observation time instead of deleted.

The same invariant governs lists as stars:

> Absence from a partial enumeration proves nothing. Only a successful complete enumeration can establish membership removal or a removed list.

A list whose membership exceeds one provider page is a truncated enumeration: the run fails naming the truncated list and authority stays untouched. The provider supplies no per-item added-at timestamp, so membership timing records observation times only. Membership diffs are recorded as append-only observations bound to the completing run, so repeating reconciliation on converged state adds confirmations but no second removal evidence.

List reconciliation is independent from the star snapshot: every handled sync command refreshes both authorities and reports each outcome separately, so a list-sync failure never invalidates an otherwise successful star snapshot and vice versa. Star state and list state are independent dimensions - starred but unlisted, listed but unstarred, listed but never star-observed, and every other combination are representable and truthful; a list snapshot never creates, alters, or removes any star state.

Native list membership is treated as derived upstream state. Local Ratatoskr collections remain owned by the appropriate product context and must not be overwritten by GitHub reconciliation.

## Adding repositories

The API and Telegram flows preserve three distinct modes:

| Mode | Local catalog | GitHub star | Git backup |
|---|---:|---:|---:|
| `metadata` | Yes | No | No |
| `track` | Yes | No | Yes |
| `star` | Yes | Yes | Desired policy accepted |

A pasted GitHub URL is preview-only until a caller submits one confirmed action.
External writes require an opaque confirmation-evidence reference and an
idempotency key; the service also rechecks user/account ownership and scope.

The operation runs in increasing order of user-visible commitment:

1. fetch and store metadata;
2. optionally star the repository;
3. accept desired backup state when the selected mode requires it.

A later failure does not roll back an earlier successful external action. Responses report truthful partial success with warnings rather than pretending the entire workflow was atomic.

## Backup policy

GitHub Catalog stores desired state; Git Vault owns actual storage state.

Catalog uses `ratatoskr-backup-contracts` at the immutable revision that `Cargo.toml` pins. A durable trailing debounce coalesces mode/star-governance changes, then atomically writes an immutable policy version and a complete `cmd.vault.backup_policy.apply_requested.v1` command envelope to the outbox. Vault feedback arrives as `evt.vault.backup_policy.acknowledged.v1`; accepted means only that Vault accepted the requested policy version, not that a mirror, retention action, or restore succeeded.

Policy levels:

```text
none
metadata_only
git_mirror
git_mirror_with_lfs
complete_archive
```

Additional policy attributes may include:

```text
pinned
retention_policy
include_wiki
include_releases
include_issues
offsite_required
```

Policy changes publish the command:

```text
cmd.vault.backup_policy.apply_requested.v1
```

Catalog never inspects Vault's filesystem or writes its database. Vault reports convergence and verification through contracts.

## Repository analysis

Repository analysis belongs to `ratatoskr-knowledge`.

A request originates only from a user-owned metadata-delta watch. A `track` action registers a watch for the acting user with an unevaluated baseline, so tracking a repository queues its first analysis request; `metadata` and `star` register no watch. Whenever a fresh repository body is recorded, by an action or by the periodic observer, Catalog fetches the README, stores its bytes under their SHA-256 digest and evaluates every enabled watch: a changed repository (its attributes or its README) queues one request per watch owner, an unchanged one queues none. The request carries a `BlobRef` to the stored README, or the real reason it is absent (`not_found`, `not_authorized`). The dispatcher then writes the event:

```text
evt.knowledge.repository_analysis.requested.v1
```

Knowledge answers with `evt.knowledge.repository_analysis.completed.v1` or `evt.knowledge.repository_analysis.failed.v1`. Every outbox row stores the complete canonical envelope under its class-prefixed subject, and the envelope id is the row id.

Knowledge returns a versioned result containing purpose, technology stack, architectural summary, concepts, use cases, target audience, maturity, dependencies, confidence, and hallucination-risk fields. Catalog stores only the accepted analysis reference and user-facing projection required for its API.

Changes to star lists or backup policy do not by themselves change repository content and must not trigger expensive reanalysis.

## Deployment

A deployable example of every setting this service needs is `deploy/systemd/github.conf.example`; a test loads it through the service's own configuration loader.

**PostgreSQL.** The target runs one PostgreSQL on port 5432 with one database, `ratatoskr`, created by `ratatoskr-platform`'s `deploy/postgres/01-database-and-roles.sql`, and every service connects to it as its own role. This service's role is `ratatoskr_github`: a PostgreSQL administrator runs `deploy/postgres/role.sql` after the Platform file and before the first start, then sets the password with `\password ratatoskr_github`. The role may connect and create, owns nothing else, and the service keeps its tables in the `github_catalog` schema. The example's `RATATOSKR__STORAGE__DATABASE_URL` is `postgres://ratatoskr_github:CHANGE-ME@127.0.0.1:5432/ratatoskr`. The database on port 5435 in `compose.yaml` and `DEVELOPMENT.md` is the development database only.

## Fleet bus

The process connects to the fleet NATS broker when `RATATOSKR__BUS__URL` is set. Without it the service still serves its API and queues outbox rows, but nothing relays them.

```text
RATATOSKR__BUS__URL=nats://127.0.0.1:4222
RATATOSKR__BUS__NKEY_SEED_PATH=/etc/ratatoskr/github.nkey
```

The service connects with the inbox prefix `_INBOX_github` and its identity may subscribe to nothing else, so it cannot read another service's JetStream deliveries. The seed is read from the absolute path at runtime and never logged. A non-loopback broker must use `tls://` and an identity. The identity's permissions are the GITHUB stanza in `deploy/nats/identity.conf`, a byte-equal copy of the stanza in the single reviewed ACL held by `ratatoskr-platform`.

Edge provisions the three durables this service consumes on `ratatoskr_events`, and the service verifies them at startup and never creates one: `ratatoskr_github_analysis_completed` (`evt.knowledge.repository_analysis.completed.v1`), `ratatoskr_github_analysis_failed` (`evt.knowledge.repository_analysis.failed.v1`) and `ratatoskr_github_policy_acknowledged` (`evt.vault.backup_policy.acknowledged.v1`), each explicit-ack with a 30 s ack wait. It publishes `evt.knowledge.repository_analysis.requested.v1` and `cmd.vault.backup_policy.apply_requested.v1`. When the relay, a consumer or the broker connection stops before an orderly shutdown, readiness goes false and the process exits non-zero. A relay that keeps running but cannot publish also turns readiness off: when a pass attempted a publish, one failed, and the oldest unpublished row has three failed attempts or is older than 300 seconds, `/ready` answers 503 with `{"failing":["bus_publish"]}` until a pass leaves nothing stuck; the relay itself never stops. An envelope larger than the broker's `max_payload` minus 1 KiB can never be published, so its outbox row is marked `undeliverable_at` with `payload_too_large` and never counts against readiness. A publish that times out is indistinguishable from a denied one: check the NATS server log for a `Publish Violation`.

Knowledge reads README bytes over the loopback domain listener:

```text
GET /internal/v1/readme-blobs/{sha256_hex}
Authorization: Bearer <RATATOSKR__INTERNAL__READER_SERVICE_SECRET>
```

It answers 200 with the stored bytes and `X-Content-SHA256`, 401 without the secret, and 404 for an unknown digest. The route is not mounted while the secret is unset, and Edge never routes to it.

## Repository watches

The implemented watch is the metadata-delta analysis watch: one per user and repository, registered by a `track` action. It is registered with one of two baselines. `Current` stores the repository's present metadata revision as its checkpoint, so registration never analyses old state; `Unevaluated` stores none, so the first evaluation queues an analysis request (this is what `track` uses). Later changes of the repository's attributes or README queue a deduplicated request.

A periodic observer keeps watches current. Every `RATATOSKR__WATCH__OBSERVE_INTERVAL_SECONDS` (default 3600, `0` disables it, at most 604800) it observes at most `RATATOSKR__WATCH__BATCH` (default 10, 1 to 100) repositories that have an enabled watch, least recently attempted first (a repository that cannot be read rotates behind the others), with unauthenticated provider access and its own rate-limit budget; a withheld budget ends the pass. The first pass runs within five seconds of boot, and every observation, including one answered 304, evaluates the watches from the stored revision, so an evaluation lost to a crash is repaired by the next pass. The observer runs only while a fleet bus is configured, supervised beside the relay.

A watch policy may later also monitor, and these remain planned:

- new releases;
- newly opened issues;
- repository archival or deletion;
- default-branch or visibility changes;
- selected activity thresholds.

Watch synchronization stays bounded by account rate limits.

## Credentials and authorization

Credentials are owned exclusively by this service.

Requirements:

- encrypted access tokens with versioned key rotation;
- no token values in logs, traces, API responses, or events;
- precise recording of granted scopes and account identity;
- support for reauthorization and explicit revoke;
- separate consent for mutations;
- provider error classification;
- rate-limit reset persistence;
- bounded concurrency and conditional requests.

A fine-grained token with minimal repository access is preferred where it satisfies the use case. OAuth credentials remain behind the same account-connection boundary.

An operator creates the account of a Ratatoskr user with `connect-pat <user-uuid>` and replaces its token with `reconnect-pat <account-uuid>`. Both read the token from standard input and print which permissions it lacks. [Account credentials](docs/specs/account-credential-reconnect.md) lists the smallest set of permissions and what a fine-grained token cannot do.

### OAuth grant-revocation configuration

GitHub Catalog can revoke an OAuth application's grant during account erasure
only when this service has both of the following deployment settings:

```text
RATATOSKR__GITHUB_OAUTH__CLIENT_ID=<GitHub OAuth app client ID>
RATATOSKR__GITHUB_OAUTH__CLIENT_SECRET=<service secret reference>
```

Set both values or neither: partial configuration fails startup. The client ID
is a non-secret application identifier; the secret reference must resolve only
inside GitHub Catalog to `RATATOSKR__GITHUB_OAUTH__CLIENT_SECRET`. Do not place
either setting in browser, Platform, event, telemetry, or user-token
configuration. On an OAuth credential issued by another app, a PAT, a missing
OAuth configuration, or a provider error, local erasure still proceeds and the
acknowledgement truthfully reports incomplete external grant revocation.

GitHub's reference documents only 204 and 422 for the grant deletion. The revocation counts as verified on a 204, or on a 404 only when `GET /user` with the same access token then answers 401 (the token is dead, so the grant is gone); a 404 followed by any other probe answer or a probe failure, a 422 and every other status are incomplete.

Telegram, Platform, Knowledge, and Vault never receive the plaintext GitHub token.

Every call to GitHub is bounded by a 5 second connect timeout and a whole-exchange timeout, `RATATOSKR__PROVIDER__TIMEOUT_MS` (default 30000, 1000 to 120000). A call that exceeds its bound fails as a transport error, so a stalled provider cannot hang previews, actions or account erasure.

## Commands and events

Expected contracts include:

```text
github.account.connected.v1
github.account.reauth_required.v1
github.sync.requested.v1
github.sync.completed.v1
github.repository.observed.v1
github.repository.changed.v1
github.repository.star_requested.v1
github.repository.starred.v1
github.repository.unstar_observed.v1
github.star_lists.reconciled.v1
github.backup_policy.changed.v1
```

All consumers are idempotent under at-least-once delivery. Commands that can mutate GitHub require a user principal, explicit authority, and idempotency key.

## API surface

The public client reaches this service through `ratatoskr-platform`. Planned use cases include:

- connect, inspect, and revoke a GitHub account;
- list and filter catalog repositories;
- inspect repository details and analysis status;
- add a repository in `metadata`, `track`, or `star` mode;
- manage native star lists where authorized;
- configure watch and backup policies;
- trigger a manual sync;
- inspect sync, rate-limit, and reauthorization status.

Internal provider details are not exposed as stable public contracts.

## Security invariants

1. GitHub credentials remain inside this bounded context.
2. A pasted repository URL never implies consent to star or change provider state.
3. Every mutation is explicit, authenticated, idempotent, and audited.
4. Partial listings never establish removal.
5. Manual `pinned` backup intent is never erased by later star-state changes.
6. Catalog does not execute Git or access Vault storage.
7. Private repository metadata is protected by the same tenant and access boundary as its credential.
8. Provider response data is treated as untrusted input.

## Observability

The operator listener exports:

```text
github_catalog_process_info
github_catalog_outbox_publications_total{outcome="published|failed"}
github_catalog_outbox_undeliverable_total{class="payload_too_large"}
```

Sync, snapshot, rate-limit, mutation, and analysis metrics remain planned with the behavior that
would emit them.

## Non-goals

- Bare mirrors, bundles, LFS, disk paths, retention, or restores.
- General Git hosting.
- LLM execution or vector search.
- Ratatoskr collection ownership.
- Automatic provider mutations without explicit user consent.
- Treating repository names as stable identities.
- Inferring exact unstar timestamps when GitHub does not provide them.

## Implementation plan

The authoritative sequence is [`docs/IMPLEMENTATION_PLAN.md`](docs/IMPLEMENTATION_PLAN.md). Items 1 and 3 (service foundation; repository identity and metadata), item 4 (full star snapshots with atomic authority, checkpoints, and evidenced unstars), item 5 (watermark-governed incremental scans with gap-forced rescans, recorded drift repairs, and consumption of the platform-scheduler sync command by the library), item 6 (native star-list snapshots over GraphQL with atomic list authority, evidenced membership observations, tombstones, and truncation refusal), item 7 (repository modes with validated audited transitions, plus consent-carrying idempotent star/list mutations under an authorization context with truthful partial-success reporting), item 8 (desired backup policy publication to Vault) and item 9 (metadata-delta watches and analysis requests) are implemented. Item 2 is partly implemented: replacement PATs and OAuth tokens are stored encrypted with recorded scopes, and OAuth grant revocation runs during account erasure, but the OAuth PKCE authorization flow is planned. Item 10 has the `import-legacy`, `shadow-legacy` and `cutover-readiness` operator commands; the cutover itself is an operator decision that has not been taken.

## Workspace integration

The `ratatoskr-workspace` repository pins this repository as the `repos/github` submodule together with compatible Contracts, Platform, Knowledge, Vault and the other service commits, and its harness checks the pinned snapshot: port allocation (this service binds 8092 for the domain listener and 9095 for the operator listener), the Edge upstream list, the single reviewed NATS ACL against this repository's `deploy/nats/identity.conf`, and the fixed JetStream durables this service verifies. Those checks read manifests and configuration; they do not start this service. Cross-service evidence, an end-to-end run of the GitHub flow against Edge, Knowledge and Vault on a real broker and database, comes from the workspace's native smoke and has not run yet, so nothing here claims it. Cross-repository changes are coordinated through changesets; this repository remains independently buildable and testable.

## Project status

Implemented and gated by CI: the process foundation (strict configuration, telemetry, operator health routes, one owned schema); repository identity and metadata; full snapshots, incremental scans and native star-list snapshots; repository modes with audited transitions; authorized idempotent star and list mutations with partial-success outcomes; encrypted PAT and OAuth credential storage with the `connect-pat` and `reconnect-pat` operator commands; the Edge-authenticated domain API (`/v1/capabilities`, repository preview and the confirmed `metadata`/`track`/`star` actions with durable replay); the bearer-authorized internal route that serves stored README bytes to Knowledge; watches, where a `track` action registers a metadata-delta watch and a periodic observer re-evaluates watched repositories; desired backup policy publication to Vault; time-bounded provider calls; and the fleet bus, where an outbox relay publishes `evt.knowledge.repository_analysis.requested.v1` and `cmd.vault.backup_policy.apply_requested.v1` and three supervised consumers read the Knowledge and Vault results under this service's own NATS identity and inbox prefix. Account erasure, including OAuth grant revocation, is implemented as a library operation with tests.

Not implemented: live consumption of `cmd.github.sync.requested.v1` over the bus (the library handles the command, and no bus consumer delivers it), the NATS transport of account erasure, the OAuth PKCE authorization flow, and an internet-facing API. Sections above that describe those parts are planned architecture, not behavior.
