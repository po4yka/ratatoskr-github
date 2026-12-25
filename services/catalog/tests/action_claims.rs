//! What a repeat with the same idempotency key gets when the first request did not end normally.

mod action_support;
#[expect(
    dead_code,
    reason = "the shared process helpers serve more tests than this one"
)]
mod support;

use std::io::Write as _;
use std::net::{TcpListener, TcpStream};
use std::process::Stdio;
use std::time::{Duration, Instant};

use action_support::{
    FIRST_USER, Harness, README_TEXT, SECOND_USER, TestResult, action_request, star_request,
};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "action-claim.018f0000-0000-7000-8000-000000000901";
const IN_PROGRESS: (u16, &str) = (503, "github.action.in_progress");
const CONFLICT: (u16, &str) = (409, "github.action.idempotency_conflict");

fn assert_refused((status, answer): &(u16, Value), expected: (u16, &str)) {
    assert_eq!(
        (*status, answer["code"].as_str()),
        (expected.0, Some(expected.1))
    );
    assert_eq!(
        answer["retryable"],
        json!(expected == IN_PROGRESS),
        "{answer}"
    );
}

/// Makes GitHub answer the metadata of the repository once, after `delay`.
async fn slow_metadata(provider: &MockServer, delay: Duration) {
    Mock::given(method("GET"))
        .and(path("/repos/owner/repository"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({
                    "id": 42, "full_name": "owner/repository", "description": null,
                    "language": null, "stargazers_count": 1, "topics": [],
                    "default_branch": "main", "pushed_at": null,
                }))
                .set_delay(delay),
        )
        .with_priority(1)
        .up_to_n_times(1)
        .mount(provider)
        .await;
}

