//! A token that GitHub refuses: the account needs a new one, and its owner is told once.

use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::rate_limit::{RateLimitLedger, TokenRef};
use ratatoskr_github_catalog::test_support::TestDatabase;
use ratatoskr_github_catalog::{
    CredentialKey, MutationContext, MutationRequest, MutationSource, RepositoryRef,
    TokenPermission, TokenPermissions, VerifiedGithubAccount, accept_sync_command, connect_pat,
    execute_mutation, register_pat, run_next_sync_command,
};
use ratatoskr_notification_contracts::{NotificationClass, NotificationRaised};
use secrecy::SecretString;
use serde_json::{Value, json};
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const USER: Uuid = Uuid::from_u128(0x018f_0000_0000_7000_8000_0000_0000_0f01);
const KEY_HEX: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

struct Fixture {
    database: TestDatabase,
    server: MockServer,
    key: CredentialKey,
    account_id: Uuid,
}

impl Fixture {
    /// A connected account, and a GitHub that answers everything with `status`.
    async fn answering(status: u16) -> Result<Self, Box<dyn std::error::Error>> {
        let database = TestDatabase::create().await?;
        let key = CredentialKey::from_hex(KEY_HEX, "test-1")?;
        let account_id = connect_pat(
            &database.database,
            USER,
            SecretString::from("synthetic-first-token"),
            &key,
            &verified(),
        )
        .await?;
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        Ok(Self {
            database,
            server,
            key,
            account_id,
        })
    }

    /// Runs one scheduled synchronization and returns the error that its operation is told, if any.
    async fn synchronize(&self) -> Result<Value, Box<dyn std::error::Error>> {
        let operation = format!("operation:{}", Uuid::now_v7());
        let envelope = json!({
            "command_id": Uuid::now_v7(),
            "command_type": "github.sync.requested.v1",
            "issued_at": "2026-08-25T00:00:00Z",
            "producer": "ratatoskr-platform",
            "aggregate_id": operation,
            "correlation_id": operation,
            "tenant_id": format!("user:{USER}"),
            "schema_version": 1,
            "payload": { "mode": "incremental" },
        });
        let mut transaction = self.database.database.pool().begin().await?;
        accept_sync_command(&mut transaction, envelope.to_string().as_bytes()).await?;
        transaction.commit().await?;
        run_next_sync_command(
            &self.database.database,
            &ReqwestGithubApi::for_base_url(&self.server.uri())?,
            Some(&self.key),
            &RateLimitLedger::new(),
        )
        .await?;
        let error: Option<Value> = sqlx::query_scalar(
            "select payload #> '{payload,error}' from github_catalog.outbox
             where subject = 'evt.platform.operation.reported.v1' and payload ->> 'aggregate_id' = $1
             order by position desc limit 1",
        )
        .bind(operation)
        .fetch_one(self.database.database.pool())
        .await?;
        Ok(error.unwrap_or_default())
    }

    async fn status(&self) -> Result<String, sqlx::Error> {
        sqlx::query_scalar("select status from github_catalog.github_accounts")
            .fetch_one(self.database.database.pool())
            .await
    }

    async fn notifications(&self) -> Result<Vec<NotificationRaised>, Box<dyn std::error::Error>> {
        let rows: Vec<(Uuid, Value)> = sqlx::query_as(
            "select message_id, payload from github_catalog.outbox
             where subject = 'evt.platform.notification.raised.v1' order by position",
        )
        .fetch_all(self.database.database.pool())
        .await?;
        rows.into_iter()
            .map(|(message_id, payload)| {
                let envelope = EventEnvelope::from_json(payload.to_string().as_bytes())?;
                assert_eq!(envelope.event_id.0, message_id);
                assert_eq!(envelope.producer.as_str(), "ratatoskr-github");
                assert_eq!(
                    envelope.tenant_id.map(|tenant| tenant.to_string()),
                    Some(format!("user:{USER}"))
                );
                Ok(envelope.payload_as()?)
            })
            .collect()
    }
}

fn verified() -> VerifiedGithubAccount {
    VerifiedGithubAccount {
        provider_user_id: 1,
        login: "octocat".to_owned(),
        granted_scopes: Vec::new(),
        permissions: TokenPermissions {
            granted: vec![TokenPermission::StarringRead],
            missing: Vec::new(),
            unverified: vec![TokenPermission::StarringWrite],
        },
    }
}

