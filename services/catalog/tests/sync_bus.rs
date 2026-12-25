//! `cmd.github.sync.requested.v1` from the bus to the operation reports, against a real `JetStream`
//! broker, a wiremock GitHub and a disposable database.

use std::time::Duration;

use async_nats::jetstream;
use futures_util::StreamExt as _;
use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::test_support::TestDatabase;
use ratatoskr_github_catalog::{
    CredentialKey, TokenPermissions, VerifiedGithubAccount, connect_pat,
};
use ratatoskr_github_catalog_service::bus::Workers;
use ratatoskr_github_catalog_service::sync_worker::SyncWorker;
use ratatoskr_operation_contracts::{OperationReported, OperationStatus};
use secrecy::SecretString;
use serde_json::json;
use uuid::Uuid;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod bus_support;
mod reserved_port;
use bus_support::{
    BROKER, COMMANDS_STREAM, EVENTS_STREAM, GITHUB_DURABLES, REPORTED_SUBJECT, Running,
    SYNC_DURABLE, SYNC_SUBJECT, TestResult, broker_url, eventually, provision, publish_acked,
    test_settings,
};

const PAT: &str = "synthetic-pat-for-sync-bus";
const KEY_HEX: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

/// What the operation of a command that succeeds is told, in order.
const COMPLETE: [OperationStatus; 4] = [
    OperationStatus::Queued,
    OperationStatus::Running,
    OperationStatus::Running,
    OperationStatus::Succeeded,
];

/// A GitHub with one star and no lists, which slows each star page down by `delay`.
async fn github(delay: Duration) -> MockServer {
    let server = MockServer::start().await;
    let star = json!([{
        "starred_at": "2026-06-20T00:00:00Z",
        "repo": {
            "id": 300_000_201, "full_name": "acme/over-the-bus", "description": null,
            "language": "Rust", "stargazers_count": 1, "topics": [],
            "default_branch": "main", "pushed_at": null
        }
    }]);
    for (page, body) in [("1", star), ("2", json!([]))] {
        Mock::given(method("GET"))
            .and(path("/user/starred"))
            .and(query_param("page", page))
            .and(header("authorization", format!("Bearer {PAT}").as_str()))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(body)
                    .set_delay(delay),
            )
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "viewer": {"lists": {
                    "pageInfo": {"hasNextPage": false, "endCursor": null}, "edges": []
                }},
                "rateLimit": {"cost": 1, "remaining": 4998, "resetAt": "2026-08-25T22:00:00Z"}
            }
        })))
        .mount(&server)
        .await;
    server
}

async fn start(
    database: &TestDatabase,
    github: &MockServer,
) -> Result<Running, Box<dyn std::error::Error>> {
    let worker = SyncWorker::new(
        ReqwestGithubApi::for_base_url(&github.uri())?,
        Some(CredentialKey::from_hex(KEY_HEX, "test-1")?),
    );
    let workers = Workers {
        sync_worker: Some(worker),
        ..Workers::default()
    };
    Running::start(&test_settings(), database, workers).await
}

async fn connected_user(database: &TestDatabase) -> Result<Uuid, Box<dyn std::error::Error>> {
    let user = Uuid::now_v7();
    connect_pat(
        &database.database,
        user,
        SecretString::from(PAT.to_owned()),
        &CredentialKey::from_hex(KEY_HEX, "test-1")?,
        &VerifiedGithubAccount {
            provider_user_id: 1,
            login: "octocat".to_owned(),
            granted_scopes: Vec::new(),
            permissions: TokenPermissions::default(),
        },
    )
    .await?;
    Ok(user)
}

/// Publishes the envelope of Platform's scheduler and returns its operation.
async fn publish_command(
    context: &jetstream::Context,
    user: Uuid,
) -> Result<Uuid, Box<dyn std::error::Error>> {
    let operation_id = Uuid::now_v7();
    let command = command(Uuid::now_v7(), operation_id, user);
    publish_acked(
        context,
        SYNC_SUBJECT,
        Uuid::now_v7(),
        serde_json::to_vec(&command)?,
    )
    .await?;
    Ok(operation_id)
}

fn command(command_id: Uuid, operation_id: Uuid, user: Uuid) -> serde_json::Value {
    json!({
        "command_id": command_id,
        "command_type": "github.sync.requested.v1",
        "issued_at": "2026-08-25T00:00:00Z",
        "producer": "ratatoskr-platform",
        "aggregate_id": format!("operation:{operation_id}"),
        "correlation_id": format!("operation:{operation_id}"),
        "tenant_id": format!("user:{user}"),
        "schema_version": 1,
        "payload": {"mode": "full"},
    })
}

