//! Derivation, durable publication, and acknowledgment projection for Vault policy intent.

use crate::database::{Database, PersistenceError};
use crate::envelopes::{EnvelopeBuildError, backup_policy_apply_envelope};
use crate::messaging::enqueue;
use ratatoskr_backup_contracts::{
    BackupExclusion, BackupExclusionScope, BackupPriorityHint, DesiredBackupPolicy,
    ExclusionExpression, GitHubOwnerLogin, GitHubRepositoryName, GitHubRepositorySource,
    MirrorCadence, PolicyAcknowledged, PolicyOutcome, RepositoryBackupEntry,
};
use ratatoskr_event_envelope::ProducerName;
use ratatoskr_identifiers::{EntityRef, Extensions, TenantRef, UserId, WireTimestamp};
use sha2::{Digest as _, Sha256};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row as _};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

/// The trailing delay used to coalesce catalog changes into one publication.
pub const POLICY_DEBOUNCE: Duration = Duration::seconds(60);

/// How many of the newest versions keep their document.
const KEPT_DOCUMENTS: i64 = 20;

/// One catalog entry considered while deriving the mirror policy.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct BackupPolicyInput {
    repository_ref: String,
    included: bool,
    cadence: String,
    priority: String,
    size_hint_bytes: Option<u64>,
    exclusions: Vec<(String, String)>,
    source: Option<GitHubRepositorySource>,
    user_ids: Vec<UserId>,
}
impl BackupPolicyInput {
    /// Creates a mirror-governed input.
    #[must_use]
    pub fn mirror(
        repository_ref: &str,
        cadence: &str,
        priority: &str,
        size_hint_bytes: Option<u64>,
        exclusions: Vec<(&str, &str)>,
    ) -> Self {
        Self {
            repository_ref: repository_ref.to_owned(),
            included: true,
            cadence: cadence.to_owned(),
            priority: priority.to_owned(),
            size_hint_bytes,
            exclusions: exclusions
                .into_iter()
                .map(|(a, b)| (a.to_owned(), b.to_owned()))
                .collect(),
            source: None,
            user_ids: Vec::new(),
        }
    }
    /// Adds the current name of the repository on GitHub.
    #[must_use]
    pub fn with_source(mut self, source: Option<GitHubRepositorySource>) -> Self {
        self.source = source;
        self
    }
    /// Adds the users in whose catalog the repository is, in any order.
    #[must_use]
    pub fn with_users(mut self, mut user_ids: Vec<UserId>) -> Self {
        user_ids.sort_unstable();
        user_ids.dedup();
        self.user_ids = user_ids;
        self
    }
    /// Creates an excluded input.
    #[must_use]
    pub fn excluded(repository_ref: &str) -> Self {
        Self {
            repository_ref: repository_ref.to_owned(),
            included: false,
            cadence: "daily".to_owned(),
            priority: "standard".to_owned(),
            size_hint_bytes: None,
            exclusions: Vec::new(),
            source: None,
            user_ids: Vec::new(),
        }
    }
}

/// A malformed catalog value or durable operation failure.
#[derive(Debug, thiserror::Error)]
pub enum BackupPolicyError {
    /// A contract field could not be formed.
    #[error("backup policy contains an invalid {field}")]
    Invalid {
        /// The invalid contract field.
        field: &'static str,
    },
    /// Catalog persistence rejected the policy operation.
    #[error(transparent)]
    Persistence(#[from] PersistenceError),
    /// A typed policy could not be serialized for the outbox.
    #[error("backup policy could not be serialized")]
    Serialization(#[source] serde_json::Error),
}
impl From<EnvelopeBuildError> for BackupPolicyError {
    fn from(error: EnvelopeBuildError) -> Self {
        match error {
            EnvelopeBuildError::Identity => invalid("envelope"),
            EnvelopeBuildError::Encode(source) => Self::Serialization(source),
        }
    }
}
/// Outcome of one due-publication attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationOutcome {
    /// No dirty policy is due yet.
    Pending,
    /// The latest desired state was already published.
    Unchanged,
    /// One new immutable policy version was written to the outbox.
    Published {
        /// The strictly increasing document version.
        policy_version: u64,
    },
}
/// Operator-visible Vault policy feedback; it is not backup health.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyFeedback {
    /// The policy version Vault answered.
    pub policy_version: u64,
    /// Whether Vault accepted or rejected it.
    pub outcome: PolicyOutcome,
    /// Vault's prior fully applied version.
    pub last_applied_policy_version: u64,
    /// Machine-actionable reasons serialized by the shared contract.
    pub reasons: serde_json::Value,
}