#[tokio::test]
async fn a_refused_token_is_told_once_until_the_next_reconnect() -> TestResult {
    let fixture = Fixture::answering(401).await?;

    let error = fixture.synchronize().await?;

    assert_eq!(error["code"], "github.sync.reauthorization_required");
    assert_eq!(error["retryable"], false);
    assert_eq!(fixture.status().await?, "reauthorization_required");
    let requests = fixture.server.received_requests().await.unwrap_or_default();
    assert_eq!(requests.len(), 1, "the star lists need the same token");
    let raised = fixture.notifications().await?;
    let [raised] = raised.as_slice() else {
        return Err(format!("one notification, got {raised:?}").into());
    };
    assert_eq!(raised.class, NotificationClass::OperationFailed);
    assert_eq!(raised.recipient.to_string(), format!("user:{USER}"));
    assert_eq!(raised.title.to_string(), "GitHub needs a new token");
    let message = raised.message.as_ref().ok_or("a message")?.to_string();
    assert!(message.contains("octocat"), "{message}");
    assert!(
        message.contains(&format!("reconnect-pat {}", fixture.account_id)),
        "the text says what to do next: {message}"
    );

    // The next scheduled run is refused without a request to GitHub and without another text.
    let error = fixture.synchronize().await?;
    assert_eq!(error["code"], "github.sync.reauthorization_required");
    let requests = fixture.server.received_requests().await.unwrap_or_default();
    assert_eq!(requests.len(), 1);
    assert_eq!(fixture.notifications().await?.len(), 1);

    register_pat(
        &fixture.database.database,
        fixture.account_id,
        SecretString::from("synthetic-second-token"),
        &fixture.key,
        &verified(),
    )
    .await?;
    assert_eq!(fixture.status().await?, "connected");
    fixture.synchronize().await?;
    assert_eq!(fixture.status().await?, "reauthorization_required");
    assert_eq!(fixture.notifications().await?.len(), 2);
    fixture.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn another_failure_of_github_does_not_disconnect_the_account() -> TestResult {
    for status in [403, 500] {
        let fixture = Fixture::answering(status).await?;
        let error = fixture.synchronize().await?;
        assert_eq!(error["code"], "github.sync.provider_failed", "{status}");
        assert_eq!(fixture.status().await?, "connected", "{status}");
        assert_eq!(fixture.notifications().await?, [], "{status}");
        fixture.database.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_refusal_of_the_old_token_does_not_disconnect_the_new_one() -> TestResult {
    let fixture = Fixture::answering(401).await?;
    // The token was replaced while the request with the old one was on its way.
    sqlx::query(
        "update github_catalog.github_account_credentials
         set updated_at = now() + interval '1 minute'",
    )
    .execute(fixture.database.database.pool())
    .await?;

    let error = fixture.synchronize().await?;

    assert_eq!(error["code"], "github.sync.provider_failed");
    assert_eq!(fixture.status().await?, "connected");
    assert_eq!(fixture.notifications().await?, []);
    fixture.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_write_with_a_refused_token_disconnects_the_account() -> TestResult {
    let fixture = Fixture::answering(401).await?;
    execute_mutation(
        &fixture.database.database,
        &ReqwestGithubApi::for_base_url(&fixture.server.uri())?,
        &RateLimitLedger::new(),
        &TokenRef::from_label("reauthorization"),
        Some("synthetic-first-token"),
        &MutationContext {
            account_id: fixture.account_id,
            principal: format!("user:{USER}"),
            source: MutationSource::Web,
        },
        MutationRequest::Star {
            repository: RepositoryRef {
                provider_repository_id: 1,
                owner: "acme".to_owned(),
                name: "widget".to_owned(),
            },
            idempotency_key: "star-1".to_owned(),
        },
    )
    .await?;

    assert_eq!(fixture.status().await?, "reauthorization_required");
    assert_eq!(fixture.notifications().await?.len(), 1);
    fixture.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn the_state_and_the_notification_are_stored_together() -> TestResult {
    let fixture = Fixture::answering(401).await?;
    sqlx::raw_sql(
        "create function github_catalog.refuse_notification() returns trigger language plpgsql as
         $$ begin
             if new.subject like '%notification%' then raise exception 'synthetic'; end if;
             return new;
         end $$;
         create trigger refuse_notification before insert on github_catalog.outbox
         for each row execute function github_catalog.refuse_notification();",
    )
    .execute(fixture.database.database.pool())
    .await?;

    fixture.synchronize().await?;

    assert_eq!(fixture.status().await?, "connected");
    fixture.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn the_lists_alone_can_find_the_refusal() -> TestResult {
    let fixture = Fixture::answering(500).await?;
    fixture.server.reset().await;
    Mock::given(method("GET"))
        .and(path("/user/starred"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&fixture.server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&fixture.server)
        .await;

    fixture.synchronize().await?;

    assert_eq!(fixture.status().await?, "reauthorization_required");
    assert_eq!(fixture.notifications().await?.len(), 1);
    fixture.database.cleanup().await?;
    Ok(())
}
