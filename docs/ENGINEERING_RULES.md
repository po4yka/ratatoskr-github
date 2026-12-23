# GitHub Catalog engineering rules

This file holds the detailed rules that `AGENTS.md` points to. Read the section for the subsystem
you change. The numbered invariants in `AGENTS.md` apply everywhere and are not repeated here.

## Synchronization

### Repository identity

- A primary key is a Ratatoskr identifier. The GitHub numeric ID is a separate unique column, and it is
  a primary key only where it is modelled as a namespaced value.
- A fork keeps its own repository ID. URLs are derived or observed attributes.
- Case normalization must not merge two provider identities.
- A deleted or unavailable repository keeps its tombstone and history where policy requires it.
- Tests cover rename, transfer, deletion, restoration and alias collision.

### Stars and snapshots

- A star and a repository are different entities. Keep the repository identity, the current star
  state per account, and the append-only observations apart.
- Store the provider's `starred_at` only when GitHub supplied it. Store the observation time and the
  source run beside it.
- Frequent incremental scans discover additions and updates up to a high-water mark. A periodic full
  snapshot enumerates the authoritative set. `ARCHITECTURE.md` sections 7.2 and 7.3 give the
  algorithm.
- The completion of a run and the authority that it gains commit in one transaction.

### Star lists

- A native GitHub star list is not a Ratatoskr collection. Local tags and collections stay outside
  this bounded context unless a contract projects them.
- Keep the provider list identity and the owning account. Reconcile lists and memberships separately
  from the star listing.
- A list membership does not change the star state, unless GitHub's semantics establish it.

## Accounts and credentials

- Support only an authentication mode that has a design. Replacement personal access tokens and
  stored OAuth tokens have one today.
- Record the granted scopes, the expiry or refresh metadata, the provider account ID and the
  connection status.
- Request the minimum read scopes by default. Request a write scope only for an explicit star or
  list feature.
- Reauthorization and a scope downgrade are explicit account states.
- Audit every credential change.
- Store a provider error only in restricted diagnostics, after redaction. A user sees a stable
  internal code.
- Do not log an auth header, an OAuth device code or private repository content.

## Provider requests

- Keep provider API types inside the adapters, and normalize them before they enter domain state.
- Use conditional requests where GitHub supports them. `304 Not Modified` means that the known body
  or revision still applies; it is not empty content.
- Keep repository metadata revisions apart from star observations. Record visibility, archive or
  deletion status, default branch, topics, license and timestamps with clear authority.
- Do not fetch an expensive secondary resource on every star scan.
- Honor the primary and secondary rate limits, `Retry-After` and the reset time. Keep the rate-limit
  headers and request IDs that scheduling and diagnosis need.
- Bound concurrency per account and globally. Backoff and circuit breakers know the account and the
  provider. Serialize account mutations, so that two writes do not conflict or trigger a secondary
  limit.
- Classify an error as transient, permanent, auth or scope, rate limit, validation, or provider
  unavailable.

## Modes and external writes

- `star` may also request a backup. `track` never stars.
- The provider mutation, the catalog upsert, the list filing, the backup policy update and the
  analysis request are independent steps. The result reports each one, for example: star succeeded,
  list filing failed, backup request accepted, analysis queued.
- A retry needs an idempotency key or evidence before it touches an external step again.
- A provider mutation change documents the scope that it needs.

## Policy, watches and analysis

### Desired backup policy

- The policy levels are `none`, `metadata_only`, `git_mirror`, `git_mirror_with_lfs` and
  `complete_archive`. Further attributes, such as a retention reference, wiki, releases, issues or
  an offsite requirement, are desired state too.
- Publish the complete desired state, not a sequence of Git commands. Include the policy version and
  the correlation and idempotency metadata.
- Read Vault's status only through contracts and projections.

### Watches

- A watch names its repository, trigger, schedule or conditions, enabled or paused state, downstream
  action and last evaluated checkpoint.
- A scheduler may ask for an evaluation. This service owns the provider queries and the meaning of
  the watch. Do not turn watches into a general automation engine.

### Repository analysis

- A request carries the repository ID, the README or content reference with its hash, and the wanted
  contract version. Knowledge owns the result, and the catalog stores only its reference and status.
- Private repository content needs an explicit policy and authorization before it goes to Knowledge or
  a model provider.
- Do not wait for an analysis inside a synchronization transaction.
- Do not put repository-analysis JSON into a generic article summary schema.

## Persistence and messages

- Store a raw provider payload, when it is kept, apart from the normalized projections.
- Uniqueness constraints enforce account, repository and list identity.
- An event is a fact and a command requests work. A payload carries stable references and redacted
  metadata, never a full private provider response.
- Every message type is versioned by its contract. `INTERFACES.md` lists the subjects in use.
- Database and network roles have the least privilege they need.
- A legacy import maps data into this model. Do not port the legacy Python class graph.

## Telemetry

Telemetry covers, where the behaviour exists:

- sync duration, pages and items; incremental or full mode; snapshot completeness and authority;
- additions, updates and removals;
- rate-limit remaining and reset, secondary-limit events and conditional-request hits;
- provider latency and failure class;
- outbox and inbox lag and duplicates;
- backup-policy and analysis-request outcomes;
- correlation, account and sync-run IDs in non-sensitive form.

Keep repository names out of ordinary metric labels, because their cardinality has no bound.

## Tests

`TESTING.md` lists the required scenarios. In addition:

- Use property or state-machine tests for the synchronization invariants.
- Test provider adapters with synthetic or redacted recorded fixtures. A normal test never uses a
  live personal GitHub account.
- Cover precedence of a `pinned` policy, `304` handling, checkpoints after backoff, and a schema
  change that keeps the observation invariants.

## Pull requests

- Keep a synchronization correctness change apart from an unrelated provider client refactor.
- Update `README.md` and the ADRs when ownership or synchronization semantics change.
