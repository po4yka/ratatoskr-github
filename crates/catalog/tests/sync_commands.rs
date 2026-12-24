//! Sync commands from acceptance to the terminal operation report: the envelope that the platform
//! scheduler publishes, the durable queue, the scans and what the operation is told.

use std::collections::BTreeSet;

use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::rate_limit::RateLimitLedger;
use ratatoskr_github_catalog::test_support::TestDatabase;
use ratatoskr_github_catalog::{
    AcceptedSyncCommand, CredentialKey, SyncCommandError, SyncStep, TokenPermissions,
    VerifiedGithubAccount, accept_sync_command, connect_pat, run_next_sync_command,
};
use ratatoskr_operation_contracts::{OperationReported, OperationStatus};
use secrecy::SecretString;
use serde_json::json;
use uuid::Uuid;
use wiremock::matchers::{body_string_contains, header, method, path, query_param};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const USER: Uuid = Uuid::from_u128(0x018f_0000_0000_7000_8000_0000_0000_0e01);
const OPERATION: Uuid = Uuid::from_u128(0x018f_0000_0000_7000_8000_0000_0000_0e02);
const PAT: &str = "synthetic-pat-for-sync";
const KEY_HEX: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
/// A rate-limit reset in the year 2100, so the real clock never reaches it.
const FAR_FUTURE_RESET: &str = "4102444800";

/// The envelope that the platform scheduler publishes for `github.sync.requested.v1`.
fn envelope(command_id: Uuid, payload: &serde_json::Value) -> serde_json::Value {
    json!({
        "command_id": command_id,
        "command_type": "github.sync.requested.v1",
        "issued_at": "2026-08-25T00:00:00Z",
        "producer": "ratatoskr-platform",
        "aggregate_id": format!("operation:{OPERATION}"),
        "correlation_id": format!("operation:{OPERATION}"),
        "tenant_id": format!("user:{USER}"),
        "schema_version": 1,
        "payload": payload,
    })
}

fn key() -> Result<CredentialKey, Box<dyn std::error::Error>> {
    Ok(CredentialKey::from_hex(KEY_HEX, "test-1")?)
}

/// A database with the connected account of [`USER`].
async fn connected() -> Result<(TestDatabase, Uuid), Box<dyn std::error::Error>> {
    let database = TestDatabase::create().await?;
    let account_id = connect_pat(
        &database.database,
        USER,
        SecretString::from(PAT.to_owned()),
        &key()?,
        &VerifiedGithubAccount {
            provider_user_id: 1,
            login: "octocat".to_owned(),
            granted_scopes: Vec::new(),
            permissions: TokenPermissions::default(),
        },
    )
    .await?;
    Ok((database, account_id))
}

async fn accept(
    database: &TestDatabase,
    envelope: &serde_json::Value,
) -> Result<AcceptedSyncCommand, SyncCommandError> {
    accept_sync_command(&database.database, envelope.to_string().as_bytes()).await
}

/// Runs the next due command with a fresh rate-limit budget, as a restarted service would.
async fn step(
    database: &TestDatabase,
    server: &MockServer,
) -> Result<SyncStep, Box<dyn std::error::Error>> {
    Ok(run_next_sync_command(
        &database.database,
        &ReqwestGithubApi::for_base_url(&server.uri())?,
        Some(&key()?),
        &RateLimitLedger::new(),
    )
    .await?)
}

/// Makes a waiting command due, as the passing of time would.
async fn make_due(database: &TestDatabase) -> TestResult {
    sqlx::query("update github_catalog.pending_sync_commands set next_attempt_at = now()")
        .execute(database.database.pool())
        .await?;
    Ok(())
}

/// Every operation report in the outbox, oldest first.
async fn reports(
    database: &TestDatabase,
) -> Result<Vec<OperationReported>, Box<dyn std::error::Error>> {
    let rows: Vec<(Uuid, serde_json::Value)> = sqlx::query_as(
        "select message_id, payload from github_catalog.outbox_events
         where subject = 'evt.platform.operation.reported.v1' order by created_at, message_id",
    )
    .fetch_all(database.database.pool())
    .await?;
    let mut reports = Vec::new();
    for (message_id, payload) in rows {
        let envelope = EventEnvelope::from_json(payload.to_string().as_bytes())?;
        assert_eq!(envelope.event_id.0, message_id);
        assert_eq!(envelope.producer.as_str(), "ratatoskr-github");
        assert_eq!(
            envelope.tenant_id.map(|tenant| tenant.to_string()),
            Some(format!("user:{USER}")),
            "Platform applies only a report that names the owner of the operation"
        );
        let report: OperationReported = envelope.payload_as()?;
        report.validate()?;
        assert_eq!(report.operation_id.0, OPERATION);
        reports.push(report);
    }
    Ok(reports)
}

