//! The audit record of a star names the caller that Edge names.

mod action_support;

use action_support::{FIRST_USER, Harness, TELEGRAM_SESSION, TestResult, star_request};
use serde_json::json;

const ACTIONS: &str = "/v1/gh/repositories/actions";

#[tokio::test]
async fn a_star_records_the_caller_of_each_session_kind() -> TestResult {
    for (session_kind, source) in [
        (TELEGRAM_SESSION, "telegram"),
        ("browser", "web"),
        ("device", "device"),
        ("api_token", "api_token"),
        ("service", "service"),
    ] {
        let harness = Harness::start_with_account(None).await?;
        // The reference says Telegram for every caller, and nothing reads the caller from it.
        let request = star_request("mutation-source.018f0000-0000-7000-8000-000000000801");

        let (status, answer) = harness
            .post_as(FIRST_USER, Some(session_kind), ACTIONS, &request)
            .await?;

        assert_eq!(status, 200, "{session_kind}: {answer}");
        assert_eq!(answer["provider_star"]["status"], "succeeded");
        let recorded: Vec<String> =
            sqlx::query_scalar("select source from github_catalog.mutation_audit")
                .fetch_all(harness.database.database.pool())
                .await?;
        assert_eq!(recorded, [source], "{session_kind}");
        harness.database.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_action_without_a_known_session_kind_is_refused_before_any_work() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    for session_kind in [
        None,
        Some(""),
        Some("telegram"),
        Some("Browser"),
        Some("anonymous"),
        Some("site_owner"),
    ] {
        for mode in ["star", "track", "metadata"] {
            let key = "mutation-source.018f0000-0000-7000-8000-000000000802";
            let request = if mode == "star" {
                star_request(key)
            } else {
                action_support::action_request(mode, key)
            };
            let (status, answer) = harness
                .post_as(FIRST_USER, session_kind, ACTIONS, &request)
                .await?;
            assert_eq!(
                (status, &answer["code"]),
                (401, &json!("github.request.unauthenticated")),
                "{session_kind:?} {mode}"
            );
        }
    }
    let provider_requests = harness.provider.received_requests().await;
    assert_eq!(provider_requests.map(|requests| requests.len()), Some(0));
    for table in [
        "repository_action_attempts",
        "mutation_audit",
        "repositories",
    ] {
        assert_eq!(harness.count(table).await?, 0, "{table}");
    }
    harness.database.cleanup().await?;
    Ok(())
}