async fn wait_for_provider(provider: &MockServer) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(5);
    while provider
        .received_requests()
        .await
        .is_none_or(|requests| requests.is_empty())
    {
        if Instant::now() >= deadline {
            return Err("GitHub was not asked".into());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

/// Starts an action and drops the request while GitHub is being asked, as Edge does after 15 s.
async fn abandon(harness: &Harness, request: &Value) -> TestResult {
    tokio::select! {
        answer = harness.act(FIRST_USER, request) => {
            Err(format!("the action ended before the caller left: {answer:?}").into())
        }
        waited = wait_for_provider(&harness.provider) => waited,
    }
}

async fn execute(harness: &Harness, statement: &'static str) -> TestResult {
    sqlx::query(statement)
        .execute(harness.database.database.pool())
        .await?;
    Ok(())
}

#[tokio::test]
async fn an_action_goes_on_when_the_caller_leaves_and_a_repeat_gets_its_result() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    slow_metadata(&harness.provider, Duration::from_millis(700)).await;
    let request = star_request(KEY);
    abandon(&harness, &request).await?;

    assert_refused(&harness.act(FIRST_USER, &request).await?, IN_PROGRESS);
    // The same key for another request or another user is no question of time.
    let other = action_request("track", KEY);
    assert_refused(&harness.act(FIRST_USER, &other).await?, CONFLICT);
    assert_refused(&harness.act(SECOND_USER, &request).await?, CONFLICT);

    harness.finish_actions().await;
    let asked = harness
        .provider
        .received_requests()
        .await
        .map(|all| all.len());
    let (status, answer) = harness.act(FIRST_USER, &request).await?;
    assert_eq!((status, &answer["aggregate"]), (200, &json!("succeeded")));
    assert_eq!(answer["provider_star"]["status"], "succeeded");
    assert_eq!(
        harness
            .provider
            .received_requests()
            .await
            .map(|all| all.len()),
        asked,
        "the repeat asked GitHub again"
    );
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn an_error_after_the_claim_leaves_the_key_free() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    for (mode, request) in [
        ("star", star_request(KEY)),
        (
            "track",
            action_request("track", "action-claim.018f0000-0000-7000-8000-000000000902"),
        ),
    ] {
        execute(
            &harness,
            "alter table github_catalog.github_accounts rename to accounts_away",
        )
        .await?;
        let failed = harness.act(FIRST_USER, &request).await?;
        execute(
            &harness,
            "alter table github_catalog.accounts_away rename to github_accounts",
        )
        .await?;
        assert_eq!(
            (failed.0, &failed.1["code"]),
            (503, &json!("github.catalog.unavailable")),
            "{mode}"
        );

        let (status, answer) = harness.act(FIRST_USER, &request).await?;
        assert_eq!(
            (status, &answer["aggregate"]),
            (200, &json!("succeeded")),
            "{mode}: {answer}"
        );
    }
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_claim_of_a_dead_process_can_be_taken_after_its_time() -> TestResult {
    for (mode, request) in [
        ("star", star_request(KEY)),
        ("track", action_request("track", KEY)),
        ("metadata", action_request("metadata", KEY)),
    ] {
        let harness = Harness::start_with_account(Some(README_TEXT)).await?;
        // The process did every step and ended before it stored the result.
        let (status, first) = harness.act(FIRST_USER, &request).await?;
        assert_eq!(status, 200, "{mode}: {first}");
        execute(
            &harness,
            "update github_catalog.repository_action_attempts
             set status = 'in_progress', result = null, completed_at = null",
        )
        .await?;
        let tables = [
            "repositories",
            "repository_aliases",
            "repository_watches",
            "repository_analysis_requests",
            "user_repositories",
            "mutation_audit",
        ];
        let mut before = Vec::new();
        for table in tables {
            before.push(harness.count(table).await?);
        }
        if mode == "track" {
            assert_eq!(harness.count("repository_analysis_requests").await?, 1);
        }
        assert_refused(&harness.act(FIRST_USER, &request).await?, IN_PROGRESS);

        execute(
            &harness,
            "update github_catalog.repository_action_attempts
             set claimed_at = claimed_at - interval '1 hour'",
        )
        .await?;
        assert_refused(&harness.act(SECOND_USER, &request).await?, CONFLICT);
        let (status, again) = harness.act(FIRST_USER, &request).await?;
        assert_eq!(status, 200, "{mode}: {again}");
        assert_eq!(again["aggregate"], "succeeded", "{mode}");
        assert_eq!(again["metadata"]["status"], "already_applied", "{mode}");
        if mode == "star" {
            assert_eq!(again["provider_star"]["status"], "already_applied");
        }
        if mode != "metadata" {
            assert_eq!(again["desired_backup"]["status"], "already_applied");
        }
        for (table, count) in tables.into_iter().zip(before) {
            assert_eq!(harness.count(table).await?, count, "{mode}: {table}");
        }
        assert_eq!(harness.act(FIRST_USER, &request).await?, (200, again));
        harness.database.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_late_action_does_not_end_the_claim_of_its_successor() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    slow_metadata(&harness.provider, Duration::from_millis(300)).await;
    let request = action_request("metadata", KEY);
    abandon(&harness, &request).await?;
    execute(
        &harness,
        "update github_catalog.repository_action_attempts set claim_id = gen_random_uuid()",
    )
    .await?;

    harness.finish_actions().await;

    let status: String =
        sqlx::query_scalar("select status from github_catalog.repository_action_attempts")
            .fetch_one(harness.database.database.pool())
            .await?;
    assert_eq!(status, "in_progress");
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_shutdown_waits_for_an_action_whose_caller_left() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    slow_metadata(&harness.provider, Duration::from_millis(700)).await;
    let database_name: String = sqlx::query_scalar("select current_database()")
        .fetch_one(harness.database.database.pool())
        .await?;
    let admin = TcpListener::bind("127.0.0.1:0")?;
    let api = TcpListener::bind("127.0.0.1:0")?;
    let (admin_address, api_address) = (admin.local_addr()?, api.local_addr()?);
    drop((admin, api));
    let mut child = support::configured_command(
        admin_address,
        api_address,
        &support::test_database_url(&database_name)?,
        &harness.provider.uri(),
    )
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()?;
    support::wait_ready(&mut child, admin_address)?;

    let body = action_request("track", KEY).to_string();
    let mut caller = TcpStream::connect(api_address)?;
    caller.write_all(
        format!(
            "POST /v1/gh/repositories/actions HTTP/1.1\r\nHost: localhost\r\n\
             x-ratatoskr-user-id: {FIRST_USER}\r\n\
             x-ratatoskr-session-kind: telegram_mini_app\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )?;
    let asked = wait_for_provider(&harness.provider).await;
    drop(caller);
    // The server sees the closed connection before the signal.
    tokio::time::sleep(Duration::from_millis(100)).await;
    support::stop_process(&mut child)?;
    asked?;

    assert!(child.wait()?.success(), "the process stopped with an error");
    let (status, result): (String, Option<Value>) =
        sqlx::query_as("select status, result from github_catalog.repository_action_attempts")
            .fetch_one(harness.database.database.pool())
            .await?;
    assert_eq!(status, "completed");
    assert_eq!(
        result.map(|result| result["aggregate"].clone()),
        Some(json!("succeeded"))
    );
    harness.database.cleanup().await?;
    Ok(())
}