/// The status and stage of every report, oldest first.
async fn progress(
    database: &TestDatabase,
) -> Result<Vec<(OperationStatus, Option<String>)>, Box<dyn std::error::Error>> {
    Ok(reports(database)
        .await?
        .into_iter()
        .map(|report| {
            (
                report.status,
                report.stage.map(|stage| stage.as_str().to_owned()),
            )
        })
        .collect())
}

fn stage(status: OperationStatus, stage: &str) -> (OperationStatus, Option<String>) {
    (status, Some(stage.to_owned()))
}

/// The mode and status of every run, in mode order.
async fn runs(database: &TestDatabase) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as("select mode, status from github_catalog.sync_runs order by mode, started_at")
        .fetch_all(database.database.pool())
        .await
}

fn run(mode: &str, status: &str) -> (String, String) {
    (mode.to_owned(), status.to_owned())
}

async fn count(database: &TestDatabase, table: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select count(*) from github_catalog.{table}"
    )))
    .fetch_one(database.database.pool())
    .await
}

/// Seeds the account's persisted high-water mark so commanded incremental
/// scans have a baseline to bound their window.
async fn seed_watermark(
    database: &ratatoskr_github_catalog::Database,
    account_id: Uuid,
    high_water_mark: &str,
) -> TestResult {
    sqlx::query(
        "insert into github_catalog.star_watermarks (account_id, high_water_mark)
         values ($1, $2::timestamptz)",
    )
    .bind(account_id)
    .bind(high_water_mark)
    .execute(database.pool())
    .await?;
    Ok(())
}

fn starred_item(id: i64, name: &str, starred_at: &str) -> String {
    format!(
        r#"{{"starred_at": "{starred_at}", "repo": {{
            "id": {id},
            "full_name": "{name}",
            "description": null,
            "language": "Rust",
            "stargazers_count": 1,
            "topics": [],
            "default_branch": "main",
            "pushed_at": null
        }}}}"#
    )
}

