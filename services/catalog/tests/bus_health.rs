//! The health of the relay reaches readiness, and an envelope that the broker can never accept is
//! counted instead of retried (XR-021 CONTRACTS.md R2-03 and R2-04 rule 2).
//!
//! Both tests run the real relay against an authorization-enabled broker built from the reviewed
//! GITHUB fragment, so a refused subject is the same Publish Violation an ACL drift produces.

use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt as _;
use ratatoskr_github_catalog::test_support::TestDatabase;
use ratatoskr_github_catalog_service::bus::Workers;
use ratatoskr_github_catalog_service::{Lifecycle, OperatorState, admin_router};
use tower::ServiceExt as _;
use uuid::Uuid;

mod bus_support;
mod reserved_port;
use bus_support::authorized_broker::{AuthorizedBroker, BrokerOptions};
use bus_support::{
    APPLY_SUBJECT, GITHUB_DURABLES, REQUESTED_SUBJECT, Running, TestResult, eventually, provision,
};

async fn get(app: &axum::Router, path: &str) -> Result<(u16, String), Box<dyn std::error::Error>> {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(path).body(Body::empty())?)
        .await?;
    let status = response.status().as_u16();
    let body = response.into_body().collect().await?.to_bytes();
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

async fn enqueue(
    database: &TestDatabase,
    subject: &str,
    padding: usize,
) -> Result<Uuid, Box<dyn std::error::Error>> {
    let message_id = Uuid::now_v7();
    sqlx::query(
        "insert into github_catalog.outbox (message_id, subject, payload)
         values ($1, $2, $3)",
    )
    .bind(message_id)
    .bind(subject)
    .bind(serde_json::json!({ "padding": "x".repeat(padding) }))
    .execute(database.database.pool())
    .await?;
    Ok(message_id)
}

/// The relay as the GitHub identity of `broker`, and the operator routes that report about it.
async fn run_relay(
    broker: &AuthorizedBroker,
    database: &TestDatabase,
) -> Result<(Running, axum::Router), Box<dyn std::error::Error>> {
    let running = Running::start(&broker.github_settings(), database, Workers::default()).await?;
    let lifecycle = Lifecycle::starting();
    lifecycle.mark_ready();
    let operator = OperatorState::new(lifecycle, database.database.clone())
        .with_bus(running.readiness.clone());
    Ok((running, admin_router(operator)))
}

#[tokio::test]
async fn a_refused_subject_withdraws_readiness_until_the_message_is_gone() -> TestResult {
    let broker = AuthorizedBroker::start_with(&BrokerOptions {
        omit_publish: Some(APPLY_SUBJECT.to_owned()),
        ..BrokerOptions::default()
    })?;
    let admin = broker.connect(&broker.admin_seed).await?;
    provision(&admin, &GITHUB_DURABLES).await?;
    let database = TestDatabase::create().await?;
    let refused = enqueue(&database, APPLY_SUBJECT, 16).await?;
    let allowed = enqueue(&database, REQUESTED_SUBJECT, 16).await?;
    let (running, app) = run_relay(&broker, &database).await?;

    // The refused message fails three times; making it due again avoids waiting for its delay.
    let body = eventually("readiness to report the relay", || async {
        sqlx::query(
            "update github_catalog.outbox set next_attempt_at = now()
             where message_id = $1 and attempt_count < 3",
        )
        .bind(refused)
        .execute(database.database.pool())
        .await?;
        let (status, body) = get(&app, "/ready").await?;
        Ok((status == 503 && body.contains("publish_failed")).then_some(body))
    })
    .await?;
    assert_eq!(
        body,
        r#"{"failing":["outbox: publish_failed"],"ready":false}"#
    );
    let published: bool = sqlx::query_scalar(
        "select published_at is not null from github_catalog.outbox where message_id = $1",
    )
    .bind(allowed)
    .fetch_one(database.database.pool())
    .await?;
    assert!(
        published,
        "a refused message must not stop the later ones, because the order is independent"
    );

    sqlx::query("delete from github_catalog.outbox where message_id = $1")
        .bind(refused)
        .execute(database.database.pool())
        .await?;
    eventually("readiness to return", || async {
        Ok((get(&app, "/ready").await?.0 == 200).then_some(()))
    })
    .await?;
    running.stop().await?;
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn an_oversize_envelope_is_undeliverable_and_never_withdraws_readiness() -> TestResult {
    let broker = AuthorizedBroker::start_with(&BrokerOptions {
        max_payload: Some(65_536),
        ..BrokerOptions::default()
    })?;
    let admin = broker.connect(&broker.admin_seed).await?;
    provision(&admin, &GITHUB_DURABLES).await?;
    let database = TestDatabase::create().await?;
    let oversize = enqueue(&database, REQUESTED_SUBJECT, 70_000).await?;
    let small = enqueue(&database, REQUESTED_SUBJECT, 16).await?;
    let (running, app) = run_relay(&broker, &database).await?;

    eventually("the small message to be published", || async {
        let rows: Vec<(Uuid, bool, Option<String>)> = sqlx::query_as(
            "select message_id, published_at is not null, last_error
             from github_catalog.outbox order by position",
        )
        .fetch_all(database.database.pool())
        .await?;
        let expected = [
            (oversize, false, Some("payload_too_large".to_owned())),
            (small, true, None),
        ];
        Ok((rows == expected).then_some(()))
    })
    .await?;
    eventually("every component to work", || async {
        Ok((get(&app, "/ready").await?.0 == 200).then_some(()))
    })
    .await?;
    let (_status, metrics) = get(&app, "/metrics").await?;
    assert!(
        metrics.contains("\ngithub_catalog_outbox_undeliverable 1\n"),
        "metrics: {metrics}"
    );
    running.stop().await?;
    database.cleanup().await?;
    Ok(())
}
