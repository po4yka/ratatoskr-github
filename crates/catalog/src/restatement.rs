//! A repeated statement of one unchanged repository to Knowledge.
//!
//! A watch states a revision once. Knowledge drops what it holds when the user deletes the item from
//! the library, so it needs the revision again when the user brings the item back.

use ratatoskr_identifiers::TenantRef;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::database::{Database, PersistenceError};
use crate::watches::{WatchError, WatchEvaluation, evaluate_metadata_watches_in_tx};

/// What a request to state one repository again did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restatement {
    /// A new analysis request with the present revision is queued.
    Stated,
    /// The user has the repository, but no enabled watch or no metadata allows a request now.
    Unavailable,
    /// The repository is unknown or was never in the catalog of this user.
    NotFound,
}

/// Queues an analysis request for the present revision of one repository, for one user, also when
/// the watch of the user has evaluated that revision before.
///
/// The checkpoint of the watch is cleared even when nothing can be stated now, so the next
/// evaluation after a `track` or a first observation states the repository. GitHub is not called,
/// and the watches of other users do not change.
///
/// # Errors
///
/// Returns [`WatchError`] when persistence fails or stored state is invalid. Nothing has changed
/// then.
pub async fn restate_repository(
    database: &Database,
    owner: TenantRef,
    repository_id: Uuid,
    now: OffsetDateTime,
) -> Result<Restatement, WatchError> {
    let owner_ref = owner.to_string();
    let mut tx = database
        .pool()
        .begin()
        .await
        .map_err(PersistenceError::Query)?;
    // Every star, watch and list membership enters the repository here first, and only account
    // erasure takes it out.
    let known: bool = sqlx::query_scalar(
        "select exists (select 1 from github_catalog.user_repositories
                        where owner_ref = $1 and repository_id = $2)",
    )
    .bind(&owner_ref)
    .bind(repository_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(PersistenceError::Query)?;
    if !known {
        return Ok(Restatement::NotFound);
    }
    let enabled: Option<bool> = sqlx::query_scalar(
        "update github_catalog.repository_watches
         set last_evaluated_content_hash = null, updated_at = now()
         where owner_ref = $1 and repository_id = $2
           and trigger_type = 'metadata_changed' and downstream_action = 'repository_analysis'
         returning enabled",
    )
    .bind(&owner_ref)
    .bind(repository_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PersistenceError::Query)?;
    let restatement = if enabled == Some(true) {
        match evaluate_metadata_watches_in_tx(&mut tx, repository_id, Some(&owner_ref), now).await {
            Ok(WatchEvaluation::Queued { .. }) => Restatement::Stated,
            Ok(WatchEvaluation::Unchanged)
            | Err(WatchError::MissingMetadata | WatchError::InvalidMetadata) => {
                Restatement::Unavailable
            }
            Err(error) => return Err(error),
        }
    } else {
        Restatement::Unavailable
    };
    tx.commit().await.map_err(PersistenceError::Query)?;
    Ok(restatement)
}
