//! The place of each repository in the catalog of a user.

use time::OffsetDateTime;
use uuid::Uuid;

use crate::database::PersistenceError;

/// Gives repositories their place in the catalog of the owner of `account_id`. Call it before the
/// star or the membership is written; see [`enter_owner_repositories_in_tx`].
pub(crate) async fn enter_account_repositories_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
    entries: &[(Uuid, OffsetDateTime)],
) -> Result<(), PersistenceError> {
    let owner_ref: Option<String> = sqlx::query_scalar(
        "select owner_ref from github_catalog.github_accounts where account_id = $1",
    )
    .bind(account_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    match owner_ref {
        Some(owner_ref) => enter_owner_repositories_in_tx(transaction, &owner_ref, entries).await,
        None => Ok(()),
    }
}

/// Gives repositories their place in the catalog of a user.
///
/// A repository that is starred, tracked or listed already keeps its place. Any other one takes
/// the given time, also when it was in the catalog before. So the call has to come before the
/// write that makes the repository visible.
pub(crate) async fn enter_owner_repositories_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner_ref: &str,
    entries: &[(Uuid, OffsetDateTime)],
) -> Result<(), PersistenceError> {
    let (repositories, times): (Vec<Uuid>, Vec<OffsetDateTime>) = entries.iter().copied().unzip();
    sqlx::query(
        "insert into github_catalog.user_repositories as entry (owner_ref, repository_id, added_at)
         select $1, added.repository_id, max(added.added_at)
         from unnest($2::uuid[], $3::timestamptz[]) as added (repository_id, added_at)
         group by added.repository_id
         on conflict (owner_ref, repository_id) do update set added_at = excluded.added_at
         where not exists (
                 select 1 from github_catalog.current_star_state star
                 join github_catalog.github_accounts account
                     on account.account_id = star.account_id
                 where account.owner_ref = entry.owner_ref
                   and star.repository_id = entry.repository_id and star.starred)
           and not exists (
                 select 1 from github_catalog.repository_watches watch
                 where watch.owner_ref = entry.owner_ref
                   and watch.repository_id = entry.repository_id and watch.enabled)
           and not exists (
                 select 1 from github_catalog.star_list_memberships member
                 join github_catalog.star_lists list on list.list_id = member.list_id
                 join github_catalog.github_accounts account
                     on account.account_id = list.account_id
                 where account.owner_ref = entry.owner_ref
                   and member.repository_id = entry.repository_id and member.member)",
    )
    .bind(owner_ref)
    .bind(repositories)
    .bind(times)
    .execute(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(())
}
