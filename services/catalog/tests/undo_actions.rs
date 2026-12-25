//! `untrack` and `unstar`: what each one ends, and what still keeps the repository.

mod action_support;

use action_support::{
    FIRST_USER, Harness, SECOND_USER, TestResult, account_request, action_request, star_request,
    untrack_request,
};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

const ACTIONS: &str = "/v1/gh/repositories/actions";

fn key(number: u8) -> String {
    format!("undo-action.018f0000-0000-7000-8000-0000000009{number:02}")
}

fn done(status: &str) -> Value {
    json!({ "status": status })
}

fn skipped(reason: &str) -> Value {
    json!({ "status": "skipped", "reason": reason })
}

/// Runs an action that must be answered with 200.
async fn run(
    harness: &Harness,
    user: &str,
    request: &Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let (status, answer) = harness.act(user, request).await?;
    assert_eq!(status, 200, "{answer}");
    Ok(answer)
}

/// The mode, whether the first user tracks the repository, and whether they star it.
async fn state(
    harness: &Harness,
) -> Result<(Option<String>, bool, bool), Box<dyn std::error::Error>> {
    Ok(sqlx::query_as(
        "select mode,
                exists (select 1 from github_catalog.repository_watches watch
                        where watch.repository_id = r.repository_id and watch.enabled
                          and watch.owner_ref = $1),
                exists (select 1 from github_catalog.current_star_state star
                        where star.repository_id = r.repository_id and star.starred)
         from github_catalog.repositories r where provider_repository_id = 42",
    )
    .bind(format!("user:{FIRST_USER}"))
    .fetch_one(harness.database.database.pool())
    .await?)
}

/// Puts the repository into an active star list of the first user.
async fn list_it(harness: &Harness) -> TestResult {
    sqlx::query(
        "with list as (
             insert into github_catalog.star_lists (list_id, account_id, provider_list_id, name)
             select gen_random_uuid(), account_id, 'L_1', 'Reading'
             from github_catalog.github_accounts
             returning list_id
         )
         insert into github_catalog.star_list_memberships
             (list_id, repository_id, member, last_observed_at)
         select list_id, repository_id, true, now()
         from list, github_catalog.repositories where provider_repository_id = 42",
    )
    .execute(harness.database.database.pool())
    .await?;
    Ok(())
}

async fn provider_requests(harness: &Harness) -> usize {
    harness
        .provider
        .received_requests()
        .await
        .unwrap_or_default()
        .len()
}

async fn dirty_generation(harness: &Harness) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(sqlx::query_scalar(
        "select dirty_generation from github_catalog.backup_policy_publication_cursor",
    )
    .fetch_one(harness.database.database.pool())
    .await?)
}

