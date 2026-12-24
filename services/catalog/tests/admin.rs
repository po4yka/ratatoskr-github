//! Operator-plane state tests.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt as _;
use ratatoskr_github_catalog::test_support::TestDatabase;
use ratatoskr_github_catalog_service::{Lifecycle, OperatorState, admin_router};
use ratatoskr_service_runtime::Readiness;
use tower::ServiceExt as _;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn readiness_follows_startup_and_drain() -> Result<(), Box<dyn std::error::Error>> {
    let lifecycle = Lifecycle::starting();
    let database = TestDatabase::create().await?;
    let app = admin_router(OperatorState::new(
        lifecycle.clone(),
        database.database.clone(),
    ));

    assert_response(&app, "/live", StatusCode::OK).await?;
    assert_response(&app, "/ready", StatusCode::SERVICE_UNAVAILABLE).await?;
    lifecycle.mark_ready();
    assert_response(&app, "/ready", StatusCode::OK).await?;
    assert_response(&app, "/metrics", StatusCode::OK).await?;
    assert_response(&app, "/version", StatusCode::OK).await?;
    lifecycle.begin_drain();
    assert_response(&app, "/ready", StatusCode::SERVICE_UNAVAILABLE).await?;
    assert_response(&app, "/live", StatusCode::OK).await?;
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn readiness_names_each_bus_component_that_is_down() -> TestResult {
    let lifecycle = Lifecycle::starting();
    lifecycle.mark_ready();
    let database = TestDatabase::create().await?;
    let bus = Readiness::new();
    let app = admin_router(
        OperatorState::new(lifecycle, database.database.clone()).with_bus(bus.clone()),
    );
    let connection = bus.component("bus");
    let relay = bus.component("outbox");
    connection.ready();
    relay.down("publish_failed");
    assert_eq!(
        text(&app, "/ready").await?,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            r#"{"failing":["outbox: publish_failed"],"ready":false}"#.to_owned()
        )
    );
    relay.ready();
    assert_eq!(
        text(&app, "/ready").await?,
        (StatusCode::OK, r#"{"failing":[],"ready":true}"#.to_owned())
    );
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn the_metrics_count_the_messages_that_nobody_can_publish() -> TestResult {
    let database = TestDatabase::create().await?;
    let app = admin_router(OperatorState::new(
        Lifecycle::starting(),
        database.database.clone(),
    ));
    let pool = database.database.pool();
    sqlx::query(
        "insert into github_catalog.outbox (message_id, subject, payload)
         select gen_random_uuid(), 'evt.platform.operation.reported.v1', '{}'
         from generate_series(1, 2)",
    )
    .execute(pool)
    .await?;
    let (_, waiting) = text(&app, "/metrics").await?;
    assert!(
        waiting.contains(
            "# TYPE github_catalog_outbox_undeliverable gauge\ngithub_catalog_outbox_undeliverable 0\n"
        ),
        "{waiting}"
    );

    sqlx::query("update github_catalog.outbox set undeliverable_at = now()")
        .execute(pool)
        .await?;
    let (_, given_up) = text(&app, "/metrics").await?;
    assert!(
        given_up.contains("\ngithub_catalog_outbox_undeliverable 2\n"),
        "{given_up}"
    );

    // Without an answer of the database the other metrics stay, and no wrong number is given.
    sqlx::query("alter table github_catalog.outbox rename to outbox_gone")
        .execute(pool)
        .await?;
    let (status, silent) = text(&app, "/metrics").await?;
    assert_eq!(status, StatusCode::OK);
    assert!(silent.contains("github_catalog_process_info 1"), "{silent}");
    assert!(!silent.contains("outbox_undeliverable"), "{silent}");
    database.cleanup().await?;
    Ok(())
}

async fn text(
    app: &axum::Router,
    path: &str,
) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(path).body(Body::empty())?)
        .await?;
    let status = response.status();
    let body = response.into_body().collect().await?.to_bytes();
    Ok((status, String::from_utf8(body.to_vec())?))
}

async fn assert_response(
    app: &axum::Router,
    path: &str,
    expected: StatusCode,
) -> Result<(), Box<dyn std::error::Error>> {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(path).body(Body::empty())?)
        .await?;

    assert_eq!(
        response.status(),
        expected,
        "{path} returned an unexpected status"
    );
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL),
        Some(&header::HeaderValue::from_static("no-store"))
    );
    let _body = response.into_body().collect().await?;
    Ok(())
}
