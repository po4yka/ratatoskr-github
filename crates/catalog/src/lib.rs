#![forbid(unsafe_code)]
#![deny(missing_docs)]

//! Domain library for the Ratatoskr GitHub Catalog bounded context.
//!
//! The foundation owns process configuration, telemetry bootstrap, and
//! application of the first-version `github_catalog` schema. Account
//! credentials, synchronization, and provider access arrive with later
//! implementation plan items.

mod account_erasure;
mod account_erasure_state;
mod backup_policy;
mod commands;
mod config;
mod credentials;
mod database;
mod envelopes;
mod identity;
mod incremental;
mod legacy;
mod list_mutations;
mod metadata;
mod modes;
mod mutation_trail;
mod mutations;
mod observe;
pub mod provider;
mod provider_mutations;
pub mod rate_limit;
mod snapshot;
mod star_lists;
mod telemetry;
mod watches;

#[cfg(feature = "test-support")]
pub mod test_support;

pub use account_erasure::{AccountErasureError, erase_account};
pub use backup_policy::{
    BackupPolicyError, BackupPolicyInput, FeedbackOutcome, POLICY_DEBOUNCE, PolicyFeedback,
    PublicationOutcome, derive_backup_policy, latest_backup_policy_feedback,
    mark_backup_policy_dirty, publish_due_backup_policy, record_backup_policy_acknowledgment,
};
pub use commands::{
    ConsumedSyncCommand, HandledSyncCommand, RequestedSyncMode, SYNC_REQUESTED_TYPE,
    SyncCommandError, handle_sync_command,
};
pub use config::{
    AdminConfig, ApiConfig, BusConfig, Config, ConfigError, CredentialsConfig, GithubOAuthConfig,
    InternalConfig, LegacyConfig, Limits, OAuthAppCredentials, ProviderConfig, StorageConfig,
    WatchConfig,
};
pub use credentials::{
    CredentialError, CredentialKey, VerifiedGithubAccount, connect_pat, ensure_no_account,
    load_active_oauth, load_active_pat, register_oauth, register_pat,
};
pub use database::{Database, PersistenceError};
pub use identity::{
    AliasKind, IdentityError, RepositoryIdentity, apply_alias_observation, record_alias,
    resolve_alias, upsert_repository,
};
pub use incremental::{IncrementalScanError, IncrementalScanOutcome, run_incremental_scan};
pub use legacy::{
    LegacyCutoverReadiness, LegacyImportError, LegacyImportOutcome, LegacyImportRequest,
    LegacyIntegration, LegacyOwnerMap, LegacyOwnerMapError, LegacyRepository, LegacyShadowError,
    LegacyShadowReport, LegacySnapshot, LegacySource, LegacySourceError,
    generate_legacy_shadow_report, import_legacy_snapshot, legacy_cutover_readiness,
    legacy_shadow_account_ids,
};
pub use metadata::{
    AppliedOutcome, REVISION_HISTORY_LIMIT, ReadmeBlobError, RepositoryAnalysisSource,
    RepositorySourceError, apply_fresh_source, apply_not_modified, store_readme,
};
pub use modes::{
    RequestedMode, SetModeRequest, TrackOutcome, set_repository_mode, track_repository,
};
pub use mutations::{
    MutationContext, MutationError, MutationOutcome, MutationRequest, MutationSource,
    MutationStatus, RefusalReason, RepositoryRef, execute_batch, execute_mutation,
};
pub use observe::{
    ObserveError, ObserveOutcome, ProviderAccess, WatchedRepository, observe_repository,
    record_fresh_repository, record_observation_attempt, select_watched_repositories,
};
pub use provider::{TokenPermission, TokenPermissions, allows_star_write};
pub use snapshot::{FullSnapshotOutcome, SnapshotError, run_full_snapshot};
pub use star_lists::{
    ListMember, StarListSnapshotOutcome, StarListSummary, StarListsError, current_list_members,
    current_star_lists, run_star_list_snapshot,
};
pub use telemetry::{TelemetryError, init_telemetry};
pub use watches::{
    AnalysisDispatch, AnalysisRequestState, RepositoryAnalysisRequestStatus, TerminalFactOutcome,
    WatchBaseline, WatchError, WatchEvaluation, WatchRegistration,
    consume_repository_analysis_completed, consume_repository_analysis_failed,
    dispatch_due_repository_analysis, evaluate_metadata_watches,
    register_repository_analysis_watch, repository_analysis_request_state,
    set_repository_analysis_watch_enabled,
};