/// Derives a sorted, contract-valid desired mirror policy.
/// # Errors
/// Returns [`BackupPolicyError`] if catalog intent cannot be represented safely.
pub fn derive_backup_policy(
    policy_version: u64,
    inputs: &[BackupPolicyInput],
) -> Result<DesiredBackupPolicy, BackupPolicyError> {
    let mut repositories = inputs
        .iter()
        .filter(|input| input.included)
        .map(to_entry)
        .collect::<Result<Vec<_>, _>>()?;
    repositories.sort_by_key(|entry| entry.repository_ref.to_wire());
    let policy = DesiredBackupPolicy {
        policy_version,
        producing_service: ProducerName::parse("ratatoskr-github")
            .map_err(|_| invalid("producing_service"))?,
        produced_at: WireTimestamp::now(),
        repositories,
        extensions: Extensions::default(),
    };
    policy.validate().map_err(|_| invalid("policy"))?;
    Ok(policy)
}
/// Marks committed catalog state as needing a trailing-edge policy reconciliation.
/// # Errors
/// Returns [`BackupPolicyError`] when the cursor cannot be updated.
pub async fn mark_backup_policy_dirty(
    database: &Database,
    now: OffsetDateTime,
) -> Result<(), BackupPolicyError> {
    sqlx::query("insert into github_catalog.backup_policy_publication_cursor (scope, dirty_generation, published_generation, not_before) values ('catalog', 1, 0, $1 + interval '60 seconds') on conflict (scope) do update set dirty_generation = github_catalog.backup_policy_publication_cursor.dirty_generation + 1, not_before = excluded.not_before").bind(now).execute(database.pool()).await.map_err(PersistenceError::Query)?;
    Ok(())
}

/// Marks the policy dirty inside the caller's catalog transaction.
pub(crate) async fn mark_backup_policy_dirty_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<(), PersistenceError> {
    sqlx::query(
        "insert into github_catalog.backup_policy_publication_cursor
             (scope, dirty_generation, published_generation, not_before)
         values ('catalog', 1, 0, now() + interval '60 seconds')
         on conflict (scope) do update set
             dirty_generation = github_catalog.backup_policy_publication_cursor.dirty_generation + 1,
             not_before = excluded.not_before",
    )
    .execute(&mut **tx)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(())
}

/// Marks the policy dirty when it holds `repository_id`. A repository without a mirroring mode is in
/// no policy, and the change of its mode marks the policy.
pub(crate) async fn mark_backup_policy_dirty_for_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repository_id: Uuid,
) -> Result<(), PersistenceError> {
    let governed: bool = sqlx::query_scalar(
        "select exists (select 1 from github_catalog.repositories
                        where repository_id = $1 and mode in ('auto', 'tracked'))",
    )
    .bind(repository_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(PersistenceError::Query)?;
    if governed {
        mark_backup_policy_dirty_in_tx(tx).await?;
    }
    Ok(())
}

/// Removes `owner` from every stored policy, after its rows are gone.
///
/// The mark comes first: it waits for a publication that has read the user already, and the next
/// one reads a catalog without the user. A command that names the user is deleted also when it was
/// not sent yet, because the next version replaces it. The forgotten fingerprint makes sure that
/// there is a next version.
pub(crate) async fn erase_user_from_policies_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: TenantRef,
) -> Result<(), PersistenceError> {
    mark_backup_policy_dirty_in_tx(tx).await?;
    let user_id = owner.user_id().to_string();
    let named = serde_json::json!([{ "user_ids": [user_id] }]);
    sqlx::query(
        "update github_catalog.backup_policy_publications
         set document = jsonb_set(document, '{repositories}', (
             select jsonb_agg(
                 case when entry ? 'user_ids'
                      then jsonb_set(entry, '{user_ids}', (entry -> 'user_ids') - $1::text)
                      else entry end
                 order by position)
             from jsonb_array_elements(document -> 'repositories')
                 with ordinality as listed (entry, position)))
         where document -> 'repositories' @> $2",
    )
    .bind(&user_id)
    .bind(&named)
    .execute(&mut **tx)
    .await
    .map_err(PersistenceError::Query)?;
    let withdrawn = sqlx::query(
        "delete from github_catalog.outbox
         where subject = 'cmd.vault.backup_policy.apply_requested.v1'
           and payload #> '{payload,policy,repositories}' @> $1",
    )
    .bind(&named)
    .execute(&mut **tx)
    .await
    .map_err(PersistenceError::Query)?
    .rows_affected();
    if withdrawn > 0 {
        sqlx::query(
            "update github_catalog.backup_policy_publication_cursor set last_fingerprint = null",
        )
        .execute(&mut **tx)
        .await
        .map_err(PersistenceError::Query)?;
    }
    Ok(())
}