/// A listing entry whose provider timestamp is absent.
fn starred_item_without_timestamp(id: i64, name: &str) -> String {
    starred_item(id, name, "").replace(r#""starred_at": """#, r#""starred_at": null"#)
}

/// Matches requests that do not carry a named query parameter - the shape
/// of the unordered listing calls a full snapshot makes.
#[derive(Debug)]
struct WithoutQueryParam {
    key: &'static str,
}

impl Match for WithoutQueryParam {
    fn matches(&self, request: &Request) -> bool {
        !request.url.query_pairs().any(|(key, _)| key == self.key)
    }
}

/// Mounts the newest-first listing page a commanded incremental scan fetches.
async fn mount_newest_first_page(server: &MockServer, page: u32, body: String) -> TestResult {
    Mock::given(method("GET"))
        .and(path("/user/starred"))
        .and(query_param("page", page.to_string()))
        .and(query_param("sort", "created"))
        .and(query_param("direction", "desc"))
        .and(header("accept", "application/vnd.github.star+json"))
        .and(header("authorization", format!("Bearer {PAT}").as_str()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(body)
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "4999")
                .insert_header("x-ratelimit-reset", "1787000000"),
        )
        .up_to_n_times(1)
        .mount(server)
        .await;
    Ok(())
}

/// Mounts one unordered listing page - the wire shape a full snapshot uses.
async fn mount_unordered_page(server: &MockServer, page: u32, body: String) -> TestResult {
    Mock::given(method("GET"))
        .and(path("/user/starred"))
        .and(query_param("page", page.to_string()))
        .and(WithoutQueryParam { key: "sort" })
        .and(header("accept", "application/vnd.github.star+json"))
        .and(header("authorization", format!("Bearer {PAT}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .up_to_n_times(1)
        .mount(server)
        .await;
    Ok(())
}

/// Mounts one GraphQL star-list enumeration page matched by continuation.
async fn mount_graphql_page(server: &MockServer, carries_cursor: bool, body: String) -> TestResult {
    let continuation = if carries_cursor {
        r#""after":"MQ""#
    } else {
        r#""after":null"#
    };
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains(continuation))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .up_to_n_times(2)
        .mount(server)
        .await;
    Ok(())
}

/// Mounts the empty GraphQL enumeration the chained star-list snapshot
/// fetches when a test's focus is the star-mode flow.
async fn mount_empty_graphql(server: &MockServer) -> TestResult {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains(r#""after":null"#))
        .respond_with(ResponseTemplate::new(200).set_body_string(lists_page(&[], None)))
        .up_to_n_times(1)
        .mount(server)
        .await;
    Ok(())
}

fn list_edge(gid: &str, name: &str, database_id: i64, name_with_owner: &str) -> serde_json::Value {
    json!({
        "node": {
            "id": gid,
            "name": name,
            "items": {
                "pageInfo": {"hasNextPage": false},
                "edges": [
                    {"node": {"__typename": "Repository", "databaseId": database_id, "nameWithOwner": name_with_owner}}
                ]
            }
        }
    })
}

fn lists_page(edges: &[serde_json::Value], end_cursor: Option<&str>) -> String {
    json!({
        "data": {
            "viewer": {
                "lists": {
                    "pageInfo": {"hasNextPage": true, "endCursor": end_cursor},
                    "edges": edges,
                }
            },
            "rateLimit": {"cost": 1, "remaining": 4998, "resetAt": "2026-08-25T22:00:00Z"},
        }
    })
    .to_string()
}

/// Mounts one starred repository and the empty page that ends the full listing.
async fn mount_full_listing(server: &MockServer, id: i64) -> TestResult {
    let page = format!(
        "[{}]",
        starred_item(id, "acme/commanded", "2026-06-20T00:00:00Z")
    );
    mount_unordered_page(server, 1, page).await?;
    mount_unordered_page(server, 2, "[]".to_owned()).await
}

#[tokio::test]
async fn a_full_command_scans_stars_and_lists_and_reports_success() -> TestResult {
    let (database, _account_id) = connected().await?;
    let server = MockServer::start().await;
    mount_full_listing(&server, 300_000_085).await?;
    mount_graphql_page(
        &server,
        false,
        lists_page(
            &[list_edge(
                "gid://UserList/7",
                "commanded list",
                300_000_085,
                "acme/commanded",
            )],
            Some("MQ"),
        ),
    )
    .await?;
    mount_graphql_page(&server, true, lists_page(&[], None)).await?;

    let command_id = Uuid::now_v7();
    let accepted = accept(&database, &envelope(command_id, &json!({"mode": "full"}))).await?;
    assert_eq!(accepted, AcceptedSyncCommand::Queued);
    assert_eq!(
        progress(&database).await?,
        [(OperationStatus::Queued, None)],
        "the acceptance is reported before any scan"
    );
    assert_eq!(runs(&database).await?, [], "acceptance starts no scan");

    let finished = step(&database, &server).await?;

    assert_eq!(
        finished,
        SyncStep::Finished {
            command_id,
            status: OperationStatus::Succeeded
        }
    );
    assert_eq!(
        runs(&database).await?,
        [run("full", "completed"), run("star_lists", "completed")]
    );
    assert_eq!(
        progress(&database).await?,
        [
            (OperationStatus::Queued, None),
            stage(OperationStatus::Running, "stars"),
            stage(OperationStatus::Running, "star_lists"),
            (OperationStatus::Succeeded, None),
        ]
    );
    assert_eq!(count(&database, "pending_sync_commands").await?, 0);
    assert_eq!(step(&database, &server).await?, SyncStep::Idle);
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_list_failure_leaves_the_stars_and_reports_partial_success() -> TestResult {
    let (database, _account_id) = connected().await?;
    let server = MockServer::start().await;
    mount_full_listing(&server, 300_000_086).await?;
    // What GraphQL answers a token without access to the lists.
    let refused = json!({
        "data": {"viewer": {"lists": null}, "rateLimit": null},
        "errors": [{"type": "FORBIDDEN", "message": "Resource not accessible"}],
    });
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(refused))
        .mount(&server)
        .await;

    accept(
        &database,
        &envelope(Uuid::now_v7(), &json!({"mode": "full"})),
    )
    .await?;
    step(&database, &server).await?;

    let last = reports(&database).await?.pop().ok_or("a report")?;
    assert_eq!(last.status, OperationStatus::PartiallySucceeded);
    assert_eq!(
        last.warnings
            .iter()
            .map(|warning| warning.code.as_str())
            .collect::<Vec<_>>(),
        ["github.sync.star_lists_failed"]
    );
    let starred: i64 =
        sqlx::query_scalar("select count(*) from github_catalog.current_star_state where starred")
            .fetch_one(database.database.pool())
            .await?;
    assert_eq!(starred, 1, "the star snapshot stands");
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_star_failure_does_not_stop_the_lists_and_reports_partial_success() -> TestResult {
    let (database, _account_id) = connected().await?;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user/starred"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    mount_empty_graphql(&server).await?;

    accept(
        &database,
        &envelope(Uuid::now_v7(), &json!({"mode": "incremental"})),
    )
    .await?;
    step(&database, &server).await?;

    assert_eq!(
        runs(&database).await?,
        [run("full", "failed"), run("star_lists", "completed")]
    );
    let last = reports(&database).await?.pop().ok_or("a report")?;
    assert_eq!(last.status, OperationStatus::PartiallySucceeded);
    assert_eq!(
        last.warnings
            .first()
            .map(|warning| warning.code.as_str().to_owned()),
        Some("github.sync.stars_failed".to_owned())
    );
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_command_that_established_nothing_reports_a_retryable_failure() -> TestResult {
    let (database, _account_id) = connected().await?;
    // No mock answers, so GitHub refuses both scans with 404.
    let server = MockServer::start().await;

    accept(
        &database,
        &envelope(Uuid::now_v7(), &json!({"mode": "incremental"})),
    )
    .await?;
    step(&database, &server).await?;

    let last = reports(&database).await?.pop().ok_or("a report")?;
    assert_eq!(last.status, OperationStatus::Failed);
    let error = last.error.ok_or("a failure has an error")?;
    assert_eq!(error.code.as_str(), "github.sync.provider_failed");
    assert!(error.retryable);
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn an_incremental_command_scans_the_new_stars_and_is_recorded_once() -> TestResult {
    let (database, account_id) = connected().await?;
    seed_watermark(&database.database, account_id, "2026-05-01T00:00:00Z").await?;
    let server = MockServer::start().await;
    mount_newest_first_page(
        &server,
        1,
        format!(
            "[{}]",
            starred_item(300_000_081, "acme/once", "2026-06-15T00:00:00Z")
        ),
    )
    .await?;
    mount_newest_first_page(&server, 2, "[]".to_owned()).await?;
    mount_empty_graphql(&server).await?;
    let command_id = Uuid::now_v7();
    let command = envelope(command_id, &json!({"mode": "incremental"}));

    assert_eq!(
        accept(&database, &command).await?,
        AcceptedSyncCommand::Queued
    );
    assert_eq!(
        accept(&database, &command).await?,
        AcceptedSyncCommand::Duplicate,
        "a redelivery before the scan queues nothing"
    );
    step(&database, &server).await?;
    assert_eq!(
        accept(&database, &command).await?,
        AcceptedSyncCommand::Duplicate,
        "a redelivery after the scan queues nothing"
    );
    assert_eq!(step(&database, &server).await?, SyncStep::Idle);

    assert_eq!(
        runs(&database).await?,
        [
            run("incremental", "completed"),
            run("star_lists", "completed")
        ]
    );
    let inbox: Vec<(Uuid, String, bool)> = sqlx::query_as(
        "select message_id, subject, consumed_at is not null from github_catalog.inbox_events",
    )
    .fetch_all(database.database.pool())
    .await?;
    assert_eq!(
        inbox,
        [(command_id, "github.sync.requested.v1".to_owned(), true)]
    );
    assert_eq!(reports(&database).await?.len(), 4);
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn an_envelope_that_names_no_operation_is_invalid_and_leaves_no_row() -> TestResult {
    let (database, _account_id) = connected().await?;
    let valid = envelope(Uuid::now_v7(), &json!({"mode": "incremental"}));
    let changed = |member: &str, value: serde_json::Value| {
        let mut envelope = valid.clone();
        envelope[member] = value;
        envelope
    };
    for broken in [
        json!([]),
        changed("command_type", json!("github.backup_policy.changed.v1")),
        changed("command_id", json!("not-a-uuid")),
        changed("aggregate_id", json!("operation:not-a-uuid")),
        changed("aggregate_id", json!(format!("job:{OPERATION}"))),
        changed("aggregate_id", json!(null)),
        changed("schema_version", json!(2)),
        changed("producer", json!("ratatoskr-knowledge")),
        changed("producer", json!(null)),
        changed("payload", json!(null)),
        changed("tenant_id", json!(format!("team:{USER}"))),
        changed("tenant_id", json!(null)),
    ] {
        let outcome = accept(&database, &broken).await;
        assert!(
            matches!(outcome, Err(SyncCommandError::Invalid(_))),
            "{broken} gave {outcome:?}"
        );
    }
    let not_json = accept_sync_command(&database.database, b"{").await;
    assert!(matches!(not_json, Err(SyncCommandError::Invalid(_))));
    for table in ["inbox_events", "outbox_events", "pending_sync_commands"] {
        assert_eq!(count(&database, table).await?, 0, "{table}");
    }
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_payload_outside_the_grammar_fails_the_operation_once() -> TestResult {
    let (database, _account_id) = connected().await?;
    let mut refused = 0;
    for payload in [
        json!({"mode": "rebuild"}),
        json!({"mode": 1}),
        json!({}),
        // The command covers the account of the owner, so a payload that names one is a mistake.
        json!({"mode": "full", "account": "octocat"}),
    ] {
        let command = envelope(Uuid::now_v7(), &payload);
        assert_eq!(
            accept(&database, &command).await?,
            AcceptedSyncCommand::Refused,
            "{payload}"
        );
        assert_eq!(
            accept(&database, &command).await?,
            AcceptedSyncCommand::Duplicate
        );
        refused += 1;
        let reports = reports(&database).await?;
        assert_eq!(reports.len(), refused);
        let last = reports.last().ok_or("a report")?;
        assert_eq!(last.status, OperationStatus::Failed);
        let error = last.error.as_ref().ok_or("an error")?;
        assert_eq!(error.code.as_str(), "github.sync.command_invalid");
        assert!(!error.retryable);
    }
    assert_eq!(count(&database, "pending_sync_commands").await?, 0);
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_command_for_an_owner_without_a_connected_account_fails_the_operation() -> TestResult {
    let (database, account_id) = connected().await?;
    sqlx::query(
        "update github_catalog.github_accounts set status = 'revoked' where account_id = $1",
    )
    .bind(account_id)
    .execute(database.database.pool())
    .await?;
    let disconnected = accept(
        &database,
        &envelope(Uuid::now_v7(), &json!({"mode": "incremental"})),
    )
    .await?;
    assert_eq!(disconnected, AcceptedSyncCommand::Refused);
    let reported = reports(&database).await?;
    assert_eq!(
        reported
            .iter()
            .filter_map(|report| report.error.as_ref())
            .map(|error| error.code.as_str())
            .collect::<Vec<_>>(),
        ["github.sync.account_not_connected"]
    );

    // An owner without any account, beside another owner who has one.
    let mut stranger = envelope(Uuid::now_v7(), &json!({"mode": "incremental"}));
    stranger["tenant_id"] = json!(format!("user:{}", Uuid::now_v7()));
    assert_eq!(
        accept(&database, &stranger).await?,
        AcceptedSyncCommand::Refused
    );
    assert_eq!(count(&database, "pending_sync_commands").await?, 0);
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn an_account_without_a_usable_token_fails_the_operation() -> TestResult {
    let (database, _account_id) = connected().await?;
    accept(
        &database,
        &envelope(Uuid::now_v7(), &json!({"mode": "incremental"})),
    )
    .await?;
    sqlx::query("delete from github_catalog.github_account_credentials")
        .execute(database.database.pool())
        .await?;
    let server = MockServer::start().await;

    step(&database, &server).await?;

    let last = reports(&database).await?.pop().ok_or("a report")?;
    assert_eq!(last.status, OperationStatus::Failed);
    assert_eq!(
        last.error.map(|error| error.code.as_str().to_owned()),
        Some("github.sync.credential_unavailable".to_owned())
    );
    assert_eq!(runs(&database).await?, []);
    assert!(
        server
            .received_requests()
            .await
            .is_some_and(|all| all.is_empty())
    );
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn an_ordering_gap_runs_a_full_snapshot_in_the_same_command() -> TestResult {
    let (database, account_id) = connected().await?;
    seed_watermark(&database.database, account_id, "2026-05-01T00:00:00Z").await?;
    let server = MockServer::start().await;
    mount_newest_first_page(
        &server,
        1,
        format!(
            "[{}]",
            starred_item_without_timestamp(300_000_090, "acme/gap")
        ),
    )
    .await?;
    mount_full_listing(&server, 300_000_091).await?;
    mount_empty_graphql(&server).await?;

    accept(
        &database,
        &envelope(Uuid::now_v7(), &json!({"mode": "incremental"})),
    )
    .await?;
    step(&database, &server).await?;

    assert_eq!(
        runs(&database).await?,
        [
            run("full", "completed"),
            run("incremental", "failed"),
            run("star_lists", "completed")
        ]
    );
    let provider_ids: Vec<i64> =
        sqlx::query_scalar("select provider_repository_id from github_catalog.repositories")
            .fetch_all(database.database.pool())
            .await?;
    assert_eq!(provider_ids, [300_000_091], "nothing of the gap is kept");
    let last = reports(&database).await?.pop().ok_or("a report")?;
    assert_eq!(last.status, OperationStatus::Succeeded);
    database.cleanup().await?;
    Ok(())
}

/// Mounts one page of the full listing whose answer exhausts the rate budget.
async fn mount_exhausting_page(server: &MockServer, page: u32, body: String) {
    Mock::given(method("GET"))
        .and(path("/user/starred"))
        .and(query_param("page", page.to_string()))
        .and(WithoutQueryParam { key: "sort" })
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(body)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", FAR_FUTURE_RESET),
        )
        .up_to_n_times(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn an_exhausted_budget_waits_and_resumes_at_the_next_page() -> TestResult {
    let (database, _account_id) = connected().await?;
    let server = MockServer::start().await;
    let first = format!(
        "[{}]",
        starred_item(300_000_100, "acme/first", "2026-06-20T00:00:00Z")
    );
    mount_exhausting_page(&server, 1, first).await;
    mount_unordered_page(&server, 2, "[]".to_owned()).await?;
    mount_empty_graphql(&server).await?;
    let command_id = Uuid::now_v7();
    accept(&database, &envelope(command_id, &json!({"mode": "full"}))).await?;

    assert_eq!(
        step(&database, &server).await?,
        SyncStep::Waiting { command_id }
    );
    assert_eq!(
        progress(&database).await?.last(),
        Some(&stage(OperationStatus::Running, "waiting_for_rate_limit"))
    );
    assert_eq!(runs(&database).await?, [run("full", "running")]);
    assert_eq!(
        step(&database, &server).await?,
        SyncStep::Idle,
        "a waiting command is not due before the reset"
    );

    make_due(&database).await?;
    assert_eq!(
        step(&database, &server).await?,
        SyncStep::Finished {
            command_id,
            status: OperationStatus::Succeeded
        }
    );
    assert_eq!(
        runs(&database).await?,
        [run("full", "completed"), run("star_lists", "completed")]
    );
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_wait_before_the_lists_does_not_repeat_the_star_scan() -> TestResult {
    let (database, _account_id) = connected().await?;
    let server = MockServer::start().await;
    mount_exhausting_page(&server, 1, "[]".to_owned()).await;
    mount_empty_graphql(&server).await?;
    let command_id = Uuid::now_v7();
    accept(&database, &envelope(command_id, &json!({"mode": "full"}))).await?;

    assert_eq!(
        step(&database, &server).await?,
        SyncStep::Waiting { command_id }
    );
    make_due(&database).await?;
    step(&database, &server).await?;

    assert_eq!(
        runs(&database).await?,
        [run("full", "completed"), run("star_lists", "completed")]
    );
    let stages: BTreeSet<_> = progress(&database)
        .await?
        .into_iter()
        .filter_map(|(_, stage)| stage)
        .collect();
    assert_eq!(
        stages,
        ["star_lists", "stars", "waiting_for_rate_limit"]
            .map(str::to_owned)
            .into()
    );
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn an_internal_failure_is_retried_and_then_fails_the_operation() -> TestResult {
    let (database, _account_id) = connected().await?;
    let server = MockServer::start().await;
    accept(
        &database,
        &envelope(Uuid::now_v7(), &json!({"mode": "incremental"})),
    )
    .await?;
    sqlx::query("alter table github_catalog.star_watermarks rename to broken")
        .execute(database.database.pool())
        .await?;

    let mut waits = 0;
    while let SyncStep::Waiting { .. } = step(&database, &server).await? {
        waits += 1;
        assert!(waits < 10, "the retries must end");
        make_due(&database).await?;
    }

    assert_eq!(waits, 4);
    let last = reports(&database).await?.pop().ok_or("a report")?;
    assert_eq!(last.status, OperationStatus::Failed);
    assert_eq!(
        last.error.map(|error| error.code.as_str().to_owned()),
        Some("github.sync.internal_error".to_owned())
    );
    assert_eq!(count(&database, "pending_sync_commands").await?, 0);
    database.cleanup().await?;
    Ok(())
}
