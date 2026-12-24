//! What GitHub last said about a repository, for the readers of the catalog.
//!
//! A profile comes from a starred listing or from a request for the repository. It is a display
//! fact: it creates no revision and no analysis request, and it proves nothing about a star.

use uuid::Uuid;

use crate::database::PersistenceError;
use crate::provider::ProviderRepositoryBody;

/// Replaces the profile of a repository with the newest answer of GitHub.
pub(crate) async fn record_profile_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    body: &ProviderRepositoryBody,
) -> Result<(), PersistenceError> {
    sqlx::query(
        "insert into github_catalog.repository_profiles
             (repository_id, description, language, stargazers_count, forks_count, pushed_at,
              fetched_at)
         select repository_id, nullif($2, ''), nullif($3, ''), $4, $5, $6::timestamptz, now()
         from github_catalog.repositories where provider_repository_id = $1
         on conflict (repository_id) do update set
             description = excluded.description, language = excluded.language,
             stargazers_count = excluded.stargazers_count, forks_count = excluded.forks_count,
             pushed_at = excluded.pushed_at, fetched_at = excluded.fetched_at",
    )
    .bind(body.provider_repository_id)
    .bind(&body.description)
    .bind(&body.language)
    .bind(body.stargazers)
    .bind(body.forks)
    .bind(&body.pushed_at)
    .execute(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(())
}

/// Moves the fetch time after GitHub confirmed that the repository did not change.
pub(crate) async fn confirm_profile_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    repository_id: Uuid,
) -> Result<(), PersistenceError> {
    sqlx::query(
        "update github_catalog.repository_profiles set fetched_at = now() where repository_id = $1",
    )
    .bind(repository_id)
    .execute(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(())
}