/// Publishes the complete current desired state once the durable deadline has elapsed.
/// # Errors
/// Returns [`BackupPolicyError`] when derivation or atomic persistence fails.
pub async fn publish_due_backup_policy(
    database: &Database,
    now: OffsetDateTime,
) -> Result<PublicationOutcome, BackupPolicyError> {
    let mut tx = database
        .pool()
        .begin()
        .await
        .map_err(PersistenceError::Query)?;
    sqlx::query("insert into github_catalog.backup_policy_publication_cursor (scope) values ('catalog') on conflict do nothing").execute(&mut *tx).await.map_err(PersistenceError::Query)?;
    let cursor: (i64,i64,i64,Option<String>,Option<OffsetDateTime>) = sqlx::query_as("select dirty_generation, published_generation, last_policy_version, last_fingerprint, not_before from github_catalog.backup_policy_publication_cursor where scope = 'catalog' for update").fetch_one(&mut *tx).await.map_err(PersistenceError::Query)?;
    if cursor.0 == cursor.1 || cursor.4.is_some_and(|deadline| deadline > now) {
        tx.commit().await.map_err(PersistenceError::Query)?;
        return Ok(PublicationOutcome::Pending);
    }
    let inputs = load_inputs(&mut tx).await?;
    // A digest, so that the size of the catalog has no effect and no user id is stored twice.
    let state = serde_json::to_vec(&inputs).map_err(BackupPolicyError::Serialization)?;
    let fingerprint = crate::metadata::sha256_hex(&Sha256::digest(state));
    if cursor.3.as_deref() == Some(&fingerprint) {
        settle(&mut tx, cursor.0, cursor.2, &fingerprint).await?;
        tx.commit().await.map_err(PersistenceError::Query)?;
        return Ok(PublicationOutcome::Unchanged);
    }
    let version = u64::try_from(cursor.2).map_err(|_| invalid("policy_version"))? + 1;
    let policy = derive_backup_policy(version, &inputs)?;
    let document = serde_json::to_value(&policy).map_err(BackupPolicyError::Serialization)?;
    sqlx::query("insert into github_catalog.backup_policy_publications (policy_version, fingerprint, document) values ($1,$2,$3)").bind(i64::try_from(version).map_err(|_|invalid("policy_version"))?).bind(&fingerprint).bind(&document).execute(&mut *tx).await.map_err(PersistenceError::Query)?;
    clear_old_documents(&mut tx).await?;
    let command = backup_policy_apply_envelope(Uuid::now_v7(), policy)?;
    enqueue(&mut tx, &command).await?;
    settle(
        &mut tx,
        cursor.0,
        i64::try_from(version).map_err(|_| invalid("policy_version"))?,
        &fingerprint,
    )
    .await?;
    tx.commit().await.map_err(PersistenceError::Query)?;
    Ok(PublicationOutcome::Published {
        policy_version: version,
    })
}
/// Records one acknowledgment of Vault in the transaction of the caller, which also holds the inbox
/// row of the message. A message id that is already recorded changes nothing.
/// # Errors
/// Returns [`BackupPolicyError`] when a value cannot be stored, before anything was written, or when
/// the insert fails.
pub async fn record_backup_policy_acknowledgment(
    connection: &mut PgConnection,
    message_id: Uuid,
    ack: &PolicyAcknowledged,
) -> Result<(), BackupPolicyError> {
    let outcome = match ack.outcome {
        PolicyOutcome::Accepted => "accepted",
        PolicyOutcome::Rejected => "rejected",
        _ => return Err(invalid("outcome")),
    };
    let acknowledged = i64::try_from(ack.acknowledged_policy_version)
        .map_err(|_| invalid("acknowledged_policy_version"))?;
    let last_applied = i64::try_from(ack.last_applied_policy_version)
        .map_err(|_| invalid("last_applied_policy_version"))?;
    let reasons = serde_json::to_value(&ack.reasons).map_err(BackupPolicyError::Serialization)?;
    sqlx::query(
        "insert into github_catalog.backup_policy_feedback
             (message_id, acknowledged_policy_version, outcome, last_applied_policy_version, reasons)
         values ($1, $2, $3, $4, $5) on conflict (message_id) do nothing",
    )
    .bind(message_id)
    .bind(acknowledged)
    .bind(outcome)
    .bind(last_applied)
    .bind(reasons)
    .execute(connection)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(())
}
/// Returns the latest decision Vault reported, without converting it into backup health.
/// # Errors
/// Returns [`BackupPolicyError`] when the projection cannot be queried.
pub async fn latest_backup_policy_feedback(
    database: &Database,
) -> Result<Option<PolicyFeedback>, BackupPolicyError> {
    let row:Option<(i64,String,i64,serde_json::Value)>=sqlx::query_as("select acknowledged_policy_version,outcome,last_applied_policy_version,reasons from github_catalog.backup_policy_feedback order by received_at desc,message_id desc limit 1").fetch_optional(database.pool()).await.map_err(PersistenceError::Query)?;
    row.map(|(v, o, p, r)| {
        Ok(PolicyFeedback {
            policy_version: u64::try_from(v).map_err(|_| invalid("acknowledged_policy_version"))?,
            outcome: if o == "accepted" {
                PolicyOutcome::Accepted
            } else {
                PolicyOutcome::Rejected
            },
            last_applied_policy_version: u64::try_from(p)
                .map_err(|_| invalid("last_applied_policy_version"))?,
            reasons: r,
        })
    })
    .transpose()
}

