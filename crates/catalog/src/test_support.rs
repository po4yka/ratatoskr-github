//! Disposable database support for integration tests.

use sqlx::Executor as _;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::time::Duration;
use uuid::Uuid;

use crate::{Database, PersistenceError};

/// How patiently a test pool waits for a connection. Generous on purpose:
/// heavily loaded hosts can stall even a local handshake past the default.
const POOL_ACQUIRE_TIMEOUT: Duration = Duration::from_mins(3);

/// How account erasure classifies every table with a foreign key into `repositories`.
#[derive(Debug, Clone, Copy)]
pub struct ErasureTableClassification {
    /// Tables whose rows keep a shared repository alive.
    pub owner_references: &'static [&'static str],
    /// Tables whose rows are collected together with their repository.
    pub catalog_children: &'static [&'static str],
}

/// Returns the classification that decides which repositories erasure may collect.
#[must_use]
pub const fn erasure_table_classification() -> ErasureTableClassification {
    ErasureTableClassification {
        owner_references: crate::account_erasure_state::OWNER_REFERENCES,
        catalog_children: crate::account_erasure_state::CATALOG_CHILDREN,
    }
}

/// Records `body` as a source revision whose README is absent (`not_found`), the smallest
/// complete source the catalog accepts, for tests that exercise metadata and watches rather than
/// README handling.
///
/// # Errors
///
/// Returns [`crate::RepositorySourceError`] when the source cannot be represented or committed.
pub async fn record_body(
    database: &Database,
    repository_id: Uuid,
    body: &crate::provider::ProviderRepositoryBody,
    etag: Option<&str>,
) -> Result<crate::AppliedOutcome, crate::RepositorySourceError> {
    crate::apply_fresh_source(
        database,
        repository_id,
        body,
        etag,
        &crate::RepositoryAnalysisSource {
            readme: ratatoskr_github_contracts::ReadmeRevision::Absent {
                reason: ratatoskr_github_contracts::ReadmeAbsenceReason::NotFound,
            },
            readme_etag: None,
        },
    )
    .await
}

/// Gives a repository its place in the catalog of `owner_ref`, for tests that then write the star or
/// the membership themselves.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the database refuses the write.
pub async fn enter_user_repository(
    database: &Database,
    owner_ref: &str,
    repository_id: Uuid,
    added_at: time::OffsetDateTime,
) -> Result<(), PersistenceError> {
    let mut transaction = database
        .pool()
        .begin()
        .await
        .map_err(PersistenceError::Query)?;
    crate::user_repositories::enter_owner_repositories_in_tx(
        &mut transaction,
        owner_ref,
        &[(repository_id, added_at)],
    )
    .await?;
    transaction.commit().await.map_err(PersistenceError::Query)
}

/// An isolated disposable catalog database.
#[derive(Debug)]
pub struct TestDatabase {
    /// Connected catalog database.
    pub database: Database,
    name: String,
}

impl TestDatabase {
    /// Creates an empty isolated database from the current schema definition.
    ///
    /// # Errors
    ///
    /// Returns [`PersistenceError`] when database creation or connection fails.
    pub async fn create() -> Result<Self, PersistenceError> {
        let name = format!("github_catalog_test_{}", Uuid::now_v7().simple());
        let admin_url = admin_url();
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(POOL_ACQUIRE_TIMEOUT)
            .connect(&admin_url)
            .await
            .map_err(PersistenceError::Connect)?;
        admin
            // The name is generated above from a UUID, never from input.
            .execute(sqlx::AssertSqlSafe(format!(r#"create database "{name}""#)))
            .await
            .map_err(PersistenceError::Query)?;
        admin.close().await;

        let options = admin_url
            .parse::<PgConnectOptions>()
            .map_err(PersistenceError::Connect)?
            .database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(POOL_ACQUIRE_TIMEOUT)
            .connect_with(options)
            .await
            .map_err(PersistenceError::Connect)?;
        let database = Database::from_pool(pool);
        database.apply_schema().await?;
        Ok(Self { database, name })
    }

    /// Closes and drops the database.
    ///
    /// # Errors
    ///
    /// Returns [`PersistenceError`] when cleanup fails.
    pub async fn cleanup(self) -> Result<(), PersistenceError> {
        self.database.close().await;
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(POOL_ACQUIRE_TIMEOUT)
            .connect(&admin_url())
            .await
            .map_err(PersistenceError::Connect)?;
        admin
            .execute(sqlx::AssertSqlSafe(format!(
                r#"drop database if exists "{}" with (force)"#,
                self.name
            )))
            .await
            .map_err(PersistenceError::Query)?;
        admin.close().await;
        Ok(())
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "test-only database location is not process configuration"
)]
fn admin_url() -> String {
    match std::env::var("GITHUB_CATALOG_TEST_DATABASE_URL") {
        Ok(value) => value,
        Err(_) => "postgres://github:github@127.0.0.1:5435/github".to_owned(),
    }
}
