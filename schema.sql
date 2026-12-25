-- Current GitHub Catalog-owned PostgreSQL schema. Development has no migration history: a schema
-- change edits this file and test databases are created from it.
--
-- First-version placeholder bodies: each table carries its identity, status vocabulary, and the
-- invariants already decided by the bounded context. Later implementation plan items extend these
-- definitions in place; nothing here implies migration history.

create schema if not exists github_catalog;

comment on schema github_catalog is 'State owned exclusively by ratatoskr-github.';

create table if not exists github_catalog.github_accounts (
    account_id uuid primary key,
    owner_ref  text not null,
    status     text not null,
    provider_user_id bigint,
    provider_login text,
    -- What the credential was found to allow at the last connect or reconnect: the classic
    -- scopes that GitHub names and the permissions that a read proved. Mutation authorization
    -- checks this set.
    granted_scopes text[] not null default '{}',
    -- Permissions that the last credential check found missing, and those that no read can prove.
    -- A refused star moves its permission from the second set to the first.
    missing_permissions text[] not null default '{}',
    unverified_permissions text[] not null default '{}',
    created_at timestamptz not null default now(),
    constraint github_accounts_owner_ref_check
        check (owner_ref ~ '^(user:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[a-z][a-z0-9-]{1,63})$'),
    constraint github_accounts_status_check
        check (status in ('connected', 'reauthorization_required', 'revoked')),
    constraint github_accounts_connected_provider_identity_check
        check ((status <> 'connected') or (provider_user_id is not null)),
    constraint github_accounts_permissions_check
        check ((missing_permissions || unverified_permissions) <@ array[
            'starring:read', 'starring:write', 'lists:read', 'lists:write', 'private_metadata:read'
        ]),
    constraint github_accounts_provider_user_id_check
        check ((provider_user_id is null) or (provider_user_id > 0))
);

create unique index if not exists github_accounts_owner_provider_identity_key
    on github_catalog.github_accounts (owner_ref, provider_user_id)
    where provider_user_id is not null;

-- Credentials are exclusively owned by this service. The value is
-- authenticated ciphertext, never a plaintext token.
create table if not exists github_catalog.github_account_credentials (
    account_id      uuid primary key references github_catalog.github_accounts (account_id),
    key_version     text not null,
    encrypted_token bytea not null,
    nonce           bytea not null,
    created_at      timestamptz not null default now(),
    updated_at      timestamptz not null default now(),
    constraint github_account_credentials_key_version_check
        check (key_version ~ '^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$'),
    constraint github_account_credentials_ciphertext_check
        check (octet_length(encrypted_token) > 16),
    constraint github_account_credentials_nonce_check
        check (octet_length(nonce) = 12)
);

-- GitHub's numeric repository ID is the stable upstream identity; owner/name and URLs are mutable
-- aliases recorded in repository_aliases and must never serve as the primary key. Exactly one
-- repository may hold an alias value live at a time; superseded rows keep redirect history
-- resolvable after renames, transfers, or name reuse by another repository.
create table if not exists github_catalog.repositories (
    repository_id          uuid primary key,
    provider_repository_id bigint not null unique,
    -- Whose decision governs this catalog entry: auto (star-driven), tracked
    -- (explicitly kept without a star), ignored (deliberately excluded), or
    -- unclassified (null: known but never classified). Synchronization may
    -- promote only unclassified to auto; explicit modes are never overridden.
    mode                   text,
    created_at             timestamptz not null default now(),
    updated_at             timestamptz not null default now(),
    constraint repositories_mode_check
        check (mode in ('auto', 'tracked', 'ignored'))
);

create table if not exists github_catalog.repository_aliases (
    alias_id      uuid primary key,
    repository_id uuid not null references github_catalog.repositories (repository_id),
    alias_kind    text not null,
    alias_value   text not null,
    status        text not null default 'active',
    redirect_to   uuid references github_catalog.repository_aliases (alias_id),
    created_at    timestamptz not null default now(),
    constraint repository_aliases_kind_check
        check (alias_kind in ('owner_name', 'html_url', 'clone_url')),
    constraint repository_aliases_status_check
        check (status in ('active', 'superseded', 'released')),
    constraint repository_aliases_redirect_targets_alias
        check ((redirect_to is null) or (status = 'superseded'))
);

create unique index if not exists repository_aliases_live_identity_key
    on github_catalog.repository_aliases (alias_kind, alias_value)
    where status = 'active';

