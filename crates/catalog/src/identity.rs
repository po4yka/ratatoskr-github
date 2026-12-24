//! Stable repository identity and mutable alias handling.
//!
//! GitHub's numeric repository ID is the stable upstream identity; owner/name
//! and URLs are mutable aliases that must never serve as the primary key.

use uuid::Uuid;

use crate::backup_policy::mark_backup_policy_dirty_for_in_tx;
use crate::database::{Database, PersistenceError};

/// Failure modes of identity and alias operations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum IdentityError {
    /// The requested alias is already the live alias of another repository.
    #[error("the requested alias is already the live alias of another repository")]
    LiveAliasConflict,
    /// The underlying database operation failed.
    #[error(transparent)]
    Persistence(#[from] PersistenceError),
}

/// The internal, provider-independent identity of one known repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepositoryIdentity {
    /// The catalog-owned stable identifier of the repository.
    pub repository_id: Uuid,
}

/// The kinds of mutable aliases a repository carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AliasKind {
    /// The mutable `owner/name` path of the repository.
    OwnerName,
    /// The derived canonical web URL.
    HtmlUrl,
    /// The derived Git clone URL.
    CloneUrl,
}

impl AliasKind {
    /// The database representation of the alias kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OwnerName => "owner_name",
            Self::HtmlUrl => "html_url",
            Self::CloneUrl => "clone_url",
        }
    }
}

/// Who says that a repository has a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Evidence {
    /// A caller, without an answer of GitHub. It cannot take a name from another repository.
    Claim,
    /// An answer of GitHub that gives the numeric id and the name. A name leads to one repository
    /// at GitHub, so the answer also says that no other repository has it any more.
    GithubAnswer,
}

/// Records an alias as the only live alias of its kind of a repository, without an answer of GitHub
/// as evidence. See [`apply_alias_observation`] for a name that GitHub gave.
///
/// # Errors
///
/// Returns [`IdentityError::LiveAliasConflict`] when another repository holds
/// the alias live, and [`IdentityError::Persistence`] when the database
/// refuses the operation.
pub async fn record_alias(
    database: &Database,
    repository_id: Uuid,
    kind: AliasKind,
    value: &str,
) -> Result<(), IdentityError> {
    let mut transaction = database
        .pool()
        .begin()
        .await
        .map_err(PersistenceError::Query)?;
    let (_, changed) = make_current_in_tx(
        &mut transaction,
        repository_id,
        kind,
        value,
        Evidence::Claim,
    )
    .await?;
    mark_changed_names_in_tx(&mut transaction, kind, &changed).await?;
    transaction
        .commit()
        .await
        .map_err(PersistenceError::Query)?;
    Ok(())
}

/// Resolves an alias value to its holding repository's internal identity.
/// Superseded history still resolves, so a rename keeps the old name
/// redirecting to the same repository.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the database refuses the operation.
pub async fn resolve_alias(
    database: &Database,
    kind: AliasKind,
    value: &str,
) -> Result<Option<Uuid>, PersistenceError> {
    let repository_id: Option<Uuid> = sqlx::query_scalar(
        "select repository_id from github_catalog.repository_aliases
         where alias_kind = $1 and alias_value = $2
         order by (status = 'active') desc, created_at desc
         limit 1",
    )
    .bind(kind.as_str())
    .bind(value)
    .fetch_optional(database.pool())
    .await
    .map_err(PersistenceError::Query)?;
    Ok(repository_id)
}

/// Creates or finds the logical repository for a GitHub numeric repository ID.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the database refuses the operation.
pub async fn upsert_repository(
    database: &Database,
    provider_repository_id: i64,
) -> Result<RepositoryIdentity, PersistenceError> {
    let mut transaction = database
        .pool()
        .begin()
        .await
        .map_err(PersistenceError::Query)?;
    let repository_id = upsert_repository_in_tx(&mut transaction, provider_repository_id).await?;
    transaction
        .commit()
        .await
        .map_err(PersistenceError::Query)?;
    Ok(RepositoryIdentity { repository_id })
}

