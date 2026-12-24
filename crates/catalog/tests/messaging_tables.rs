//! The outbox and the inbox of `schema.sql` are the tables that `ratatoskr-service-runtime` reads
//! and writes. The crate never applies its definition, so a new revision of it must be copied.

use ratatoskr_github_catalog::test_support::TestDatabase;
use ratatoskr_service_runtime::SchemaName;
use sqlx::AssertSqlSafe;
use sqlx::postgres::PgPool;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// The columns, the constraints and the indexes of the two tables in `schema`, without the name of
/// the schema.
async fn definition(
    pool: &PgPool,
    schema: &str,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let lines: Vec<String> = sqlx::query_scalar(
        "select format('column %s.%s %s null=%s default=%s identity=%s', table_name, column_name,
                       data_type, is_nullable, column_default, is_identity)
         from information_schema.columns
         where table_schema = $1 and table_name in ('outbox', 'inbox')
         union all
         select format('constraint %s.%s %s', r.relname, c.conname, pg_get_constraintdef(c.oid))
         from pg_constraint c join pg_class r on r.oid = c.conrelid
         where r.relnamespace = $1::regnamespace and r.relname in ('outbox', 'inbox')
         union all
         select indexdef from pg_indexes
         where schemaname = $1 and tablename in ('outbox', 'inbox')
         order by 1",
    )
    .bind(schema)
    .fetch_all(pool)
    .await?;
    Ok(lines
        .into_iter()
        .map(|line| line.replace(&format!("{schema}."), ""))
        .collect())
}

#[tokio::test]
async fn the_schema_holds_the_tables_of_the_runtime_crate() -> TestResult {
    let database = TestDatabase::create().await?;
    let pool = database.database.pool();
    let reference = SchemaName::parse("reference")?;
    sqlx::raw_sql(AssertSqlSafe(format!(
        "create schema {reference}; {}",
        reference.table_definitions()
    )))
    .execute(pool)
    .await?;

    // The one addition of this service: the closed list of its subjects.
    let (own, stored): (Vec<String>, Vec<String>) = definition(pool, "github_catalog")
        .await?
        .into_iter()
        .partition(|line| line.starts_with("constraint outbox.outbox_subject_is_known "));
    assert_eq!(own.len(), 1, "the closed list of subjects exists");
    let wanted = definition(pool, "reference").await?;
    assert!(wanted.len() > 20, "the reference tables exist: {wanted:?}");
    assert_eq!(stored, wanted);
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn the_outbox_refuses_a_subject_that_this_service_does_not_publish() -> TestResult {
    let database = TestDatabase::create().await?;
    for (subject, allowed) in [
        ("evt.knowledge.repository_analysis.requested.v1", true),
        ("cmd.vault.backup_policy.apply_requested.v1", true),
        ("evt.platform.operation.reported.v1", true),
        ("evt.platform.notification.raised.v1", true),
        ("evt.github.star.removed.v1", false),
        ("github.sync.requested.v1", false),
    ] {
        let stored = sqlx::query(
            "insert into github_catalog.outbox (message_id, subject, payload)
             values (gen_random_uuid(), $1, '{}')",
        )
        .bind(subject)
        .execute(database.database.pool())
        .await;
        assert_eq!(stored.is_ok(), allowed, "{subject}: {stored:?}");
    }
    database.cleanup().await?;
    Ok(())
}
