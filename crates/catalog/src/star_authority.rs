//! Which evidence decides a star when a synchronization and a confirmed write meet, and what the
//! end of a star does to the mode of its repository.

use uuid::Uuid;

use crate::database::PersistenceError;

/// Makes the star writes and the synchronizations of one account take turns until the transaction
/// ends. Call it first in the transaction: a run that ends during a write would otherwise not see
/// the audit row of that write.
pub(crate) async fn lock_star_authority_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
) -> Result<(), PersistenceError> {
    sqlx::query(
        "select 1 from github_catalog.github_accounts where account_id = $1 for no key update",
    )
    .bind(account_id)
    .execute(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(())
}

/// The repositories whose star a confirmed write set after `run_id` started.
///
/// The run may have read its pages before that write, so it says nothing about these stars. Call
/// [`lock_star_authority_in_tx`] before.
pub(crate) async fn stars_written_since_start_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run_id: Uuid,
    account_id: Uuid,
) -> Result<Vec<Uuid>, PersistenceError> {
    sqlx::query_scalar(
        "select distinct audit.repository_id
         from github_catalog.mutation_audit audit
         join github_catalog.sync_runs run on run.sync_run_id = $1
         where audit.account_id = $2
           and audit.operation_kind in ('star', 'unstar')
           and audit.outcome in ('applied', 'already_applied')
           and audit.created_at >= run.started_at",
    )
    .bind(run_id)
    .bind(account_id)
    .fetch_all(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)
}

/// Makes an `auto` repository unclassified when no account stars it any more. Call it after the
/// star is gone.
///
/// The row is locked first, so of two accounts that unstar at once the second sees the first.
pub(crate) async fn release_unstarred_repository_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repository_id: Uuid,
) -> Result<(), PersistenceError> {
    lock_repository_in_tx(transaction, repository_id).await?;
    sqlx::query(
        "update github_catalog.repositories repository
         set mode = null, updated_at = now()
         where repository_id = $1 and mode = 'auto'
           and not exists (
               select 1 from github_catalog.current_star_state star
               where star.repository_id = repository.repository_id and star.starred)",
    )
    .bind(repository_id)
    .execute(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(())
}

/// Makes the decisions about the mode of one repository take turns until the transaction ends.
pub(crate) async fn lock_repository_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repository_id: Uuid,
) -> Result<(), PersistenceError> {
    sqlx::query("select 1 from github_catalog.repositories where repository_id = $1 for update")
        .bind(repository_id)
        .execute(&mut **transaction)
        .await
        .map_err(PersistenceError::Query)?;
    Ok(())
}
