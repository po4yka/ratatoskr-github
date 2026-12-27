//! `POST /internal/library/restatements`: an unchanged repository is stated to Knowledge again.

mod action_support;

use std::net::SocketAddr;

use action_support::{
    FIRST_USER, Harness, README_TEXT, SECOND_USER, TestResult, action_request, untrack_request,
};
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use http_body_util::BodyExt as _;
use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::{AnalysisDispatch, dispatch_due_repository_analysis};
use ratatoskr_github_catalog_service::{RepositoryApiState, domain_router};
use ratatoskr_github_contracts::RepositoryAnalysisRequested;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tower::ServiceExt as _;
use uuid::Uuid;

const ROUTE: &str = "/internal/library/restatements";
const LOOPBACK: &str = "127.0.0.1:40000";
const TRACK_KEY: &str = "library-restatement.018f0000-0000-7000-8000-000000000c01";
const UNTRACK_KEY: &str = "library-restatement.018f0000-0000-7000-8000-000000000c02";
const RETRACK_KEY: &str = "library-restatement.018f0000-0000-7000-8000-000000000c03";
const OTHER_TRACK_KEY: &str = "library-restatement.018f0000-0000-7000-8000-000000000c04";
const SUBJECT: &str = "evt.knowledge.repository_analysis.requested.v1";

/// The router of the service, without a provider: the route calls none.
fn router(harness: &Harness) -> Result<Router, Box<dyn std::error::Error>> {
    Ok(domain_router(RepositoryApiState::new(
        harness.database.database.clone(),
        ReqwestGithubApi::for_base_url("http://127.0.0.1:9")?,
        None,
    )))
}

async fn send(
    harness: &Harness,
    peer: Option<&str>,
    body: &Value,
) -> Result<(u16, Vec<u8>), Box<dyn std::error::Error>> {
    let mut request = Request::post(ROUTE)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))?;
    if let Some(peer) = peer {
        let peer: SocketAddr = peer.parse()?;
        request.extensions_mut().insert(ConnectInfo(peer));
    }
    let response = router(harness)?.oneshot(request).await?;
    let status = response.status().as_u16();
    Ok((
        status,
        response.into_body().collect().await?.to_bytes().to_vec(),
    ))
}

