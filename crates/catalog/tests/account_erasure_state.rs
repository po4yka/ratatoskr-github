//! Account erasure finds the real producers' payload shapes (XR-021 CONTRACTS.md S12).

use std::collections::BTreeSet;

use ratatoskr_github_catalog::test_support::{
    TestDatabase, enter_user_repository, erasure_table_classification,
};
use ratatoskr_operation_contracts::AccountErasureOutcome;
use serde_json::json;
use uuid::Uuid;

mod erasure_support;

use erasure_support::{
    Owner, TestResult, attempt, count, erase, insert_message, owner, repository, requested,
};

/// Queues the two messages about one owner that the real producers write, and returns their ids.
async fn seed_messages(
    database: &TestDatabase,
    owner: &Owner,
    repository_id: Uuid,
    numeric_id: u64,
) -> Result<Vec<Uuid>, Box<dyn std::error::Error>> {
    let request = requested(owner, repository_id, numeric_id)?;
    let operation = format!("operation:{}", Uuid::now_v7());
    let mut ids = Vec::new();
    for (event_type, aggregate_id, payload) in [
        (
            "knowledge.repository_analysis.requested.v1",
            format!("repository:{repository_id}"),
            serde_json::to_value(&request)?,
        ),
        (
            "platform.operation.reported.v1",
            operation.clone(),
            json!({"operation_id": operation, "status": "queued"}),
        ),
    ] {
        let envelope = json!({
            "event_id": Uuid::now_v7().to_string(),
            "event_type": event_type,
            "occurred_at": "2026-10-01T00:00:00Z",
            "producer": "ratatoskr-github",
            "aggregate_id": aggregate_id,
            "correlation_id": aggregate_id,
            "tenant_id": owner.reference,
            "schema_version": 1,
            "payload": payload,
        });
        ids.push(insert_message(database, &format!("evt.{event_type}"), &envelope).await?);
    }
    Ok(ids)
}

async fn queued_messages(
    database: &TestDatabase,
) -> Result<BTreeSet<Uuid>, Box<dyn std::error::Error>> {
    let rows: Vec<Uuid> = sqlx::query_scalar("select message_id from github_catalog.outbox")
        .fetch_all(database.database.pool())
        .await?;
    Ok(rows.into_iter().collect())
}

#[tokio::test]
async fn erasure_removes_every_owner_keyed_row_of_the_real_shapes() -> TestResult {
    let database = TestDatabase::create().await?;
    let erased = owner(&database).await?;
    let other = owner(&database).await?;
    let repository_id = repository(&database, 951_001).await?;
    seed_messages(&database, &erased, repository_id, 951_001).await?;
    let kept = seed_messages(&database, &other, repository_id, 951_001).await?;
    let catalog_wide = insert_message(
        &database,
        "cmd.vault.backup_policy.apply_requested.v1",
        &json!({"command_type": "vault.backup_policy.apply_requested.v1", "payload": {}}),
    )
    .await?;
    for mode in ["metadata", "track"] {
        attempt(&database, &erased, 951_001, mode).await?;
    }
    attempt(&database, &other, 951_001, "metadata").await?;

    for owner in [&erased, &other] {
        sqlx::query(
            "insert into github_catalog.pending_sync_commands
                 (command_id, account_id, operation_id, mode)
             values ($1, $2, $3, 'full')",
        )
        .bind(Uuid::now_v7())
        .bind(owner.account_id)
        .bind(Uuid::now_v7())
        .execute(database.database.pool())
        .await?;
    }

    let outcome = erase(&database, &erased).await?;

    assert_eq!(outcome, AccountErasureOutcome::Verified);
    let queued: Vec<Uuid> =
        sqlx::query_scalar("select account_id from github_catalog.pending_sync_commands")
            .fetch_all(database.database.pool())
            .await?;
    assert_eq!(queued, [other.account_id]);
    assert_eq!(
        queued_messages(&database).await?,
        kept.into_iter().chain([catalog_wide]).collect()
    );
    let remaining_attempts: Vec<String> =
        sqlx::query_scalar("select owner_ref from github_catalog.repository_action_attempts")
            .fetch_all(database.database.pool())
            .await?;
    assert_eq!(remaining_attempts, vec![other.reference.clone()]);
    assert_eq!(
        count(
            &database,
            "select count(*) from github_catalog.github_accounts"
        )
        .await?,
        1
    );
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn erasure_takes_the_place_of_a_repository_from_the_erased_user_only() -> TestResult {
    let database = TestDatabase::create().await?;
    let erased = owner(&database).await?;
    let kept = owner(&database).await?;
    let own = repository(&database, 1).await?;
    let shared = repository(&database, 2).await?;
    let now = time::OffsetDateTime::UNIX_EPOCH;
    for (owner, repository_id) in [(&erased, own), (&erased, shared), (&kept, shared)] {
        enter_user_repository(&database.database, &owner.reference, repository_id, now).await?;
    }
    sqlx::query(
        "insert into github_catalog.repository_profiles
             (repository_id, stargazers_count, fetched_at)
         select repository_id, 1, now() from github_catalog.repositories",
    )
    .execute(database.database.pool())
    .await?;

    erase(&database, &erased).await?;

    let left: Vec<(String, Uuid)> =
        sqlx::query_as("select owner_ref, repository_id from github_catalog.user_repositories")
            .fetch_all(database.database.pool())
            .await?;
    assert_eq!(left, [(kept.reference.clone(), shared)]);
    let profiles: Vec<Uuid> =
        sqlx::query_scalar("select repository_id from github_catalog.repository_profiles")
            .fetch_all(database.database.pool())
            .await?;
    assert_eq!(profiles, [shared]);
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn every_foreign_key_into_repositories_is_classified() -> TestResult {
    let database = TestDatabase::create().await?;
    let referencing: Vec<String> = sqlx::query_scalar(
        "select distinct c.conrelid::regclass::text
         from pg_constraint c
         where c.contype = 'f' and c.confrelid = 'github_catalog.repositories'::regclass
         order by 1",
    )
    .fetch_all(database.database.pool())
    .await?;
    let classification = erasure_table_classification();
    let classified: BTreeSet<String> = classification
        .owner_references
        .iter()
        .chain(classification.catalog_children)
        .map(|table| format!("github_catalog.{table}"))
        .collect();
    let referencing: BTreeSet<String> = referencing.into_iter().collect();

    assert_eq!(
        referencing, classified,
        "every foreign key into repositories must be classified exactly once"
    );
    assert!(
        classification
            .owner_references
            .iter()
            .all(|table| !classification.catalog_children.contains(table)),
        "a table is either an owner reference or a catalog child"
    );
    database.cleanup().await?;
    Ok(())
}