-- GitHub ignores the case of a name, so a name that moved to another repository is looked up this way.
create index if not exists repository_aliases_live_folded_idx
    on github_catalog.repository_aliases (alias_kind, lower(alias_value))
    where status = 'active';

create index if not exists repository_aliases_value_lookup
    on github_catalog.repository_aliases (alias_kind, alias_value);

create index if not exists repository_aliases_repository_idx
    on github_catalog.repository_aliases (repository_id, alias_kind, created_at desc);

-- One current metadata projection per repository plus conditional-request state; raw observed
-- bodies live in repository_metadata_revisions and are pruned to a bounded recent window.
create table if not exists github_catalog.repository_metadata (
    repository_id    uuid primary key references github_catalog.repositories (repository_id),
    description      text,
    language         text,
    stargazers_count bigint not null,
    topics           jsonb not null default '[]'::jsonb,
    default_branch   text,
    pushed_at        timestamptz,
    provider_etag    text,
    readme_etag      text,
    readme_revision  jsonb not null,
    content_hash     text not null,
    fetched_at       timestamptz not null,
    -- The last periodic observation attempt of any outcome, so a repository that cannot be read
    -- rotates behind the others instead of starving them. Null means never attempted.
    observe_attempted_at timestamptz,
    constraint repository_metadata_topics_is_array check (jsonb_typeof(topics) = 'array'),
    constraint repository_metadata_readme_revision_is_object
        check (jsonb_typeof(readme_revision) = 'object')
);

-- What GitHub last said about a repository, from a starred listing or from a request for the
-- repository itself. The read routes show it. repository_metadata is the analysed source instead.
create table if not exists github_catalog.repository_profiles (
    repository_id    uuid primary key references github_catalog.repositories (repository_id),
    description      text,
    language         text,
    stargazers_count bigint not null,
    forks_count      bigint,
    pushed_at        timestamptz,
    fetched_at       timestamptz not null
);

-- When a repository entered the catalog of a user, by a star, a track or a list. The time stays the
-- same while any of the three holds, so a reader can walk the catalog while a sync writes. The row
-- outlives them, so it alone does not make a repository visible.
create table if not exists github_catalog.user_repositories (
    owner_ref     text not null,
    repository_id uuid not null references github_catalog.repositories (repository_id),
    added_at      timestamptz not null,
    primary key (owner_ref, repository_id)
);

create index if not exists user_repositories_newest_idx
    on github_catalog.user_repositories (owner_ref, added_at desc, repository_id desc);

create table if not exists github_catalog.repository_metadata_revisions (
    revision_id   uuid primary key,
    repository_id uuid not null references github_catalog.repositories (repository_id),
    payload       jsonb not null,
    content_hash  text not null,
    observed_at   timestamptz not null,
    constraint repository_metadata_revisions_payload_is_object check (jsonb_typeof(payload) = 'object')
);

create index if not exists repository_metadata_revisions_repo_observed_idx
    on github_catalog.repository_metadata_revisions (repository_id, observed_at);

-- Immutable README evidence is addressed by the SHA-256 digest of the exact raw bytes.  The
-- analysis event carries only a contract `BlobRef`; bytes remain in the Catalog-owned boundary.
create table if not exists github_catalog.repository_readme_blobs (
    content_digest text primary key,
    bytes bytea not null,
    media_type text not null default 'text/markdown',
    length_bytes bigint not null,
    stored_at timestamptz not null default now(),
    constraint repository_readme_blobs_digest_check
        check (content_digest ~ '^[0-9a-f]{64}$'),
    constraint repository_readme_blobs_length_check
        check (length_bytes >= 0),
    constraint repository_readme_blobs_length_matches_bytes
        check (length_bytes = octet_length(bytes)),
    constraint repository_readme_blobs_media_type_check
        check (media_type = 'text/markdown')
);

