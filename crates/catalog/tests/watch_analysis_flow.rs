//! `PostgreSQL` behavior for repository watches and Knowledge analysis linkage.

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_used,
    reason = "assertions and synthetic fixture construction in a test binary"
)]

use ratatoskr_github_catalog::provider::{OwnerName, ProviderRepositoryBody, ReqwestGithubApi};
use ratatoskr_github_catalog::rate_limit::{RateLimitLedger, TokenRef};
use ratatoskr_github_catalog::test_support::{TestDatabase, record_body};
use ratatoskr_github_catalog::{
    AnalysisDispatch, TerminalFactOutcome, WatchBaseline, WatchEvaluation,
    consume_repository_analysis_completed, dispatch_due_repository_analysis,
    evaluate_metadata_watches, observe_repository, register_repository_analysis_watch,
    repository_analysis_request_state,
};
use ratatoskr_github_contracts::RepositoryAnalysisCompleted;
use ratatoskr_identifiers::{EntityRef, Extensions, TenantRef, WireTimestamp};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A fixed anchor instant. `dispatch_due_repository_analysis` and
/// `evaluate_metadata_watches` both take `now` as an explicit parameter, so every call below
/// passes this value instead of reading the real clock.
fn fixed_now() -> OffsetDateTime {
    OffsetDateTime::parse("2026-01-01T00:00:00Z", &Rfc3339).expect("fixed RFC3339 instant")
}