#[tokio::test]
async fn untrack_ends_the_watch_and_the_policy_entry_without_github() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    run(&harness, FIRST_USER, &action_request("track", &key(1))).await?;
    assert_eq!(
        state(&harness).await?,
        (Some("tracked".into()), true, false)
    );
    let before = provider_requests(&harness).await;
    let marks = dirty_generation(&harness).await?;

    let answer = run(&harness, FIRST_USER, &untrack_request(&key(2))).await?;

    assert_eq!(
        answer,
        json!({
            "aggregate": "succeeded",
            "metadata": skipped("not_applicable"),
            "provider_star": skipped("not_applicable"),
            "desired_backup": done("accepted"),
            "watch": done("succeeded"),
        })
    );
    assert_eq!(state(&harness).await?, (None, false, false));
    assert_eq!(
        provider_requests(&harness).await,
        before,
        "no call to GitHub"
    );
    assert!(dirty_generation(&harness).await? > marks);

    // Nothing is left to undo, and the same key gives the first answer again.
    let again = run(&harness, FIRST_USER, &untrack_request(&key(3))).await?;
    assert_eq!(again["watch"], done("already_applied"));
    assert_eq!(again["desired_backup"], done("already_applied"));
    assert_eq!(again["aggregate"], "succeeded");
    assert_eq!(
        run(&harness, FIRST_USER, &untrack_request(&key(2))).await?,
        answer
    );

    // A new track after it works as the first one did.
    run(&harness, FIRST_USER, &action_request("track", &key(4))).await?;
    assert_eq!(
        state(&harness).await?,
        (Some("tracked".into()), true, false)
    );
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn untrack_says_that_the_star_of_the_user_still_holds_the_repository() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    run(&harness, FIRST_USER, &star_request(&key(1))).await?;
    run(&harness, FIRST_USER, &action_request("track", &key(2))).await?;

    let answer = run(&harness, FIRST_USER, &untrack_request(&key(3))).await?;

    assert_eq!(answer["watch"], done("succeeded"));
    assert_eq!(answer["desired_backup"], skipped("still_held"));
    assert_eq!(state(&harness).await?, (Some("auto".into()), false, true));
    let again = run(&harness, FIRST_USER, &untrack_request(&key(4))).await?;
    assert_eq!(again["watch"], done("already_applied"));
    assert_eq!(again["desired_backup"], skipped("still_held"));
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn untrack_leaves_the_watch_of_another_user_alone_and_does_not_name_it() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    run(&harness, FIRST_USER, &action_request("track", &key(1))).await?;
    run(&harness, SECOND_USER, &action_request("track", &key(2))).await?;

    let answer = run(&harness, FIRST_USER, &untrack_request(&key(3))).await?;

    assert_eq!(answer["desired_backup"], done("accepted"));
    assert_eq!(
        state(&harness).await?,
        (Some("tracked".into()), false, false),
        "the second user still tracks it"
    );
    run(&harness, SECOND_USER, &untrack_request(&key(4))).await?;
    assert_eq!(state(&harness).await?, (None, false, false));
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn two_users_that_untrack_at_once_end_the_policy_entry() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    for round in 0..5_u8 {
        let number = |step: u8| key(round * 4 + step);
        run(&harness, FIRST_USER, &action_request("track", &number(1))).await?;
        run(&harness, SECOND_USER, &action_request("track", &number(2))).await?;
        let (first, second) = (untrack_request(&number(3)), untrack_request(&number(4)));
        let (first, second) = tokio::join!(
            run(&harness, FIRST_USER, &first),
            run(&harness, SECOND_USER, &second)
        );
        assert_eq!(first?["watch"], done("succeeded"));
        assert_eq!(second?["watch"], done("succeeded"));
        assert_eq!(state(&harness).await?, (None, false, false));
    }
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn untrack_of_a_user_without_a_watch_changes_nothing() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    let unknown = run(&harness, SECOND_USER, &untrack_request(&key(1))).await?;
    assert_eq!(unknown["watch"], done("already_applied"));
    assert_eq!(unknown["desired_backup"], done("already_applied"));
    assert_eq!(harness.count("repositories").await?, 0);

    run(&harness, FIRST_USER, &action_request("track", &key(2))).await?;
    let marks = dirty_generation(&harness).await?;
    let foreign = run(&harness, SECOND_USER, &untrack_request(&key(3))).await?;
    assert_eq!(foreign, unknown, "the answer does not tell of another user");
    assert_eq!(
        state(&harness).await?,
        (Some("tracked".into()), true, false)
    );
    assert_eq!(dirty_generation(&harness).await?, marks);
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_star_list_alone_does_not_hold_the_policy_entry() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    run(&harness, FIRST_USER, &action_request("track", &key(1))).await?;
    list_it(&harness).await?;

    let answer = run(&harness, FIRST_USER, &untrack_request(&key(2))).await?;
    assert_eq!(answer["desired_backup"], done("accepted"));
    assert_eq!(state(&harness).await?, (None, false, false));

    // While the repository is in the policy, the list keeps this user in the entry.
    run(&harness, FIRST_USER, &action_request("track", &key(3))).await?;
    run(&harness, SECOND_USER, &action_request("track", &key(4))).await?;
    let answer = run(&harness, FIRST_USER, &untrack_request(&key(5))).await?;
    assert_eq!(answer["desired_backup"], skipped("still_held"));
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn unstar_removes_the_star_at_github_and_here_at_once() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    run(&harness, FIRST_USER, &star_request(&key(1))).await?;
    assert_eq!(state(&harness).await?, (Some("auto".into()), false, true));

    let request = account_request("unstar", &key(2));
    let (status, answer) = harness
        .post_as(FIRST_USER, Some("browser"), ACTIONS, &request)
        .await?;

    assert_eq!(status, 200, "{answer}");
    assert_eq!(
        answer,
        json!({
            "aggregate": "succeeded",
            "metadata": skipped("not_applicable"),
            "provider_star": done("succeeded"),
            "desired_backup": done("accepted"),
        })
    );
    assert_eq!(state(&harness).await?, (None, false, false));
    let audit: Vec<(String, String, String, String)> = sqlx::query_as(
        "select operation_kind, source, outcome, principal from github_catalog.mutation_audit
         where operation_kind = 'unstar'",
    )
    .fetch_all(harness.database.database.pool())
    .await?;
    assert_eq!(
        audit,
        [(
            "unstar".to_owned(),
            "web".to_owned(),
            "applied".to_owned(),
            format!("user:{FIRST_USER}")
        )]
    );

    let sent = provider_requests(&harness).await;
    assert_eq!(run(&harness, FIRST_USER, &request).await?, answer);
    assert_eq!(provider_requests(&harness).await, sent, "a replay");
    let again = run(&harness, FIRST_USER, &account_request("unstar", &key(3))).await?;
    assert_eq!(again["provider_star"], done("already_applied"));
    assert_eq!(again["desired_backup"], done("already_applied"));
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn unstar_says_that_the_watch_of_the_user_still_holds_the_repository() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    run(&harness, FIRST_USER, &star_request(&key(1))).await?;
    run(&harness, FIRST_USER, &action_request("track", &key(2))).await?;

    let answer = run(&harness, FIRST_USER, &account_request("unstar", &key(3))).await?;

    assert_eq!(answer["provider_star"], done("succeeded"));
    assert_eq!(answer["desired_backup"], skipped("still_held"));
    assert!(answer.get("watch").is_none(), "{answer}");
    assert_eq!(
        state(&harness).await?,
        (Some("tracked".into()), true, false)
    );
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn unstar_is_refused_before_github_without_the_account_or_the_permission() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    run(&harness, FIRST_USER, &star_request(&key(1))).await?;
    let sent = provider_requests(&harness).await;

    let foreign = run(&harness, SECOND_USER, &account_request("unstar", &key(2))).await?;
    sqlx::query("update github_catalog.github_accounts set granted_scopes = '{}'")
        .execute(harness.database.database.pool())
        .await?;
    let unscoped = run(&harness, FIRST_USER, &account_request("unstar", &key(3))).await?;

    for (answer, reason) in [(foreign, "not_authorized"), (unscoped, "scope_missing")] {
        assert_eq!(
            answer,
            json!({
                "aggregate": "failed",
                "metadata": skipped("not_applicable"),
                "provider_star": { "status": "refused", "reason": reason },
                "desired_backup": skipped("prerequisite_failed"),
            })
        );
    }
    assert_eq!(provider_requests(&harness).await, sent);
    assert_eq!(state(&harness).await?, (Some("auto".into()), false, true));
    harness.database.cleanup().await?;
    Ok(())
}