create table if not exists github_catalog.sync_runs (
    sync_run_id    uuid primary key,
    account_id     uuid not null references github_catalog.github_accounts (account_id),
    mode           text not null,
    status         text not null,
    failure_reason text,
    -- The part of a failure that a user may see. failure_reason is for the operator.
    failure_code     text,
    failed_list_name text,
    pages_processed integer not null default 0,
    items_observed  integer not null default 0,
    additions       integer not null default 0,
    unstars         integer not null default 0,
    -- Star-list snapshot statistics: lists and membership transitions are a
    -- separate authority from stars, so they carry their own counters instead
    -- of stretching the star columns.
    lists_observed  integer not null default 0,
    removals        integer not null default 0,
    started_at  timestamptz not null default now(),
    finished_at timestamptz,
    constraint sync_runs_mode_check check (mode in ('incremental', 'full', 'star_lists')),
    constraint sync_runs_status_check
        check (status in ('running', 'completed', 'failed', 'cancelled')),
    constraint sync_runs_finish_matches_terminal_status
        check ((status in ('completed', 'failed', 'cancelled')) = (finished_at is not null)),
    constraint sync_runs_failure_reason_needs_failed_status
        check ((status = 'failed') = (failure_reason is not null)),
    constraint sync_runs_failure_code_needs_failed_status
        check ((status = 'failed') = (failure_code is not null)),
    constraint sync_runs_failure_code_check check (failure_code in (
        'token_refused', 'access_refused', 'provider_unavailable', 'ordering_gap', 'list_too_large'
    )),
    constraint sync_runs_failed_list_needs_its_code
        check ((failed_list_name is null) or (failure_code = 'list_too_large'))
);

create index if not exists sync_runs_last_ended_idx
    on github_catalog.sync_runs (account_id, mode, finished_at desc)
    where finished_at is not null;

create table if not exists github_catalog.sync_checkpoints (
    checkpoint_id uuid primary key,
    sync_run_id   uuid not null references github_catalog.sync_runs (sync_run_id),
    next_page     bigint not null,
    -- Smallest provider starred_at seen so far in an incremental run; restores the
    -- monotonicity guard across a resumed run. Null for full snapshots, whose page
    -- order carries no meaning.
    boundary_starred_at timestamptz,
    -- Provider continuation token for cursor-paginated enumerations (star-list
    -- snapshots over GraphQL). Null means the first page.
    graphql_cursor text,
    recorded_at   timestamptz not null default now()
);

-- Durable per-run staging of what a full snapshot saw; consumed by the
-- authority swap and cleared when the run reaches a terminal state.
create table if not exists github_catalog.snapshot_items (
    sync_run_id            uuid not null references github_catalog.sync_runs (sync_run_id),
    position               bigint not null,
    provider_repository_id bigint not null,
    provider_starred_at    timestamptz,
    primary key (sync_run_id, position)
);

-- Durable per-run staging of what a star-list snapshot saw: one flat row per
-- observed membership with its list identity denormalized; consumed by the
-- list authority swap and cleared when the run reaches a terminal state.
create table if not exists github_catalog.list_snapshot_items (
    sync_run_id            uuid not null references github_catalog.sync_runs (sync_run_id),
    position               bigint not null,
    provider_list_id       text not null,
    list_name              text not null,
    provider_repository_id bigint not null,
    primary key (sync_run_id, position)
);

-- Observations are append-only evidence; the projection lives in current_star_state.
create table if not exists github_catalog.star_observations (
    observation_id       uuid primary key,
    account_id           uuid not null references github_catalog.github_accounts (account_id),
    repository_id        uuid not null references github_catalog.repositories (repository_id),
    starred              boolean not null,
    provider_starred_at  timestamptz,
    observed_at          timestamptz not null,
    constraint star_observations_provider_time_is_evidence
        check ((starred = false) or (provider_starred_at is not null))
);

-- The exact upstream unstar time is unknown, so removal evidence uses observed_unstarred_at and
-- an unstarred state must carry the snapshot that established it. A starred state must carry the
-- provider starred-at that established it; confirmations never overwrite an established value.
create table if not exists github_catalog.current_star_state (
    account_id            uuid not null references github_catalog.github_accounts (account_id),
    repository_id         uuid not null references github_catalog.repositories (repository_id),
    starred               boolean not null,
    starred_at            timestamptz,
    last_observed_at      timestamptz not null,
    observed_unstarred_at timestamptz,
    evidence_run_id       uuid references github_catalog.sync_runs (sync_run_id),
    primary key (account_id, repository_id),
    constraint current_star_state_removal_evidence_check
        check ((starred = true) or (observed_unstarred_at is not null)),
    constraint current_star_state_starred_at_presence_check
        check ((starred = false) or (starred_at is not null))
);

