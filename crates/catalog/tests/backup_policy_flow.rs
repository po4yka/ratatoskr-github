//! Desired backup-policy publication behavior.

#![expect(
    clippy::expect_used,
    reason = "integration tests stop immediately when their disposable fixture fails"
)]

use ratatoskr_backup_contracts::{
    PolicyAcknowledged, PolicyOutcome, PolicyRejectionCode, PolicyRejectionReason,
};
use ratatoskr_github_catalog::{
    BackupPolicyInput, PublicationOutcome, derive_backup_policy, latest_backup_policy_feedback,
    mark_backup_policy_dirty, publish_due_backup_policy, record_backup_policy_acknowledgment,
    test_support::TestDatabase,
};
use ratatoskr_identifiers::{EntityRef, Extensions};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

/// A fixed anchor instant. Every use below is a relative offset from this value, so the anchor
/// itself never needs to be real time.
fn fixed_now() -> OffsetDateTime {
    OffsetDateTime::parse("2026-01-01T00:00:00Z", &Rfc3339).expect("fixed RFC3339 instant")
}

#[test]
fn derived_policy_contains_only_mirror_governed_repositories() {
    let policy = derive_backup_policy(
        1,
        &[
            BackupPolicyInput::mirror(
                "repository:018f0000-0000-7000-8000-000000000501",
                "daily",
                "critical",
                Some(2_147_483_648),
                vec![("refs_matching", "refs/heads/scratch/*")],
            ),
            BackupPolicyInput::excluded("repository:018f0000-0000-7000-8000-000000000502"),
        ],
    )
    .expect("policy derives");

    assert_eq!(policy.repositories.len(), 1);
    assert_eq!(policy.repositories[0].size_hint_bytes, Some(2_147_483_648));
}

#[tokio::test]
async fn published_policy_versions_advance_only_when_derived_state_changes() {
    let fixture = TestDatabase::create().await.expect("test database");
    insert_tracked_mirror(&fixture, "daily", "standard").await;
    let now = fixed_now();
    mark_backup_policy_dirty(&fixture.database, now)
        .await
        .expect("dirty");
    assert_eq!(
        publish_due_backup_policy(&fixture.database, now)
            .await
            .expect("pending"),
        PublicationOutcome::Pending
    );
    assert_eq!(
        publish_due_backup_policy(&fixture.database, now + Duration::seconds(60))
            .await
            .expect("first"),
        PublicationOutcome::Published { policy_version: 1 }
    );
    let exclusions: serde_json::Value = sqlx::query_scalar("select payload->'payload'->'policy'->'repositories'->0->'exclusions' from github_catalog.outbox where subject = 'cmd.vault.backup_policy.apply_requested.v1'")
        .fetch_one(fixture.database.pool()).await.expect("published exclusions");
    assert_eq!(exclusions[0]["expression"], "refs/heads/scratch/*");
    assert_eq!(
        publish_due_backup_policy(&fixture.database, now + Duration::seconds(61))
            .await
            .expect("unchanged"),
        PublicationOutcome::Pending
    );
    sqlx::query("update github_catalog.backup_policies set priority_hint = 'critical'")
        .execute(fixture.database.pool())
        .await
        .expect("change policy");
    mark_backup_policy_dirty(&fixture.database, now + Duration::seconds(70))
        .await
        .expect("dirty second");
    assert_eq!(
        publish_due_backup_policy(&fixture.database, now + Duration::seconds(130))
            .await
            .expect("second"),
        PublicationOutcome::Published { policy_version: 2 }
    );
    let count: i64 = sqlx::query_scalar("select count(*) from github_catalog.outbox where subject = 'cmd.vault.backup_policy.apply_requested.v1'").fetch_one(fixture.database.pool()).await.expect("count");
    assert_eq!(count, 2);
    fixture.cleanup().await.expect("cleanup");
}

#[tokio::test]
async fn burst_policy_changes_publish_once_after_the_trailing_deadline() {
    let fixture = TestDatabase::create().await.expect("test database");
    insert_tracked_mirror(&fixture, "daily", "standard").await;
    let now = fixed_now();
    mark_backup_policy_dirty(&fixture.database, now)
        .await
        .expect("first dirty");
    mark_backup_policy_dirty(&fixture.database, now + Duration::seconds(30))
        .await
        .expect("second dirty");
    assert_eq!(
        publish_due_backup_policy(&fixture.database, now + Duration::seconds(89))
            .await
            .expect("early"),
        PublicationOutcome::Pending
    );
    assert_eq!(
        publish_due_backup_policy(&fixture.database, now + Duration::seconds(90))
            .await
            .expect("due"),
        PublicationOutcome::Published { policy_version: 1 }
    );
    fixture.cleanup().await.expect("cleanup");
}

#[tokio::test]
async fn rejected_acknowledgment_is_recorded_once_under_redelivery() {
    let fixture = TestDatabase::create().await.expect("test database");
    let acknowledgment = PolicyAcknowledged {
        acknowledged_policy_version: 2,
        outcome: PolicyOutcome::Rejected,
        reasons: vec![PolicyRejectionReason {
            code: PolicyRejectionCode::RepositoryUnknownInCatalog,
            repository_ref: Some(
                EntityRef::parse("repository:018f0000-0000-7000-8000-000000000501")
                    .expect("reference"),
            ),
        }],
        last_applied_policy_version: 1,
        extensions: Extensions::default(),
    };
    let message_id = Uuid::now_v7();
    let mut connection = fixture.database.pool().acquire().await.expect("connection");
    for _delivery in 0..2 {
        record_backup_policy_acknowledgment(&mut connection, message_id, &acknowledgment)
            .await
            .expect("record");
    }
    let recorded: i64 =
        sqlx::query_scalar("select count(*) from github_catalog.backup_policy_feedback")
            .fetch_one(&mut *connection)
            .await
            .expect("count");
    assert_eq!(recorded, 1);
    drop(connection);
    let feedback = latest_backup_policy_feedback(&fixture.database)
        .await
        .expect("feedback")
        .expect("stored");
    assert_eq!(feedback.policy_version, 2);
    assert_eq!(feedback.outcome, PolicyOutcome::Rejected);
    assert_eq!(feedback.last_applied_policy_version, 1);
    fixture.cleanup().await.expect("cleanup");
}

async fn insert_tracked_mirror(fixture: &TestDatabase, cadence: &str, priority: &str) {
    let repository_id = Uuid::now_v7();
    sqlx::query("insert into github_catalog.repositories (repository_id, provider_repository_id, mode) values ($1, $2, 'tracked')")
        .bind(repository_id).bind(91_000_i64).execute(fixture.database.pool()).await.expect("repository");
    sqlx::query("insert into github_catalog.backup_policies (backup_policy_id, repository_id, policy_level, mirror_cadence, priority_hint, size_hint_bytes, exclusions) values ($1, $2, 'git_mirror', $3, $4, 1024, $5)")
        .bind(Uuid::now_v7()).bind(repository_id).bind(cadence).bind(priority)
        .bind(serde_json::json!([{ "scope": "refs_matching", "expression": "refs/heads/scratch/*" }]))
        .execute(fixture.database.pool()).await.expect("policy");
}