/// The write names the repository by its name, so a name that moved must not reach it.
#[tokio::test]
async fn unstar_does_not_touch_another_repository_that_has_the_name_now() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    run(&harness, FIRST_USER, &star_request(&key(1))).await?;
    let mut request = account_request("unstar", &key(2));
    request["target"]["github_repository_numeric_id"] = json!(41);

    let answer = run(&harness, FIRST_USER, &request).await?;

    assert_eq!(
        answer["provider_star"],
        json!({ "status": "refused", "reason": "target_changed" })
    );
    assert_eq!(answer["desired_backup"], skipped("prerequisite_failed"));
    assert_eq!(state(&harness).await?, (Some("auto".into()), false, true));
    let removals = harness
        .provider
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| String::from_utf8_lossy(&request.body).contains("removeStar"))
        .count();
    assert_eq!(removals, 0);
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn an_unstar_that_github_does_not_confirm_changes_nothing_here() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    run(&harness, FIRST_USER, &star_request(&key(1))).await?;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .mount(&harness.provider)
        .await;

    let answer = run(&harness, FIRST_USER, &account_request("unstar", &key(2))).await?;

    assert_eq!(answer["aggregate"], "failed");
    assert_eq!(
        answer["provider_star"],
        json!({ "status": "failed", "reason": "provider_unavailable" })
    );
    assert_eq!(answer["desired_backup"], skipped("prerequisite_failed"));
    assert_eq!(state(&harness).await?, (Some("auto".into()), false, true));
    harness.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_request_with_the_wrong_members_is_refused_before_any_work() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    let mut unconfirmed = account_request("unstar", &key(1));
    if let Some(members) = unconfirmed.as_object_mut() {
        members.remove("confirmation_evidence_ref");
    }
    let mut both_stars = account_request("star", &key(5));
    both_stars["mode"] = json!(["star", "unstar"]);
    let mut both_watches = action_request("track", &key(6));
    both_watches["mode"] = json!(["track", "untrack"]);
    for (request, why) in [
        (unconfirmed, "unstar needs the confirmation"),
        (
            action_request("unstar", &key(2)),
            "unstar needs the account",
        ),
        (action_request("untrack", &key(3)), "untrack refuses it"),
        (
            account_request("untrack", &key(4)),
            "untrack has no account",
        ),
        (both_stars, "one action for each request"),
        (both_watches, "one action for each request"),
    ] {
        let (status, answer) = harness.act(FIRST_USER, &request).await?;
        assert_eq!(status, 400, "{why}: {answer}");
        assert_eq!(answer["code"], "github.request.invalid", "{why}");
    }
    assert_eq!(provider_requests(&harness).await, 0);
    assert_eq!(harness.count("repository_action_attempts").await?, 0);
    harness.database.cleanup().await?;
    Ok(())
}

/// The released clients read the list of actions as a closed one and refuse the whole answer when
/// it has another name.
#[tokio::test]
async fn the_preview_of_a_starred_and_tracked_repository_does_not_name_an_undo() -> TestResult {
    let harness = Harness::start_with_account(None).await?;
    run(&harness, FIRST_USER, &star_request(&key(1))).await?;
    run(&harness, FIRST_USER, &action_request("track", &key(2))).await?;

    let (status, preview) = harness
        .post(
            FIRST_USER,
            "/v1/gh/repositories/preview",
            &json!({ "repository_url": "https://github.com/owner/repository" }),
        )
        .await?;

    assert_eq!(status, 200, "{preview}");
    assert_eq!(
        preview["available_actions"],
        json!(["metadata", "track", "star"])
    );
    harness.database.cleanup().await?;
    Ok(())
}