-- Incremental scans ingest only what is newer than the account's high-water mark; the mark moves
-- only when a scan durably proves coverage of everything newer than it. A completed full snapshot
-- re-anchors it to the newest observed starred-at.
create table if not exists github_catalog.star_watermarks (
    account_id      uuid primary key references github_catalog.github_accounts (account_id),
    high_water_mark timestamptz not null,
    updated_at      timestamptz not null default now()
);

-- Drift repairs recorded by a completed full snapshot inside its authority swap: a repository
-- absent while locally starred, or present again while locally unstarred. One row per drifted
-- repository per completing run; repetition on converged state writes nothing.
create table if not exists github_catalog.reconciliation_repairs (
    sync_run_id   uuid not null references github_catalog.sync_runs (sync_run_id),
    repository_id uuid not null references github_catalog.repositories (repository_id),
    action        text not null,
    recorded_at   timestamptz not null default now(),
    primary key (sync_run_id, repository_id),
    constraint reconciliation_repairs_action_check
        check (action in ('unstar_after_drift', 'restore_after_miss'))
);

-- Native provider lists: the stable GraphQL node id is the provider identity;
-- a list that disappears upstream is tombstoned with evidence, never deleted.
create table if not exists github_catalog.star_lists (
    list_id          uuid primary key,
    account_id       uuid not null references github_catalog.github_accounts (account_id),
    provider_list_id text not null,
    name             text not null,
    status           text not null default 'active',
    observed_removed_at timestamptz,
    evidence_run_id  uuid references github_catalog.sync_runs (sync_run_id),
    created_at       timestamptz not null default now(),
    constraint star_lists_provider_identity_key unique (account_id, provider_list_id),
    constraint star_lists_status_check check (status in ('active', 'removed')),
    constraint star_lists_removal_evidence_check
        check ((status = 'active') or (observed_removed_at is not null))
);

create index if not exists star_lists_newest_idx
    on github_catalog.star_lists (account_id, created_at desc, list_id desc)
    where status = 'active';

-- The current membership projection: rows persist across removals so every
-- transition stays explainable. The provider supplies no per-item added-at,
-- so membership timing is modeled purely as observation times.
create table if not exists github_catalog.star_list_memberships (
    list_id       uuid not null references github_catalog.star_lists (list_id),
    repository_id uuid not null references github_catalog.repositories (repository_id),
    member        boolean not null,
    last_observed_at timestamptz not null,
    observed_removed_at timestamptz,
    evidence_run_id uuid references github_catalog.sync_runs (sync_run_id),
    primary key (list_id, repository_id),
    constraint star_list_memberships_removal_evidence_check
        check ((member = true) or (observed_removed_at is not null))
);

create index if not exists star_list_memberships_repository_idx
    on github_catalog.star_list_memberships (repository_id)
    where member;

-- Observations are append-only membership evidence; the projection lives in
-- star_list_memberships. Every completed enumeration appends one row per seen
-- membership and one row per evidenced removal.
create table if not exists github_catalog.star_list_membership_observations (
    observation_id  uuid primary key,
    list_id         uuid not null references github_catalog.star_lists (list_id),
    repository_id   uuid not null references github_catalog.repositories (repository_id),
    member          boolean not null,
    observed_at     timestamptz not null,
    evidence_run_id uuid references github_catalog.sync_runs (sync_run_id)
);

create table if not exists github_catalog.repository_watches (
    watch_id                      uuid primary key,
    owner_ref                     text not null,
    repository_id                 uuid not null references github_catalog.repositories (repository_id),
    trigger_type                  text not null,
    downstream_action             text not null,
    enabled                       boolean not null default true,
    -- Null means the watch has never been evaluated, so its first evaluation queues a request.
    last_evaluated_content_hash   text,
    created_at                    timestamptz not null default now(),
    updated_at                    timestamptz not null default now(),
    constraint repository_watches_owner_ref_check
        check (owner_ref ~ '^user:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'),
    constraint repository_watches_trigger_type_check check (trigger_type in (
        'metadata_changed'
    )),
    constraint repository_watches_action_check check (downstream_action = 'repository_analysis'),
    constraint repository_watches_identity_key
        unique (owner_ref, repository_id, trigger_type, downstream_action)
);