/// The statuses that the events stream holds for `operation_id`, in stream order.
async fn reported(
    context: &jetstream::Context,
    operation_id: Uuid,
) -> Result<Vec<OperationStatus>, Box<dyn std::error::Error>> {
    let stream = context.get_stream(EVENTS_STREAM).await?;
    let consumer = stream
        .create_consumer(jetstream::consumer::pull::Config {
            filter_subject: REPORTED_SUBJECT.to_owned(),
            ack_policy: jetstream::consumer::AckPolicy::None,
            ..jetstream::consumer::pull::Config::default()
        })
        .await?;
    let mut messages = consumer.fetch().max_messages(100).messages().await?;
    let mut statuses = Vec::new();
    while let Some(message) = messages.next().await {
        let message = message.map_err(|error| error.to_string())?;
        let envelope = EventEnvelope::from_json(&message.payload)?;
        let report: OperationReported = envelope.payload_as()?;
        if report.operation_id.0 == operation_id {
            statuses.push(report.status);
        }
    }
    Ok(statuses)
}

async fn terminal(
    context: &jetstream::Context,
    operation_id: Uuid,
) -> Result<Vec<OperationStatus>, Box<dyn std::error::Error>> {
    eventually("a terminal report on the bus", || async {
        let statuses = reported(context, operation_id).await?;
        Ok(statuses
            .last()
            .is_some_and(|status| {
                !matches!(status, OperationStatus::Queued | OperationStatus::Running)
            })
            .then_some(statuses))
    })
    .await
}

/// Deliveries of the sync durable that wait for an acknowledgement or for a fetch.
async fn outstanding(context: &jetstream::Context) -> Result<u64, Box<dyn std::error::Error>> {
    let mut consumer: jetstream::consumer::PullConsumer = context
        .get_consumer_from_stream(SYNC_DURABLE, COMMANDS_STREAM)
        .await?;
    let info = consumer.info().await?;
    Ok(info.num_pending + u64::try_from(info.num_ack_pending)?)
}

#[tokio::test]
async fn a_scheduled_command_synchronizes_the_account_and_reports_its_operation() -> TestResult {
    let _broker = BROKER.lock().await;
    let client = async_nats::connect(&broker_url()).await?;
    let context = provision(&client, &GITHUB_DURABLES).await?;
    let database = TestDatabase::create().await?;
    let user = connected_user(&database).await?;
    let github = github(Duration::ZERO).await;
    let running = start(&database, &github).await?;

    // A message that nobody can answer for is terminated and does not block the next one.
    publish_acked(&context, SYNC_SUBJECT, Uuid::now_v7(), b"{}".to_vec()).await?;
    let operation_id = publish_command(&context, user).await?;

    assert_eq!(terminal(&context, operation_id).await?, COMPLETE);
    assert_eq!(outstanding(&context).await?, 0);
    let starred: i64 =
        sqlx::query_scalar("select count(*) from github_catalog.current_star_state where starred")
            .fetch_one(database.database.pool())
            .await?;
    assert_eq!(starred, 1);
    running.stop().await?;
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_restart_during_the_scan_finishes_the_command_without_a_redelivery() -> TestResult {
    let _broker = BROKER.lock().await;
    let client = async_nats::connect(&broker_url()).await?;
    let context = provision(&client, &GITHUB_DURABLES).await?;
    let database = TestDatabase::create().await?;
    let user = connected_user(&database).await?;
    let slow = github(Duration::from_mins(1)).await;
    let running = start(&database, &slow).await?;
    let operation_id = publish_command(&context, user).await?;
    eventually("the scan to reach GitHub", || async {
        let requests = slow.received_requests().await.unwrap_or_default();
        Ok((!requests.is_empty()).then_some(()))
    })
    .await?;
    assert_eq!(
        outstanding(&context).await?,
        0,
        "the message is acknowledged before the scan ends"
    );
    running.stop().await?;

    let fast = github(Duration::ZERO).await;
    let restarted = start(&database, &fast).await?;

    assert_eq!(terminal(&context, operation_id).await?, COMPLETE);
    restarted.stop().await?;
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_command_that_arrives_again_is_neither_run_nor_reported_again() -> TestResult {
    let _broker = BROKER.lock().await;
    let client = async_nats::connect(&broker_url()).await?;
    let context = provision(&client, &GITHUB_DURABLES).await?;
    let database = TestDatabase::create().await?;
    let user = connected_user(&database).await?;
    let github = github(Duration::ZERO).await;
    let running = start(&database, &github).await?;
    let operation_id = Uuid::now_v7();
    let bytes = serde_json::to_vec(&command(Uuid::now_v7(), operation_id, user))?;

    // Another message id each time, so the stream does not drop the repeat: twice before the scan
    // can end, and once after it.
    for _ in 0..2 {
        publish_acked(&context, SYNC_SUBJECT, Uuid::now_v7(), bytes.clone()).await?;
    }
    assert_eq!(terminal(&context, operation_id).await?, COMPLETE);
    publish_acked(&context, SYNC_SUBJECT, Uuid::now_v7(), bytes).await?;
    let next = publish_command(&context, user).await?;
    assert_eq!(terminal(&context, next).await?, COMPLETE);

    assert_eq!(reported(&context, operation_id).await?, COMPLETE);
    assert_eq!(outstanding(&context).await?, 0);
    running.stop().await?;
    database.cleanup().await?;
    Ok(())
}
