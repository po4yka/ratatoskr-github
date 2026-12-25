//! The two sync schedules of a user, registered with Platform through the outbox.

use std::collections::BTreeMap;

use ratatoskr_event_envelope::CommandEnvelope;
use ratatoskr_github_catalog::provider::ProviderError;
use ratatoskr_github_catalog::test_support::TestDatabase;
use ratatoskr_github_catalog::{
    CredentialKey, TokenPermissions, VerifiedGithubAccount, connect_pat, note_refused_token,
    register_pat, register_sync_schedules,
};
use ratatoskr_operation_contracts::PlatformScheduleRegistrationRequested;
use secrecy::SecretString;
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const USER: Uuid = Uuid::from_u128(0x018f_0000_0000_7000_8000_0000_0000_1001);
const OTHER_USER: Uuid = Uuid::from_u128(0x018f_0000_0000_7000_8000_0000_0000_1002);
const SUBJECT: &str = "cmd.platform.schedule.registration_requested.v1";

fn key() -> Result<CredentialKey, Box<dyn std::error::Error>> {
    Ok(CredentialKey::from_hex(&"ab".repeat(32), "test-1")?)
}

fn verified(provider_user_id: i64) -> VerifiedGithubAccount {
    VerifiedGithubAccount {
        provider_user_id,
        login: format!("user-{provider_user_id}"),
        granted_scopes: Vec::new(),
        permissions: TokenPermissions::default(),
    }
}

async fn connect(
    database: &TestDatabase,
    user: Uuid,
    provider_user_id: i64,
) -> Result<Uuid, Box<dyn std::error::Error>> {
    Ok(connect_pat(
        &database.database,
        user,
        SecretString::from("synthetic-first-token"),
        &key()?,
        &verified(provider_user_id),
    )
    .await?)
}

/// The registrations that wait for the relay, by the name of the schedule. A name that waits twice
/// is an error, because the relay does not keep the order of two messages.
async fn waiting(
    database: &TestDatabase,
) -> Result<BTreeMap<String, PlatformScheduleRegistrationRequested>, Box<dyn std::error::Error>> {
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(
        "select message_id, payload from github_catalog.outbox
         where subject = $1 and published_at is null order by position",
    )
    .bind(SUBJECT)
    .fetch_all(database.database.pool())
    .await?;
    let mut registrations = BTreeMap::new();
    for (message_id, payload) in rows {
        let envelope = CommandEnvelope::from_json(payload.to_string().as_bytes())?;
        assert_eq!(envelope.command_id.0, message_id);
        assert_eq!(envelope.producer.as_str(), "ratatoskr-github");
        let registration: PlatformScheduleRegistrationRequested = envelope.payload_as()?;
        assert_eq!(
            envelope.tenant_id.map(|tenant| tenant.to_string()),
            Some(format!("user:{}", registration.owner_user_id)),
            "account erasure finds the message by its tenant"
        );
        let name = registration.name.to_string();
        assert!(
            registrations.insert(name.clone(), registration).is_none(),
            "{name} waits twice"
        );
    }
    Ok(registrations)
}

async fn publish_everything(database: &TestDatabase) -> TestResult {
    sqlx::query("update github_catalog.outbox set published_at = now()")
        .execute(database.database.pool())
        .await?;
    Ok(())
}

fn enabled(registrations: &BTreeMap<String, PlatformScheduleRegistrationRequested>) -> Vec<bool> {
    registrations.values().map(|entry| entry.enabled).collect()
}

#[tokio::test]
async fn connecting_registers_both_schedules_of_the_user() -> TestResult {
    let database = TestDatabase::create().await?;
    connect(&database, USER, 1).await?;

    let registrations = waiting(&database).await?;

    let expected = [
        ("full-sync", "30 4 * * *", "full"),
        ("incremental-sync", "*/5 * * * *", "incremental"),
    ];
    assert_eq!(registrations.len(), expected.len());
    for (name, cron, mode) in expected {
        let registration = registrations
            .get(&format!("{name}-{USER}"))
            .ok_or("the schedule is registered")?;
        assert_eq!(
            serde_json::to_value(registration)?,
            json!({
                "service_name": "ratatoskr-github",
                "name": format!("{name}-{USER}"),
                "owner_user_id": USER,
                "cron_expression": cron,
                "command_type": "github.sync.requested.v1",
                "operation_kind": "github.sync",
                "payload": {"mode": mode},
                "enabled": true,
            })
        );
    }
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn two_users_never_share_a_schedule() -> TestResult {
    let database = TestDatabase::create().await?;
    connect(&database, USER, 1).await?;
    connect(&database, OTHER_USER, 2).await?;

    let registrations = waiting(&database).await?;

    assert_eq!(registrations.len(), 4);
    for (name, registration) in registrations {
        assert!(name.ends_with(&registration.owner_user_id.to_string()));
    }
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_refused_token_stops_the_schedules_until_the_reconnect() -> TestResult {
    let database = TestDatabase::create().await?;
    let account_id = connect(&database, USER, 1).await?;

    // The first registrations still wait, so the refusal must replace them.
    note_refused_token(
        &database.database,
        account_id,
        OffsetDateTime::now_utc(), // wall-clock: compared with the clock of the database
        &ProviderError::TokenRefused,
    )
    .await?;
    assert_eq!(enabled(&waiting(&database).await?), [false, false]);

    register_pat(
        &database.database,
        account_id,
        SecretString::from("synthetic-second-token"),
        &key()?,
        &verified(1),
    )
    .await?;
    assert_eq!(enabled(&waiting(&database).await?), [true, true]);
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_lost_registration_is_sent_again_with_the_state_of_the_account() -> TestResult {
    let database = TestDatabase::create().await?;
    connect(&database, USER, 1).await?;
    let refused = connect(&database, OTHER_USER, 2).await?;
    sqlx::query(
        "update github_catalog.github_accounts set status = 'reauthorization_required'
         where account_id = $1",
    )
    .bind(refused)
    .execute(database.database.pool())
    .await?;
    publish_everything(&database).await?;
    assert!(waiting(&database).await?.is_empty());

    // Twice, as a service that restarts before the relay ran.
    register_sync_schedules(&database.database).await?;
    register_sync_schedules(&database.database).await?;

    let registrations = waiting(&database).await?;
    assert_eq!(registrations.len(), 4);
    for registration in registrations.values() {
        assert_eq!(registration.enabled, registration.owner_user_id.0 == USER);
    }
    database.cleanup().await?;
    Ok(())
}