create table if not exists github_catalog.repository_analysis_requests (
    request_id                      uuid primary key,
    watch_id                        uuid not null references github_catalog.repository_watches (watch_id),
    owner_ref                       text not null,
    repository_id                   uuid not null references github_catalog.repositories (repository_id),
    github_repository_numeric_id    bigint not null,
    source_revision                 jsonb not null,
    repository_attributes           jsonb not null,
    request_payload                 jsonb not null,
    attributes_digest_hex           text not null,
    idempotency_digest_hex          text not null,
    requested_contract              text not null,
    status                          text not null default 'queued',
    not_before                      timestamptz not null,
    outbox_message_id               uuid unique,
    analysis_result_ref             text,
    failure_code                    text,
    retryable                       boolean,
    terminal_at                     timestamptz,
    created_at                      timestamptz not null default now(),
    constraint repository_analysis_requests_owner_ref_check
        check (owner_ref ~ '^user:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'),
    constraint repository_analysis_requests_numeric_id_check check (github_repository_numeric_id > 0),
    constraint repository_analysis_requests_attributes_digest_check
        check (attributes_digest_hex ~ '^[0-9a-f]{64}$'),
    constraint repository_analysis_requests_idempotency_digest_check
        check (idempotency_digest_hex ~ '^[0-9a-f]{64}$'),
    constraint repository_analysis_requests_contract_check
        check (requested_contract = 'repository_analysis'),
    constraint repository_analysis_requests_json_check
        check (jsonb_typeof(source_revision) = 'object'
            and jsonb_typeof(repository_attributes) = 'object'
            and jsonb_typeof(request_payload) = 'object'),
    constraint repository_analysis_requests_status_check
        check (status in ('queued', 'pending', 'completed', 'failed')),
    constraint repository_analysis_requests_terminal_check check (
        (status = 'queued' and outbox_message_id is null and analysis_result_ref is null
            and failure_code is null and retryable is null and terminal_at is null)
        or (status = 'pending' and outbox_message_id is not null and analysis_result_ref is null
            and failure_code is null and retryable is null and terminal_at is null)
        or (status = 'completed' and outbox_message_id is not null and analysis_result_ref is not null
            and failure_code is null and retryable is null and terminal_at is not null)
        or (status = 'failed' and outbox_message_id is not null and analysis_result_ref is null
            and failure_code is not null and retryable is not null and terminal_at is not null)
    ),
    constraint repository_analysis_requests_deduplication_key
        unique (watch_id, idempotency_digest_hex, requested_contract)
);

create index if not exists repository_analysis_requests_newest_idx
    on github_catalog.repository_analysis_requests (owner_ref, repository_id, created_at desc, request_id desc);

create index if not exists repository_analysis_requests_pending_idx
    on github_catalog.repository_analysis_requests (not_before, request_id)
    where status = 'queued';

create table if not exists github_catalog.repository_analysis_dispatch_cursor (
    scope          text primary key check (scope = 'repository_analysis'),
    next_not_before timestamptz not null
);

create table if not exists github_catalog.repository_analysis_links (
    owner_ref            text not null,
    repository_id        uuid not null references github_catalog.repositories (repository_id),
    request_id           uuid not null unique references github_catalog.repository_analysis_requests (request_id),
    analysis_result_ref  text not null,
    completed_at         timestamptz not null,
    primary key (owner_ref, repository_id),
    constraint repository_analysis_links_owner_ref_check
        check (owner_ref ~ '^user:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$')
);

-- Desired backup policy only: this context never owns physical backup state.
create table if not exists github_catalog.backup_policies (
    backup_policy_id uuid primary key,
    repository_id    uuid not null unique references github_catalog.repositories (repository_id),
    policy_level     text not null,
    pinned           boolean not null default false,
    mirror_cadence   text not null default 'daily' check (mirror_cadence in ('eager', 'daily', 'weekly')),
    priority_hint    text not null default 'standard' check (priority_hint in ('critical', 'standard', 'bulk')),
    size_hint_bytes  bigint check (size_hint_bytes is null or size_hint_bytes > 0),
    exclusions       jsonb not null default '[]'::jsonb check (jsonb_typeof(exclusions) = 'array'),
    updated_at       timestamptz not null default now(),
    constraint backup_policies_level_check check (policy_level in (
        'none',
        'metadata_only',
        'git_mirror',
        'git_mirror_with_lfs',
        'complete_archive'
    ))
);

