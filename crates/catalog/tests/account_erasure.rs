//! GitHub Catalog owner-erasure behavior.

use ratatoskr_github_catalog::test_support::TestDatabase;
use ratatoskr_github_catalog::{
    AccountErasureError, CredentialKey, TokenPermissions, VerifiedGithubAccount, connect_pat,
    erase_account,
};
use ratatoskr_identifiers::{Extensions, OperationId, TenantRef};
use ratatoskr_operation_contracts::{AccountErasureOutcome, AccountErasureRequested};
use secrecy::SecretString;
use serde_json::json;
use uuid::Uuid;

mod erasure_support;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// An owner who connected an account with a personal access token.
async fn connected_owner(database: &TestDatabase) -> Result<TenantRef, Box<dyn std::error::Error>> {
    let user = Uuid::now_v7();
    connect_pat(
        &database.database,
        user,
        SecretString::from("synthetic-personal-access-token"),
        &CredentialKey::from_hex(
            "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
            "key-2026-08",
        )?,
        &VerifiedGithubAccount {
            provider_user_id: 42,
            login: "verified-login".to_owned(),
            granted_scopes: vec!["repo".to_owned()],
            permissions: TokenPermissions::default(),
        },
    )
    .await?;
    Ok(TenantRef::parse(&format!("user:{user}"))?)
}

fn request() -> AccountErasureRequested {
    AccountErasureRequested {
        operation_id: OperationId::new_v7(),
        extensions: Extensions::default(),
    }
}

/// The accounts and the credentials that are left.
async fn left(database: &TestDatabase) -> Result<(i64, i64), Box<dyn std::error::Error>> {
    Ok(sqlx::query_as(
        "select (select count(*) from github_catalog.github_accounts),
                (select count(*) from github_catalog.github_account_credentials)",
    )
    .fetch_one(database.database.pool())
    .await?)
}

#[tokio::test]
async fn erasure_deletes_the_token_and_does_not_claim_that_it_is_revoked() -> TestResult {
    let database = TestDatabase::create().await?;
    let tenant = connected_owner(&database).await?;
    let seeded = seed_owner_event_state(&database, &tenant, &tenant.to_string()).await?;
    let request = request();

    let acknowledgement = erase_account(&database.database, tenant, &request).await?;

    assert_eq!(acknowledgement.operation_id, request.operation_id);
    assert_eq!(
        acknowledgement.outcome,
        AccountErasureOutcome::IncompleteExternalGrantRevocation,
        "the token stays valid at GitHub until the owner deletes it there"
    );
    assert_eq!(left(&database).await?, (0, 0));
    for (table, message_id) in seeded {
        let remaining: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select count(*) from github_catalog.{table} where message_id = $1"
        )))
        .bind(message_id)
        .fetch_one(database.database.pool())
        .await?;
        assert_eq!(remaining, 0, "owner-keyed {table} state must be gone");
    }
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn erasure_of_an_owner_without_a_token_is_verified() -> TestResult {
    let database = TestDatabase::create().await?;
    let tenant = TenantRef::parse(&format!("user:{}", Uuid::now_v7()))?;
    // The token of another owner does not change the answer.
    connected_owner(&database).await?;

    let acknowledgement = erase_account(&database.database, tenant, &request()).await?;

    assert_eq!(acknowledgement.outcome, AccountErasureOutcome::Verified);
    assert_eq!(left(&database).await?, (1, 1));
    database.cleanup().await?;
    Ok(())
}

/// Seeds one outbox row and one inbox row in the shapes the real producers write.
async fn seed_owner_event_state(
    database: &TestDatabase,
    tenant: &TenantRef,
    owner_ref: &str,
) -> Result<Vec<(&'static str, Uuid)>, Box<dyn std::error::Error>> {
    let owner = erasure_support::Owner {
        tenant: *tenant,
        reference: owner_ref.to_owned(),
        account_id: Uuid::now_v7(),
    };
    let repository_id = erasure_support::repository(database, 953_001).await?;
    let request =
        serde_json::to_value(erasure_support::requested(&owner, repository_id, 953_001)?)?;
    let outbox = erasure_support::insert_event(
        database,
        "outbox_events",
        "evt.knowledge.repository_analysis.requested.v1",
        &request,
    )
    .await?;
    let inbox = erasure_support::insert_event(
        database,
        "inbox_events",
        "github.sync.requested.v1",
        &json!({"tenant_id": owner_ref, "payload": {"account": owner_ref}}),
    )
    .await?;
    Ok(vec![("outbox_events", outbox), ("inbox_events", inbox)])
}

#[tokio::test]
async fn redelivered_erasure_returns_the_recorded_outcome() -> TestResult {
    let database = TestDatabase::create().await?;
    let tenant = connected_owner(&database).await?;
    let request = request();

    let first = erase_account(&database.database, tenant, &request).await?;
    let second = erase_account(&database.database, tenant, &request).await?;

    assert_eq!(
        first.outcome,
        AccountErasureOutcome::IncompleteExternalGrantRevocation
    );
    assert_eq!(
        second.outcome, first.outcome,
        "a redelivery must return the recorded outcome, not recompute it from surviving state"
    );
    assert_eq!(second.operation_id, request.operation_id);
    let ledger: Vec<String> =
        sqlx::query_scalar("select outcome from github_catalog.account_erasure_operations")
            .fetch_all(database.database.pool())
            .await?;
    assert_eq!(ledger, ["incomplete_external_grant_revocation"]);
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_reused_operation_id_for_a_different_owner_is_a_mismatch() -> TestResult {
    let database = TestDatabase::create().await?;
    let tenant = connected_owner(&database).await?;
    let request = request();
    erase_account(&database.database, tenant, &request).await?;
    let stranger = TenantRef::parse(&format!("user:{}", Uuid::now_v7()))?;

    let reused = erase_account(&database.database, stranger, &request).await;

    assert!(
        matches!(reused, Err(AccountErasureError::OperationOwnerMismatch)),
        "a reused operation id must be refused, got {reused:?}"
    );
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn ledger_row_commits_atomically_with_owner_data() -> TestResult {
    let database = TestDatabase::create().await?;
    let tenant = connected_owner(&database).await?;
    sqlx::query(
        "create function github_catalog.fail_after_ledger() returns trigger language plpgsql as
         $$ begin raise exception 'injected failure after the ledger insert'; end $$",
    )
    .execute(database.database.pool())
    .await?;
    sqlx::query(
        "create trigger fail_after_ledger after insert on github_catalog.account_erasure_operations
         for each row execute function github_catalog.fail_after_ledger()",
    )
    .execute(database.database.pool())
    .await?;

    let result = erase_account(&database.database, tenant, &request()).await;

    assert!(
        result.is_err(),
        "the injected failure must fail the erasure"
    );
    let ledger: i64 =
        sqlx::query_scalar("select count(*) from github_catalog.account_erasure_operations")
            .fetch_one(database.database.pool())
            .await?;
    assert_eq!(
        left(&database).await?,
        (1, 1),
        "the owner data deletion must roll back with the ledger"
    );
    assert_eq!(ledger, 0, "the ledger row must roll back with the deletion");
    database.cleanup().await?;
    Ok(())
}