pub(crate) async fn upsert_repository_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    provider_repository_id: i64,
) -> Result<Uuid, PersistenceError> {
    let repository_id = Uuid::now_v7();
    sqlx::query(
        "insert into github_catalog.repositories
             (repository_id, provider_repository_id)
         values ($1, $2)
         on conflict (provider_repository_id) do nothing",
    )
    .bind(repository_id)
    .bind(provider_repository_id)
    .execute(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    let stored_id: Uuid = sqlx::query_scalar(
        "select repository_id from github_catalog.repositories
         where provider_repository_id = $1",
    )
    .bind(provider_repository_id)
    .fetch_one(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(stored_id)
}

/// Makes `value` the only live alias of `kind` of the repository. Returns the id of the alias, and
/// the repositories whose live alias changed.
///
/// A repository has one name at a time, so every other live alias of that kind becomes history that
/// leads to the new one.
async fn make_current_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repository_id: Uuid,
    kind: AliasKind,
    value: &str,
    evidence: Evidence,
) -> Result<(Uuid, Vec<Uuid>), IdentityError> {
    let mut changed = Vec::new();
    let mut holder = active_alias_holder_in_tx(transaction, kind, value).await?;
    if holder.is_none_or(|(_, holder)| holder != repository_id) {
        // Changes of names take turns. A swap touches the names of two repositories, and two scans
        // can see it in a different order.
        sqlx::query(
            "select pg_advisory_xact_lock(
                 hashtextextended('github_catalog.repository_aliases', 0))",
        )
        .execute(&mut **transaction)
        .await
        .map_err(PersistenceError::Query)?;
        if evidence == Evidence::GithubAnswer {
            changed = end_former_holders_in_tx(transaction, repository_id, kind, value).await?;
        }
        holder = active_alias_holder_in_tx(transaction, kind, value).await?;
    }
    let alias_id = match holder {
        Some((alias_id, holder)) if holder == repository_id => alias_id,
        Some(_) => return Err(IdentityError::LiveAliasConflict),
        None => {
            changed.push(repository_id);
            reactivate_alias_in_tx(transaction, repository_id, kind, value).await?
        }
    };
    sqlx::query(
        "update github_catalog.repository_aliases
         set status = 'superseded', redirect_to = $1
         where repository_id = $2 and alias_kind = $3 and status = 'active' and alias_id <> $1",
    )
    .bind(alias_id)
    .bind(repository_id)
    .bind(kind.as_str())
    .execute(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    Ok((alias_id, changed))
}

/// Ends the live alias `value` of every other repository, and returns these repositories. GitHub
/// ignores the case of a name. The former holder has no live name until an answer names it again.
async fn end_former_holders_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repository_id: Uuid,
    kind: AliasKind,
    value: &str,
) -> Result<Vec<Uuid>, PersistenceError> {
    sqlx::query_scalar(
        "update github_catalog.repository_aliases
         set status = 'superseded', redirect_to = null
         where alias_kind = $1 and lower(alias_value) = lower($2) and status = 'active'
           and repository_id <> $3
         returning repository_id",
    )
    .bind(kind.as_str())
    .bind(value)
    .bind(repository_id)
    .fetch_all(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)
}

/// Marks the backup policy for repositories that have another `owner/name` now, or none. Call it
/// last: it locks the cursor of the policy.
async fn mark_changed_names_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    kind: AliasKind,
    changed: &[Uuid],
) -> Result<(), PersistenceError> {
    if kind == AliasKind::OwnerName {
        for repository_id in changed {
            mark_backup_policy_dirty_for_in_tx(transaction, *repository_id).await?;
        }
    }
    Ok(())
}

async fn active_alias_holder_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    kind: AliasKind,
    value: &str,
) -> Result<Option<(Uuid, Uuid)>, PersistenceError> {
    let holder: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select alias_id, repository_id from github_catalog.repository_aliases
         where alias_kind = $1 and alias_value = $2 and status = 'active'",
    )
    .bind(kind.as_str())
    .bind(value)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(holder)
}

async fn reactivate_alias_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repository_id: Uuid,
    kind: AliasKind,
    value: &str,
) -> Result<Uuid, PersistenceError> {
    let reactivated: Option<Uuid> = sqlx::query_scalar(
        "update github_catalog.repository_aliases
         set status = 'active', redirect_to = null
         where repository_id = $1 and alias_kind = $2 and alias_value = $3
           and status <> 'active'
         returning alias_id",
    )
    .bind(repository_id)
    .bind(kind.as_str())
    .bind(value)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    if let Some(alias_id) = reactivated {
        return Ok(alias_id);
    }
    let inserted: Uuid = sqlx::query_scalar(
        "insert into github_catalog.repository_aliases
             (alias_id, repository_id, alias_kind, alias_value)
         values ($1, $2, $3, $4)
         returning alias_id",
    )
    .bind(Uuid::now_v7())
    .bind(repository_id)
    .bind(kind.as_str())
    .bind(value)
    .fetch_one(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(inserted)
}

/// Ends a live alias that the evidence says is gone, and returns the repository that held it.
async fn supersede_alias_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    kind: AliasKind,
    superseded_value: &str,
    redirect_to: Uuid,
) -> Result<Option<Uuid>, PersistenceError> {
    sqlx::query_scalar(
        "update github_catalog.repository_aliases
         set status = 'superseded', redirect_to = $1
         where alias_kind = $2 and alias_value = $3 and status = 'active'
         returning repository_id",
    )
    .bind(redirect_to)
    .bind(kind.as_str())
    .bind(superseded_value)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)
}

/// Applies an answer of GitHub that names a repository: the observed value becomes the live alias of
/// the repository behind `provider_repository_id`, and its earlier alias stays resolvable as
/// redirect history. Another repository that held the observed value live loses it.
///
/// # Errors
///
/// Returns [`IdentityError::Persistence`] when the database refuses the operation.
pub async fn apply_alias_observation(
    database: &Database,
    provider_repository_id: i64,
    kind: AliasKind,
    superseded_value: Option<&str>,
    observed_value: &str,
) -> Result<RepositoryIdentity, IdentityError> {
    let mut transaction = database
        .pool()
        .begin()
        .await
        .map_err(PersistenceError::Query)?;
    let repository_id = upsert_repository_in_tx(&mut transaction, provider_repository_id).await?;

    let (alias_id, mut changed) = make_current_in_tx(
        &mut transaction,
        repository_id,
        kind,
        observed_value,
        Evidence::GithubAnswer,
    )
    .await?;

    // Superseding is idempotent: re-delivered rename evidence finds no live
    // row for the old value and updates nothing.
    if let Some(old_value) = superseded_value.filter(|old| *old != observed_value) {
        changed.extend(supersede_alias_in_tx(&mut transaction, kind, old_value, alias_id).await?);
    }
    mark_changed_names_in_tx(&mut transaction, kind, &changed).await?;

    transaction
        .commit()
        .await
        .map_err(PersistenceError::Query)?;
    Ok(RepositoryIdentity { repository_id })
}