-- One cursor serializes whole-catalog desired-policy versions and keeps the trailing debounce
-- durable across restart. Policy bodies are audit evidence, never actual backup state. Only the erasure of
-- an account changes one: it removes the user. A publication clears the older bodies and keeps the row, so a
-- null document is one that was cleared. A fingerprint is a SHA-256 digest, and it can repeat, because
-- the desired state can return to an earlier one.
create table if not exists github_catalog.backup_policy_publication_cursor (
    scope text primary key check (scope = 'catalog'),
    dirty_generation bigint not null default 0,
    published_generation bigint not null default 0,
    not_before timestamptz,
    last_policy_version bigint not null default 0,
    last_fingerprint text,
    constraint backup_policy_cursor_generations check (published_generation <= dirty_generation)
);
create table if not exists github_catalog.backup_policy_publications (
    policy_version bigint primary key check (policy_version > 0),
    fingerprint text not null,
    document jsonb check (jsonb_typeof(document) = 'object'),
    created_at timestamptz not null default now()
);
create table if not exists github_catalog.backup_policy_feedback (
    message_id uuid primary key,
    acknowledged_policy_version bigint not null check (acknowledged_policy_version > 0),
    outcome text not null check (outcome in ('accepted', 'rejected')),
    last_applied_policy_version bigint not null check (last_applied_policy_version >= 0),
    reasons jsonb not null default '[]'::jsonb check (jsonb_typeof(reasons) = 'array'),
    received_at timestamptz not null default now()
);

-- Append-only audit of every repository-mode transition and provider mutation
-- attempt: who requested it, through which calling source, what was targeted,
-- how it ended. One successful outcome per idempotency key makes replays
-- converge on the recorded truth; failed attempts leave the key free for a
-- retry. Credential material never enters this trail.
create table if not exists github_catalog.mutation_audit (
    audit_id        uuid primary key,
    idempotency_key text not null,
    -- The acting account as the attempt claimed it. Deliberately free of a
    -- foreign key: a refusal must stay auditable even when no such account
    -- exists, and the trail records claims rather than vouching for them.
    account_id      uuid not null,
    repository_id   uuid not null references github_catalog.repositories (repository_id),
    list_id         uuid references github_catalog.star_lists (list_id),
    operation_kind  text not null,
    principal       text not null,
    source          text not null,
    outcome         text not null,
    detail          jsonb not null default '{}'::jsonb,
    created_at      timestamptz not null default now(),
    constraint mutation_audit_operation_kind_check check (operation_kind in (
        'star',
        'unstar',
        'list_member_add',
        'list_member_remove',
        'mode_set'
    )),
    constraint mutation_audit_source_check
        check (source in ('telegram', 'web', 'device', 'service', 'api_token')),
    constraint mutation_audit_outcome_check
        check (outcome in ('applied', 'already_applied', 'rejected', 'failed')),
    constraint mutation_audit_detail_is_object check (jsonb_typeof(detail) = 'object')
);

-- The replay contract: a retried operation with a consumed key must find the
-- recorded successful outcome instead of executing twice. Failures do not
-- occupy keys, so a retry after failure can complete.
create unique index if not exists mutation_audit_one_success_per_key
    on github_catalog.mutation_audit (idempotency_key)
    where outcome in ('applied', 'already_applied');

create index if not exists mutation_audit_key_lookup
    on github_catalog.mutation_audit (idempotency_key);

-- Edge repository actions retain the exact safe component result so retries
-- replay observed truth without repeating provider work. The opaque key is
-- globally single-owner: forwarding or reusing it as another user is a
-- conflict, never a way to observe the original result.
create table if not exists github_catalog.repository_action_attempts (
    owner_ref                    text not null,
    idempotency_key              text not null,
    request_fingerprint          jsonb not null,
    mode                         text not null,
    github_repository_numeric_id numeric(20, 0) not null,
    repository_full_name         text not null,
    canonical_url                text not null,
    account_ref                  text,
    -- Null for `untrack` only, which changes nothing outside Ratatoskr.
    confirmation_evidence_ref    text,
    status                       text not null default 'in_progress',
    result                       jsonb,
    -- Which run holds the key, and since when. A claim that a dead process left can be taken by a
    -- repeat of the same request after its time, and the former run can no longer end it.
    claim_id                     uuid not null default gen_random_uuid(),
    claimed_at                   timestamptz not null default now(),
    created_at                   timestamptz not null default now(),
    completed_at                 timestamptz,
    primary key (owner_ref, idempotency_key),
    constraint repository_action_attempts_key_unique unique (idempotency_key),
    constraint repository_action_attempts_owner_check
        check (owner_ref ~ '^user:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'),
    constraint repository_action_attempts_mode_check
        check (mode in ('metadata', 'track', 'star', 'untrack', 'unstar')),
    constraint repository_action_attempts_confirmation_check
        check ((mode = 'untrack') = (confirmation_evidence_ref is null)),
    constraint repository_action_attempts_numeric_id_check
        check (github_repository_numeric_id > 0),
    constraint repository_action_attempts_fingerprint_check
        check (jsonb_typeof(request_fingerprint) = 'object'),
    constraint repository_action_attempts_result_check
        check (result is null or jsonb_typeof(result) = 'object'),
    constraint repository_action_attempts_terminal_check check (
        (status = 'in_progress' and result is null and completed_at is null)
        or (status = 'completed' and result is not null and completed_at is not null)
    )
);