#[tokio::test]
async fn watch_registration_baselines_existing_metadata() -> Result<(), Box<dyn std::error::Error>>
{
    let database = TestDatabase::create().await?;
    let repository =
        ratatoskr_github_catalog::upsert_repository(&database.database, 904_001).await?;
    sqlx::query(
        "insert into github_catalog.repository_metadata
             (repository_id, stargazers_count, readme_revision, content_hash, fetched_at)
         values ($1, 0, '{\"state\": \"absent\", \"reason\": \"not_found\"}', 'current-metadata', now())",
    )
    .bind(repository.repository_id)
    .execute(database.database.pool())
    .await?;

    let registration = register_repository_analysis_watch(
        &database.database,
        TenantRef::parse("user:018f0000-0000-7000-8000-000000000901")?,
        repository.repository_id,
        WatchBaseline::Current,
    )
    .await?;
    let checkpoint: String = sqlx::query_scalar(
        "select last_evaluated_content_hash from github_catalog.repository_watches
         where watch_id = $1",
    )
    .bind(registration.watch_id)
    .fetch_one(database.database.pool())
    .await?;
    assert_eq!(checkpoint, "current-metadata");
    let requests: i64 =
        sqlx::query_scalar("select count(*) from github_catalog.repository_analysis_requests")
            .fetch_one(database.database.pool())
            .await?;
    assert_eq!(requests, 0);

    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn metadata_delta_queues_and_dispatches_one_analysis_request()
-> Result<(), Box<dyn std::error::Error>> {
    let database = TestDatabase::create().await?;
    let server = MockServer::start().await;
    let repository =
        ratatoskr_github_catalog::upsert_repository(&database.database, 904_002).await?;
    record_body(
        &database.database,
        repository.repository_id,
        &repository_body("initial description"),
        None,
    )
    .await?;
    Mock::given(method("GET"))
        .and(path("/repos/acme/watched"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-remaining", "4998")
                .set_body_json(serde_json::json!({
                    "id": 904_002,
                    "full_name": "acme/watched",
                    "description": "changed description",
                    "language": "Rust",
                    "stargazers_count": 42,
                    "topics": [],
                    "default_branch": "main",
                    "pushed_at": "2026-08-27T00:00:00Z"
                })),
        )
        .expect(1)
        .mount(&server)
        .await;
    let gateway = ReqwestGithubApi::for_base_url(&server.uri())?;
    let ledger = RateLimitLedger::new();
    let token = TokenRef::from_label("watch-account");
    let analysis_owner = TenantRef::parse("user:018f0000-0000-7000-8000-000000000902")?;
    register_repository_analysis_watch(
        &database.database,
        analysis_owner,
        repository.repository_id,
        WatchBaseline::Current,
    )
    .await?;
    observe_repository(
        &database.database,
        &gateway,
        &ledger,
        &token,
        &OwnerName {
            owner: "acme".to_owned(),
            name: "watched".to_owned(),
        },
        fixed_now(),
    )
    .await?;

    let dispatch = dispatch_due_repository_analysis(&database.database, fixed_now()).await?;
    assert!(matches!(dispatch, AnalysisDispatch::Pending { .. }));
    assert_eq!(
        evaluate_metadata_watches(&database.database, repository.repository_id, fixed_now(),)
            .await?,
        WatchEvaluation::Unchanged
    );
    assert_eq!(
        dispatch_due_repository_analysis(&database.database, fixed_now()).await?,
        AnalysisDispatch::NotDue
    );
    let requested: i64 = sqlx::query_scalar(
        "select count(*) from github_catalog.outbox_events
         where subject = 'evt.knowledge.repository_analysis.requested.v1'",
    )
    .fetch_one(database.database.pool())
    .await?;
    // The watch is the only origin: the observed revision queued exactly one paced command.
    assert_eq!(requested, 1);

    server.verify().await;
    database.cleanup().await?;
    Ok(())
}

fn repository_body(description: &str) -> ProviderRepositoryBody {
    ProviderRepositoryBody {
        provider_repository_id: 904_002,
        full_name: "acme/watched".to_owned(),
        description: Some(description.to_owned()),
        language: Some("Rust".to_owned()),
        stargazers: 42,
        forks: None,
        topics: Vec::new(),
        default_branch: Some("main".to_owned()),
        pushed_at: Some("2026-08-27T00:00:00Z".to_owned()),
    }
}

#[tokio::test]
async fn a_repository_that_returns_to_an_earlier_state_is_requested_again()
-> Result<(), Box<dyn std::error::Error>> {
    let database = TestDatabase::create().await?;
    let repository_id = ratatoskr_github_catalog::upsert_repository(&database.database, 904_002)
        .await?
        .repository_id;
    register_repository_analysis_watch(
        &database.database,
        TenantRef::parse("user:018f0000-0000-7000-8000-000000000905")?,
        repository_id,
        WatchBaseline::Unevaluated,
    )
    .await?;
    for description in ["first", "second", "first", "second"] {
        let body = repository_body(description);
        record_body(&database.database, repository_id, &body, None).await?;
        for expected in [
            WatchEvaluation::Queued { requests: 1 },
            WatchEvaluation::Unchanged,
        ] {
            assert_eq!(
                evaluate_metadata_watches(&database.database, repository_id, fixed_now()).await?,
                expected,
                "{description}"
            );
        }
    }

    let requests: Vec<ratatoskr_github_contracts::RepositoryAnalysisRequested> =
        sqlx::query_scalar(
            "select request_payload from github_catalog.repository_analysis_requests
             order by not_before",
        )
        .fetch_all(database.database.pool())
        .await?
        .into_iter()
        .map(serde_json::from_value)
        .collect::<Result<_, _>>()?;
    let [first, second, third, fourth] = requests.as_slice() else {
        return Err(format!("four requests, got {}", requests.len()).into());
    };
    assert_eq!(first.source_revision, third.source_revision);
    assert_eq!(second.source_revision, fourth.source_revision);
    assert_ne!(first.source_revision, second.source_revision);
    // Knowledge refuses one key for two request ids, and takes the newest id as the current state.
    let keys: std::collections::BTreeSet<_> = requests
        .iter()
        .map(|request| request.idempotency_key.hex.as_str())
        .collect();
    assert_eq!(keys.len(), 4);
    assert!(first.request_id.to_string() < third.request_id.to_string());

    // An answer to an older request can come last. The link keeps the newest one.
    let later = fixed_now() + time::Duration::days(1);
    while dispatch_due_repository_analysis(&database.database, later).await?
        != AnalysisDispatch::NotDue
    {}
    for (request, result) in [
        (third, "analysis:018f0000-0000-7000-8000-00000000090a"),
        (second, "analysis:018f0000-0000-7000-8000-00000000090b"),
    ] {
        let completion = RepositoryAnalysisCompleted {
            owner: request.owner,
            repository_id: request.repository_id,
            github_repository_numeric_id: request.github_repository_numeric_id,
            request_id: request.request_id,
            source_revision: request.source_revision.clone(),
            analysis_result_ref: EntityRef::parse(result)?,
            completed_at: WireTimestamp::now(), // wall-clock: opaque fixture value, unused by any assertion in this file
            extensions: Extensions::new(),
        };
        assert_eq!(
            consume_repository_analysis_completed(
                &database.database,
                uuid::Uuid::now_v7(),
                &completion
            )
            .await?,
            TerminalFactOutcome::Resolved
        );
    }
    let linked: String = sqlx::query_scalar(
        "select analysis_result_ref from github_catalog.repository_analysis_links",
    )
    .fetch_one(database.database.pool())
    .await?;
    assert_eq!(linked, "analysis:018f0000-0000-7000-8000-00000000090a");
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn matching_completion_resolves_the_pending_request_once()
-> Result<(), Box<dyn std::error::Error>> {
    let database = TestDatabase::create().await?;
    let repository =
        ratatoskr_github_catalog::upsert_repository(&database.database, 904_003).await?;
    let initial = ProviderRepositoryBody {
        provider_repository_id: 904_003,
        full_name: "acme/completed".to_owned(),
        description: Some("initial".to_owned()),
        language: Some("Rust".to_owned()),
        stargazers: 0,
        forks: None,
        topics: Vec::new(),
        default_branch: Some("main".to_owned()),
        pushed_at: None,
    };
    record_body(&database.database, repository.repository_id, &initial, None).await?;
    register_repository_analysis_watch(
        &database.database,
        TenantRef::parse("user:018f0000-0000-7000-8000-000000000903")?,
        repository.repository_id,
        WatchBaseline::Current,
    )
    .await?;
    let changed = ProviderRepositoryBody {
        description: Some("changed".to_owned()),
        ..initial
    };
    record_body(&database.database, repository.repository_id, &changed, None).await?;
    ratatoskr_github_catalog::evaluate_metadata_watches(
        &database.database,
        repository.repository_id,
        fixed_now(),
    )
    .await?;
    let AnalysisDispatch::Pending { request_id } =
        dispatch_due_repository_analysis(&database.database, fixed_now()).await?
    else {
        return Err("one queued request must dispatch".into());
    };
    let payload: serde_json::Value = sqlx::query_scalar(
        "select payload from github_catalog.outbox_events
         where subject = 'evt.knowledge.repository_analysis.requested.v1'",
    )
    .fetch_one(database.database.pool())
    .await?;
    let request: ratatoskr_github_contracts::RepositoryAnalysisRequested =
        ratatoskr_event_envelope::EventEnvelope::from_json(payload.to_string().as_bytes())?
            .payload_as()?;
    let result = EntityRef::parse("analysis:018f0000-0000-7000-8000-000000000904")?;
    let completion = RepositoryAnalysisCompleted {
        owner: request.owner,
        repository_id: request.repository_id,
        github_repository_numeric_id: request.github_repository_numeric_id,
        request_id,
        source_revision: request.source_revision,
        analysis_result_ref: result.clone(),
        completed_at: WireTimestamp::now(), // wall-clock: opaque fixture value, unused by any assertion in this file
        extensions: Extensions::new(),
    };
    assert_eq!(
        consume_repository_analysis_completed(
            &database.database,
            uuid::Uuid::now_v7(),
            &completion
        )
        .await?,
        TerminalFactOutcome::Resolved
    );
    assert_eq!(
        repository_analysis_request_state(&database.database, request_id)
            .await?
            .expect("request remains visible")
            .analysis_result_ref
            .as_deref(),
        Some(result.to_wire().as_str())
    );
    let linked: String = sqlx::query_scalar(
        "select analysis_result_ref from github_catalog.repository_analysis_links
         where repository_id = $1 and owner_ref = $2",
    )
    .bind(repository.repository_id)
    .bind(completion.owner.to_string())
    .fetch_one(database.database.pool())
    .await?;
    assert_eq!(linked, result.to_wire());

    database.cleanup().await?;
    Ok(())
}