async fn restate(
    harness: &Harness,
    owner: &str,
    source_id: Uuid,
) -> Result<(u16, Value), Box<dyn std::error::Error>> {
    let body = json!({ "owner": owner, "family": "repository", "source_id": source_id });
    let (status, bytes) = send(harness, Some(LOOPBACK), &body).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

async fn tracked() -> Result<(Harness, Uuid), Box<dyn std::error::Error>> {
    let harness = Harness::start(Some(README_TEXT)).await?;
    act(&harness, FIRST_USER, &action_request("track", TRACK_KEY)).await?;
    let repository_id = sqlx::query_scalar("select repository_id from github_catalog.repositories")
        .fetch_one(harness.database.database.pool())
        .await?;
    Ok((harness, repository_id))
}

async fn act(harness: &Harness, user: &str, request: &Value) -> TestResult {
    let (status, answer) = harness.act(user, request).await?;
    assert_eq!(status, 200, "{answer}");
    Ok(())
}

/// Dispatches every queued request, and returns every fact of the outbox, oldest first.
async fn facts(harness: &Harness) -> Result<Vec<EventEnvelope>, Box<dyn std::error::Error>> {
    // In 2100 every request is due, whatever clock the service gave it.
    let later = OffsetDateTime::from_unix_timestamp(4_102_444_800)?;
    while dispatch_due_repository_analysis(&harness.database.database, later).await?
        != AnalysisDispatch::NotDue
    {}
    let rows: Vec<Value> = sqlx::query_scalar(
        "select payload from github_catalog.outbox where subject = $1 order by message_id",
    )
    .bind(SUBJECT)
    .fetch_all(harness.database.database.pool())
    .await?;
    rows.into_iter()
        .map(|row| Ok(EventEnvelope::from_json(row.to_string().as_bytes())?))
        .collect()
}

/// The payload without the two members that name the request itself.
fn content(fact: &EventEnvelope) -> Result<Value, Box<dyn std::error::Error>> {
    let request: RepositoryAnalysisRequested = fact.payload_as()?;
    let mut value = serde_json::to_value(request)?;
    let members = value.as_object_mut().ok_or("an object")?;
    members.remove("request_id").ok_or("a request id")?;
    members.remove("idempotency_key").ok_or("a key")?;
    Ok(value)
}

#[tokio::test]
async fn an_unchanged_repository_is_stated_again_each_time() -> TestResult {
    let (harness, repository_id) = tracked().await?;
    assert_eq!(facts(&harness).await?.len(), 1);
    let requests = harness
        .provider
        .received_requests()
        .await
        .map(|all| all.len());

    for expected in [2, 3] {
        let before = Uuid::now_v7();
        let (status, answer) = restate(&harness, FIRST_USER, repository_id).await?;
        assert_eq!((status, answer), (200, json!({ "state": "stated" })));

        let stated = facts(&harness).await?;
        assert_eq!(stated.len(), expected);
        let (first, last) = (&stated[0], &stated[expected - 1]);
        assert_eq!(content(last)?, content(first)?);
        assert_eq!(last.event_type, first.event_type);
        assert_eq!(last.aggregate_id, first.aggregate_id);
        assert_eq!(last.tenant_id, first.tenant_id);
        assert_eq!(last.event_id.0.get_version_num(), 7);
        assert!(last.event_id.0 > before, "the event id is made now");
        let request: RepositoryAnalysisRequested = last.payload_as()?;
        assert!(request.request_id.to_string() > before.to_string());
        let mut keys = Vec::new();
        for fact in &stated {
            let request: RepositoryAnalysisRequested = fact.payload_as()?;
            keys.push(serde_json::to_string(&request.idempotency_key)?);
        }
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), expected, "Knowledge refuses a key it has seen");
    }
    assert_eq!(harness.count("repository_metadata_revisions").await?, 1);
    assert_eq!(
        harness
            .provider
            .received_requests()
            .await
            .map(|all| all.len()),
        requests,
        "GitHub is not called"
    );
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn only_the_named_user_gets_a_new_request() -> TestResult {
    let (harness, repository_id) = tracked().await?;
    act(
        &harness,
        SECOND_USER,
        &action_request("track", OTHER_TRACK_KEY),
    )
    .await?;
    // The watch of the second user waits for an evaluation of its own.
    sqlx::query(
        "update github_catalog.repository_watches set last_evaluated_content_hash = null
         where owner_ref = $1",
    )
    .bind(format!("user:{SECOND_USER}"))
    .execute(harness.database.database.pool())
    .await?;

    assert_eq!(restate(&harness, FIRST_USER, repository_id).await?.0, 200);

    let owners: Vec<(String, i64)> = sqlx::query_as(
        "select owner_ref, count(*) from github_catalog.repository_analysis_requests
         group by owner_ref order by owner_ref",
    )
    .fetch_all(harness.database.database.pool())
    .await?;
    assert_eq!(
        owners,
        [
            (format!("user:{FIRST_USER}"), 2),
            (format!("user:{SECOND_USER}"), 1)
        ]
    );
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn an_untracked_repository_waits_for_the_next_track() -> TestResult {
    let (harness, repository_id) = tracked().await?;
    act(&harness, FIRST_USER, &untrack_request(UNTRACK_KEY)).await?;

    let (status, answer) = restate(&harness, FIRST_USER, repository_id).await?;
    assert_eq!((status, answer), (200, json!({ "state": "unavailable" })));
    assert_eq!(
        facts(&harness).await?.len(),
        1,
        "an ended watch states nothing"
    );

    act(&harness, FIRST_USER, &action_request("track", RETRACK_KEY)).await?;
    assert_eq!(facts(&harness).await?.len(), 2, "the next track states it");
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_repository_without_a_watch_or_without_metadata_is_unavailable() -> TestResult {
    let harness = Harness::start(None).await?;
    let database = &harness.database.database;
    let repository = ratatoskr_github_catalog::upsert_repository(database, 42).await?;
    let owner = format!("user:{FIRST_USER}");
    ratatoskr_github_catalog::test_support::enter_user_repository(
        database,
        &owner,
        repository.repository_id,
        OffsetDateTime::UNIX_EPOCH,
    )
    .await?;
    let unavailable = (200, json!({ "state": "unavailable" }));

    let answer = restate(&harness, FIRST_USER, repository.repository_id).await?;
    assert_eq!(answer, unavailable, "a star or a list alone states nothing");

    ratatoskr_github_catalog::register_repository_analysis_watch(
        database,
        ratatoskr_identifiers::TenantRef::parse(&owner)?,
        repository.repository_id,
        ratatoskr_github_catalog::WatchBaseline::Unevaluated,
    )
    .await?;
    let answer = restate(&harness, FIRST_USER, repository.repository_id).await?;
    assert_eq!(answer, unavailable, "nothing was observed yet");
    assert_eq!(facts(&harness).await?.len(), 0);
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn an_unknown_a_foreign_and_an_erased_repository_look_the_same() -> TestResult {
    let (harness, repository_id) = tracked().await?;

    let foreign = restate(&harness, SECOND_USER, repository_id).await?;
    let unknown = restate(&harness, FIRST_USER, Uuid::now_v7()).await?;
    ratatoskr_github_catalog::erase_account(
        &harness.database.database,
        ratatoskr_identifiers::TenantRef::parse(&format!("user:{FIRST_USER}"))?,
        &serde_json::from_value(json!({ "operation_id": Uuid::now_v7() }))?,
    )
    .await?;
    let erased = restate(&harness, FIRST_USER, repository_id).await?;

    assert_eq!(foreign.0, 404);
    assert_eq!(foreign.1["code"], "github.library.source_not_found");
    assert_eq!(unknown, foreign);
    assert_eq!(erased, foreign);
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_wrong_body_is_refused() -> TestResult {
    let harness = Harness::start(None).await?;
    let id = Uuid::now_v7();
    for body in [
        json!({ "owner": FIRST_USER, "family": "note", "source_id": id }),
        json!({ "owner": FIRST_USER, "family": "repository", "source_id": "42" }),
        json!({ "owner": FIRST_USER, "family": "repository" }),
        json!({ "owner": FIRST_USER, "family": "repository", "source_id": id, "more": 1 }),
    ] {
        let (status, bytes) = send(&harness, Some(LOOPBACK), &body).await?;
        assert_eq!(status, 400, "{body}");
        let answer: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(answer["code"], "github.library.invalid_request");
    }
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn another_peer_gets_the_answer_of_an_unknown_route() -> TestResult {
    let (harness, repository_id) = tracked().await?;
    let body = json!({ "owner": FIRST_USER, "family": "repository", "source_id": repository_id });

    for peer in [Some("192.0.2.7:40000"), Some("[2001:db8::7]:40000"), None] {
        let answer = send(&harness, peer, &body).await?;
        assert_eq!(answer, (404, Vec::new()), "{peer:?}");
    }
    assert_eq!(harness.count("repository_analysis_requests").await?, 1);
    let mapped = send(&harness, Some("[::ffff:127.0.0.1]:40000"), &body).await?;
    assert_eq!(mapped.0, 200);
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_failed_database_can_be_tried_again() -> TestResult {
    let (harness, repository_id) = tracked().await?;
    harness.database.database.close().await;

    let (status, answer) = restate(&harness, FIRST_USER, repository_id).await?;

    assert_eq!(status, 503);
    assert_eq!(answer["retryable"], true);
    harness.database.cleanup().await?;
    Ok(())
}