-- The two tables of `ratatoskr-service-runtime`, copied from its `sql/messaging.sql`. The list of
-- subjects is the only addition. An outbox row stores the complete canonical envelope, and its
-- `message_id` is the `event_id` or the `command_id` of that envelope.
create table if not exists github_catalog.outbox (
    message_id       uuid        primary key,
    position         bigint      generated always as identity,
    subject          text        not null,
    payload          jsonb       not null,
    enqueued_at      timestamptz not null default clock_timestamp(),
    attempt_count    integer     not null default 0,
    next_attempt_at  timestamptz not null default clock_timestamp(),
    claimed_by       uuid,
    claimed_until    timestamptz,
    published_at     timestamptz,
    stream_sequence  bigint,
    last_error       text,
    undeliverable_at timestamptz,

    constraint outbox_subject_is_a_message_subject
        check (subject ~ '^(cmd|evt)(\.[a-z][a-z0-9_-]*){2,}\.v[1-9][0-9]*$'),
    constraint outbox_payload_is_an_object
        check (jsonb_typeof(payload) = 'object'),
    constraint outbox_attempt_count_is_not_negative
        check (attempt_count >= 0),
    constraint outbox_claim_is_whole
        check ((claimed_by is null) = (claimed_until is null)),
    constraint outbox_last_error_is_a_class
        check (last_error ~ '^[a-z][a-z0-9_]{0,63}$'),
    constraint outbox_has_one_final_state
        check (published_at is null or undeliverable_at is null),
    constraint outbox_subject_is_known
        check (subject in (
            'evt.knowledge.repository_analysis.requested.v1',
            'cmd.vault.backup_policy.apply_requested.v1',
            'cmd.platform.schedule.registration_requested.v1',
            'evt.platform.operation.reported.v1',
            'evt.platform.notification.raised.v1'
        ))
);

create index if not exists outbox_unpublished_idx on github_catalog.outbox (position)
    where published_at is null and undeliverable_at is null;

create table if not exists github_catalog.inbox (
    consumer    text        not null,
    message_id  uuid        not null,
    subject     text        not null,
    outcome     text        not null,
    consumed_at timestamptz not null default clock_timestamp(),

    constraint inbox_message_is_consumed_once
        primary key (consumer, message_id),
    constraint inbox_outcome_is_known
        check (outcome in ('applied', 'skipped', 'rejected'))
);

-- Accepted sync commands that have not reached a terminal report. The inbox row and this row commit
-- together, so the bus message is acknowledged before the scan and a restart loses no work.
create table if not exists github_catalog.pending_sync_commands (
    command_id      uuid primary key,
    account_id      uuid not null references github_catalog.github_accounts (account_id),
    -- The Platform operation that every report names.
    operation_id    uuid not null,
    mode            text not null check (mode in ('incremental', 'full')),
    started_at      timestamptz,
    -- How the star scan ended; null until it did, so a later attempt runs only the lists.
    stars_succeeded boolean,
    -- Internal failures so far. Waiting for the rate limit is not a failure.
    failed_attempts integer not null default 0 check (failed_attempts >= 0),
    next_attempt_at timestamptz not null default now(),
    accepted_at     timestamptz not null default now()
);

-- Replay-safe record of every answered account erasure. The owner is kept only as a digest so the
-- ledger holds no tenant identifier, and the row commits in the same transaction as the deletion.
create table if not exists github_catalog.account_erasure_operations (
    operation_id uuid primary key,
    owner_digest text not null check (owner_digest ~ '^[0-9a-f]{64}$'),
    outcome      text not null check (outcome in ('verified', 'incomplete_external_grant_revocation')),
    completed_at timestamptz not null default now()
);
