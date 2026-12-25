//! The end of a watch by its user, and the question of what still keeps a repository for them.

use ratatoskr_identifiers::TenantRef;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::database::{Database, PersistenceError};
use crate::star_authority::lock_repository_in_tx;

/// What an untrack did to the watch of the user and to the backup policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UntrackOutcome {
    /// Whether the user had an enabled watch.
    pub watch_ended: bool,
    /// What the policy holds for the user now.
    pub policy: PolicyAfterUndo,
}

/// What the backup policy holds for a user after an undo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyAfterUndo {
    /// The policy changes: the repository or the user leaves it.
    Changed,
    /// The user was not in the policy entry before.
    Unchanged,
    /// The user stays in the policy entry, because they keep the repository in another way.
    StillHeld,
}

/// Ends the watch of `owner` on a repository. It changes nothing at GitHub.
///
/// When no user has an enabled watch any more, a `tracked` repository becomes `auto` if an account
/// stars it, and unclassified otherwise. A star list does not keep it in the policy.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the transaction fails. Nothing has changed then.
pub async fn untrack_repository(
    database: &Database,
    owner: TenantRef,
    provider_repository_id: i64,
) -> Result<UntrackOutcome, PersistenceError> {
    let owner_ref = owner.to_string();
    let mut transaction = database
        .pool()
        .begin()
        .await
        .map_err(PersistenceError::Query)?;
    let repository_id = repository_id_in_tx(&mut transaction, provider_repository_id).await?;
    let Some(repository_id) = repository_id else {
        return Ok(UntrackOutcome {
            watch_ended: false,
            policy: PolicyAfterUndo::Unchanged,
        });
    };
    // Of two users that untrack at once, the second sees the watch of the first ended.
    lock_repository_in_tx(&mut transaction, repository_id).await?;
    let governed = is_governed_in_tx(&mut transaction, repository_id).await?;
    let watch_ended = sqlx::query(
        "update github_catalog.repository_watches set enabled = false, updated_at = now()
         where owner_ref = $1 and repository_id = $2 and enabled",
    )
    .bind(&owner_ref)
    .bind(repository_id)
    .execute(&mut *transaction)
    .await
    .map_err(PersistenceError::Query)?
    .rows_affected()
        > 0;
    let mode_ended = end_tracked_mode_in_tx(&mut transaction, &owner_ref, repository_id).await?;
    let changed = governed && (watch_ended || mode_ended);
    if changed {
        crate::backup_policy::mark_backup_policy_dirty_in_tx(&mut transaction).await?;
    }
    let policy = if holds_in_policy_in_tx(&mut transaction, &owner_ref, repository_id).await? {
        PolicyAfterUndo::StillHeld
    } else if changed {
        PolicyAfterUndo::Changed
    } else {
        PolicyAfterUndo::Unchanged
    };
    transaction
        .commit()
        .await
        .map_err(PersistenceError::Query)?;
    Ok(UntrackOutcome {
        watch_ended,
        policy,
    })
}

/// Whether the backup policy names `owner` for a repository: the repository is in the policy, and
/// the user stars it, tracks it or has it in a star list.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the read fails.
pub async fn user_holds_repository_in_policy(
    database: &Database,
    owner: TenantRef,
    provider_repository_id: i64,
) -> Result<bool, PersistenceError> {
    let mut transaction = database
        .pool()
        .begin()
        .await
        .map_err(PersistenceError::Query)?;
    match repository_id_in_tx(&mut transaction, provider_repository_id).await? {
        Some(id) => holds_in_policy_in_tx(&mut transaction, &owner.to_string(), id).await,
        None => Ok(false),
    }
}

async fn repository_id_in_tx(
    transaction: &mut Transaction<'_, Postgres>,
    provider_repository_id: i64,
) -> Result<Option<Uuid>, PersistenceError> {
    sqlx::query_scalar(
        "select repository_id from github_catalog.repositories where provider_repository_id = $1",
    )
    .bind(provider_repository_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)
}

/// Takes `tracked` back when no enabled watch is left, and says whether it did.
///
/// Only a user who has a watch, also an ended one, can do this. So a stranger cannot end a mode
/// that nobody watches, and a repeat repairs a mode that a track wrote after the watch had ended.
async fn end_tracked_mode_in_tx(
    transaction: &mut Transaction<'_, Postgres>,
    owner_ref: &str,
    repository_id: Uuid,
) -> Result<bool, PersistenceError> {
    let ended = sqlx::query(
        "update github_catalog.repositories repository
         set mode = case when exists (
                 select 1 from github_catalog.current_star_state star
                 where star.repository_id = repository.repository_id and star.starred)
             then 'auto' end,
             updated_at = now()
         where repository_id = $2 and mode = 'tracked'
           and exists (
               select 1 from github_catalog.repository_watches watch
               where watch.repository_id = repository.repository_id and watch.owner_ref = $1)
           and not exists (
               select 1 from github_catalog.repository_watches watch
               where watch.repository_id = repository.repository_id and watch.enabled)",
    )
    .bind(owner_ref)
    .bind(repository_id)
    .execute(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?
    .rows_affected();
    Ok(ended > 0)
}

async fn is_governed_in_tx(
    transaction: &mut Transaction<'_, Postgres>,
    repository_id: Uuid,
) -> Result<bool, PersistenceError> {
    sqlx::query_scalar(
        "select exists (select 1 from github_catalog.repositories
                        where repository_id = $1 and mode in ('auto', 'tracked'))",
    )
    .bind(repository_id)
    .fetch_one(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)
}

/// The rule of the `user_ids` of a policy entry, for one user and one repository.
async fn holds_in_policy_in_tx(
    transaction: &mut Transaction<'_, Postgres>,
    owner_ref: &str,
    repository_id: Uuid,
) -> Result<bool, PersistenceError> {
    if !is_governed_in_tx(transaction, repository_id).await? {
        return Ok(false);
    }
    sqlx::query_scalar(
        "select exists (
                 select 1 from github_catalog.repository_watches watch
                 where watch.owner_ref = $1 and watch.repository_id = $2 and watch.enabled)
             or exists (
                 select 1 from github_catalog.current_star_state star
                 join github_catalog.github_accounts account using (account_id)
                 where account.owner_ref = $1 and star.repository_id = $2 and star.starred)
             or exists (
                 select 1 from github_catalog.star_list_memberships member
                 join github_catalog.star_lists list using (list_id)
                 join github_catalog.github_accounts account using (account_id)
                 where account.owner_ref = $1 and member.repository_id = $2
                   and member.member and list.status = 'active')",
    )
    .bind(owner_ref)
    .bind(repository_id)
    .fetch_one(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)
}