fn invalid(field: &'static str) -> BackupPolicyError {
    BackupPolicyError::Invalid { field }
}
fn to_entry(input: &BackupPolicyInput) -> Result<RepositoryBackupEntry, BackupPolicyError> {
    let repository_ref =
        EntityRef::parse(&input.repository_ref).map_err(|_| invalid("repository_ref"))?;
    let mirror_cadence = match input.cadence.as_str() {
        "eager" => MirrorCadence::Eager,
        "daily" => MirrorCadence::Daily,
        "weekly" => MirrorCadence::Weekly,
        _ => return Err(invalid("mirror_cadence")),
    };
    let priority_hint = match input.priority.as_str() {
        "critical" => BackupPriorityHint::Critical,
        "standard" => BackupPriorityHint::Standard,
        "bulk" => BackupPriorityHint::Bulk,
        _ => return Err(invalid("priority_hint")),
    };
    let exclusions = input
        .exclusions
        .iter()
        .map(|(scope, text)| {
            Ok(BackupExclusion {
                scope: match scope.as_str() {
                    "refs_matching" => BackupExclusionScope::RefsMatching,
                    "paths_matching" => BackupExclusionScope::PathsMatching,
                    _ => return Err(invalid("exclusion_scope")),
                },
                expression: ExclusionExpression::parse(text).map_err(|_| invalid("exclusion"))?,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RepositoryBackupEntry {
        repository_ref,
        mirror_cadence,
        priority_hint,
        source: input.source.clone(),
        user_ids: input.user_ids.clone(),
        size_hint_bytes: input.size_hint_bytes,
        exclusions,
    })
}
/// The stored values of one governed repository.
struct GovernedRow {
    repository_id: Uuid,
    mirror_cadence: String,
    priority_hint: String,
    size_hint_bytes: Option<i64>,
    exclusions: serde_json::Value,
    full_name: Option<String>,
    owner_refs: Vec<String>,
}
impl GovernedRow {
    fn read(row: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            repository_id: row.try_get("repository_id")?,
            mirror_cadence: row.try_get("mirror_cadence")?,
            priority_hint: row.try_get("priority_hint")?,
            size_hint_bytes: row.try_get("size_hint_bytes")?,
            exclusions: row.try_get("exclusions")?,
            full_name: row.try_get("full_name")?,
            owner_refs: row.try_get("owner_refs")?,
        })
    }
}
async fn load_inputs(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<Vec<BackupPolicyInput>, BackupPolicyError> {
    // `holder` follows the rule of `repository_query!` in `reads.rs`: a user has a repository while
    // the user stars it, tracks it or has it in a list that exists.
    let rows = sqlx::query(
        "with holder as (
             select account.owner_ref, star.repository_id
             from github_catalog.current_star_state star
             join github_catalog.github_accounts account on account.account_id = star.account_id
             where star.starred
             union
             select watch.owner_ref, watch.repository_id
             from github_catalog.repository_watches watch where watch.enabled
             union
             select account.owner_ref, member.repository_id
             from github_catalog.star_list_memberships member
             join github_catalog.star_lists list on list.list_id = member.list_id
             join github_catalog.github_accounts account on account.account_id = list.account_id
             where member.member and list.status = 'active'
         ), users as (
             select entry.repository_id, array_agg(entry.owner_ref) as owner_refs
             from github_catalog.user_repositories entry
             join holder using (owner_ref, repository_id)
             group by entry.repository_id
         ), names as (
             select distinct on (repository_id) repository_id, alias_value
             from github_catalog.repository_aliases
             where alias_kind = 'owner_name' and status = 'active'
             order by repository_id, created_at desc
         )
         select r.repository_id, coalesce(p.mirror_cadence, 'daily') as mirror_cadence,
                coalesce(p.priority_hint, 'standard') as priority_hint, p.size_hint_bytes,
                coalesce(p.exclusions, '[]'::jsonb) as exclusions,
                names.alias_value as full_name,
                coalesce(users.owner_refs, '{}') as owner_refs
         from github_catalog.repositories r
         left join github_catalog.backup_policies p on p.repository_id = r.repository_id
         left join names on names.repository_id = r.repository_id
         left join users on users.repository_id = r.repository_id
         where r.mode in ('auto', 'tracked')
           and coalesce(p.policy_level, 'git_mirror')
               in ('git_mirror', 'git_mirror_with_lfs', 'complete_archive')
         order by r.repository_id",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(PersistenceError::Query)?;
    rows.iter()
        .map(|row| to_input(&GovernedRow::read(row).map_err(PersistenceError::Query)?))
        .collect()
}
fn to_input(row: &GovernedRow) -> Result<BackupPolicyInput, BackupPolicyError> {
    let exclusions: Vec<RawExclusion> =
        serde::Deserialize::deserialize(&row.exclusions).map_err(|_| invalid("exclusions"))?;
    let source = row.full_name.as_deref().and_then(github_source);
    if row.full_name.is_some() && source.is_none() {
        tracing::warn!(
            repository_id = %row.repository_id,
            "the backup policy leaves out a repository name that the contract refuses"
        );
    }
    let size = row
        .size_hint_bytes
        .map(|n| u64::try_from(n).map_err(|_| invalid("size_hint_bytes")))
        .transpose()?;
    // An owner that is not a Ratatoskr user can have no access to a mirror.
    let user_ids = row
        .owner_refs
        .iter()
        .filter_map(|owner| TenantRef::parse(owner).ok())
        .map(TenantRef::user_id)
        .collect();
    Ok(BackupPolicyInput::mirror(
        &format!("repository:{}", row.repository_id),
        &row.mirror_cadence,
        &row.priority_hint,
        size,
        exclusions
            .iter()
            .map(|item| (item.scope.as_str(), item.expression.as_str()))
            .collect(),
    )
    .with_source(source)
    .with_users(user_ids))
}
/// Splits a stored `owner/name`. `RepositoryFullName` is narrower than GitHub: it refuses `.github`.
fn github_source(full_name: &str) -> Option<GitHubRepositorySource> {
    let (owner, name) = full_name.split_once('/')?;
    Some(GitHubRepositorySource {
        owner: GitHubOwnerLogin::parse(owner).ok()?,
        name: GitHubRepositoryName::parse(name).ok()?,
    })
}
#[derive(Debug, serde::Deserialize)]
struct RawExclusion {
    scope: String,
    expression: String,
}
/// Clears the documents that are neither among the newest nor the one that Vault applied last.
async fn clear_old_documents(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<(), PersistenceError> {
    sqlx::query(
        "update github_catalog.backup_policy_publications
         set document = null
         where document is not null
           and policy_version <= (
               select max(policy_version) from github_catalog.backup_policy_publications) - $1
           and policy_version is distinct from (
               select max(case outcome when 'accepted' then acknowledged_policy_version
                                       else last_applied_policy_version end)
               from github_catalog.backup_policy_feedback)",
    )
    .bind(KEPT_DOCUMENTS)
    .execute(&mut **tx)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(())
}
async fn settle(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    generation: i64,
    version: i64,
    fingerprint: &str,
) -> Result<(), BackupPolicyError> {
    sqlx::query("update github_catalog.backup_policy_publication_cursor set published_generation=$1,last_policy_version=$2,last_fingerprint=$3,not_before=null where scope='catalog'").bind(generation).bind(version).bind(fingerprint).execute(&mut **tx).await.map_err(PersistenceError::Query)?;
    Ok(())
}
