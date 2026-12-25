//! The committed examples of the preview and action routes, produced by the real handlers.

mod action_support;
mod example_support;

use action_support::{
    ACCOUNT_ID, FIRST_USER, Harness, SECOND_USER, TestResult, account_request, action_request,
    star_request, untrack_request,
};
use ratatoskr_github_contracts::{RepositoryActionResult, RepositoryPreviewResponse};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

const DIRECTORY: &str = "repository-actions";

fn key(number: u8) -> String {
    format!("repository-action.018f0000-0000-7000-8000-0000000007{number:02}")
}

/// Runs an action, checks that the contract type of the clients reads the answer, and compares the
/// request and the answer with their examples.
async fn action_example(harness: &Harness, name: &str, request: &Value) -> TestResult {
    let (status, answer) = harness.act(FIRST_USER, request).await?;
    assert_eq!(status, 200, "{name}: {answer}");
    let parsed: RepositoryActionResult = serde_json::from_value(answer.clone())?;
    assert_eq!(serde_json::to_value(parsed)?, answer, "{name}");
    example_support::assert_example(DIRECTORY, &format!("{name}-request"), request)?;
    example_support::assert_example(DIRECTORY, &format!("{name}-answer"), &answer)
}

/// Runs a preview as `user` and compares the request and the answer with their examples.
async fn preview_example(
    harness: &Harness,
    user: &str,
    name: &str,
    repository_url: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let request = json!({ "repository_url": repository_url });
    let (status, answer) = harness
        .post(user, "/v1/gh/repositories/preview", &request)
        .await?;
    assert_eq!(status, 200, "{name}: {answer}");
    example_support::assert_example(DIRECTORY, &format!("{name}-request"), &request)?;
    example_support::assert_example(DIRECTORY, &format!("{name}-answer"), &answer)?;
    Ok(answer)
}

#[tokio::test]
async fn a_preview_has_every_member_and_null_for_a_missing_value() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    let full = preview_example(
        &harness,
        FIRST_USER,
        "preview",
        "https://github.com/owner/repository",
    )
    .await?;
    let account_ref = format!("github-account:{ACCOUNT_ID}");
    assert_eq!(full["account_ref"], json!(account_ref));

    Mock::given(method("GET"))
        .and(path("/repos/owner/bare"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 43, "full_name": "owner/bare", "description": null, "language": null,
            "stargazers_count": 0, "topics": [], "default_branch": "main", "pushed_at": null,
        })))
        .mount(&harness.provider)
        .await;
    let bare = preview_example(
        &harness,
        SECOND_USER,
        "preview-without-values",
        "https://github.com/owner/bare",
    )
    .await?;

    let optional = ["account_ref", "description", "primary_language"];
    for member in optional {
        assert_eq!(bare.get(member), Some(&Value::Null), "{member}");
    }
    // A client that uses the contract type reads `null` like a member that is not there.
    let mut without = bare.clone();
    if let Some(members) = without.as_object_mut() {
        members.retain(|member, _| !optional.contains(&member.as_str()));
    }
    let read: RepositoryPreviewResponse = serde_json::from_value(bare)?;
    assert_eq!(read, serde_json::from_value(without)?);
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn the_actions_show_every_state_of_a_step() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    let track = action_request("track", &key(1));
    action_example(&harness, "track", &track).await?;
    let again = action_request("track", &key(2));
    action_example(&harness, "track-again", &again).await?;

    // GitHub does not answer the star, so the metadata is stored and the star is not.
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&harness.provider)
        .await;
    action_example(&harness, "star-partial", &star_request(&key(3))).await?;
    action_example(&harness, "star", &star_request(&key(4))).await?;

    // The token is known to lack the permission.
    sqlx::query("update github_catalog.github_accounts set granted_scopes = '{}'")
        .execute(harness.database.database.pool())
        .await?;
    action_example(&harness, "star-refused", &star_request(&key(5))).await?;
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn the_undo_actions_show_what_still_holds_the_repository() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    for request in [star_request(&key(10)), action_request("track", &key(11))] {
        let (status, answer) = harness.act(FIRST_USER, &request).await?;
        assert_eq!(status, 200, "{answer}");
    }
    action_example(&harness, "untrack-still-held", &untrack_request(&key(12))).await?;
    action_example(&harness, "unstar", &account_request("unstar", &key(13))).await?;

    let (status, answer) = harness
        .act(FIRST_USER, &action_request("track", &key(14)))
        .await?;
    assert_eq!(status, 200, "{answer}");
    action_example(&harness, "untrack", &untrack_request(&key(15))).await?;
    harness.database.cleanup().await?;
    Ok(())
}
