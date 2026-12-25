//! The routes that read the catalog of the user whom Edge names.

mod example_support;
mod read_support;

use std::collections::BTreeSet;

use read_support::{Fixture, OTHER, TestResult, USER, uuid};
use serde_json::{Value, json};

/// Walks a listing to its end and returns the ids in the order of the pages.
async fn walk(
    fixture: &Fixture,
    path: &str,
    limit: usize,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let after = cursor.map_or_else(String::new, |cursor| format!("&cursor={cursor}"));
        let (status, page) = fixture
            .get(USER, &format!("{path}?limit={limit}{after}"))
            .await?;
        assert_eq!(status, 200, "{page}");
        seen.extend(ids(&page));
        match page.get("next_cursor").and_then(Value::as_str) {
            Some(next) => cursor = Some(next.to_owned()),
            None => return Ok(seen),
        }
    }
}

fn ids(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn the_answers_equal_the_committed_examples() -> TestResult {
    let fixture = Fixture::create().await?;
    fixture.seed_example().await?;

    for (name, path) in [
        ("account", "/v1/gh/account".to_owned()),
        (
            "repositories",
            "/v1/gh/repositories?limit=2&relation=starred".to_owned(),
        ),
        ("repository", format!("/v1/gh/repositories/{}", uuid(1))),
        (
            "repository-tracked-only",
            format!("/v1/gh/repositories/{}", uuid(4)),
        ),
        ("lists", "/v1/gh/lists".to_owned()),
    ] {
        let (status, body) = fixture.get(USER, &path).await?;
        assert_eq!(status, 200, "{name}: {body}");
        example_support::assert_example("catalog-read", name, &body)?;
    }
    fixture.cleanup().await
}

#[tokio::test]
async fn a_user_sees_starred_tracked_and_listed_repositories_and_no_others() -> TestResult {
    let fixture = Fixture::create().await?;
    fixture.account(USER, 1).await?;
    fixture.account(OTHER, 2).await?;
    let list = fixture
        .list(1, 50, "Reading", "2026-01-01T00:00:00Z")
        .await?;
    let foreign_list = fixture
        .list(2, 51, "Theirs", "2026-01-01T00:00:00Z")
        .await?;
    for id in 1..=6 {
        fixture.repository(id).await?;
    }
    fixture.star(1, 1, "2026-01-01T00:00:00Z").await?;
    fixture.track(USER, 2).await?;
    fixture.member(list, 3).await?;
    fixture.star(2, 4, "2026-01-01T00:00:00Z").await?;
    fixture.star(1, 5, "2026-01-01T00:00:00Z").await?;
    fixture.unstar(1, 5).await?;

    let all: BTreeSet<_> = walk(&fixture, "/v1/gh/repositories", 100)
        .await?
        .into_iter()
        .collect();
    let expected: BTreeSet<_> = [1, 2, 3].map(|id| uuid(id).to_string()).into();
    assert_eq!(all, expected);

    for (query, id) in [
        ("relation=starred".to_owned(), 1),
        ("relation=tracked".to_owned(), 2),
        (format!("list_id={list}"), 3),
    ] {
        let (_, page) = fixture
            .get(USER, &format!("/v1/gh/repositories?{query}"))
            .await?;
        assert_eq!(ids(&page), [uuid(id).to_string()], "{query}");
    }

    // An object of another user and a missing one get the same answer.
    let (missing_status, missing) = fixture
        .get(USER, &format!("/v1/gh/repositories/{}", uuid(99)))
        .await?;
    assert_eq!(missing_status, 404);
    for foreign in [4, 5, 6] {
        let answer = fixture
            .get(USER, &format!("/v1/gh/repositories/{}", uuid(foreign)))
            .await?;
        assert_eq!(answer, (404, missing.clone()), "{foreign}");
    }
    let (_, missing) = fixture
        .get(USER, &format!("/v1/gh/repositories?list_id={}", uuid(99)))
        .await?;
    let foreign = fixture
        .get(USER, &format!("/v1/gh/repositories?list_id={foreign_list}"))
        .await?;
    assert_eq!(foreign, (404, missing));
    fixture.cleanup().await
}

#[tokio::test]
async fn a_walk_visits_each_repository_once_while_a_sync_writes() -> TestResult {
    let fixture = Fixture::create().await?;
    fixture.account(USER, 1).await?;
    // Three share one instant, so the id has to break the tie.
    for (id, starred_at) in [
        (1, "2026-01-01T00:00:00Z"),
        (2, "2026-01-02T00:00:00Z"),
        (3, "2026-01-02T00:00:00Z"),
        (4, "2026-01-02T00:00:00Z"),
        (5, "2026-01-05T00:00:00.123456Z"),
    ] {
        fixture.repository(id).await?;
        fixture.star(1, id, starred_at).await?;
    }
    fixture.repository(6).await?;
    fixture.track(USER, 6).await?;

    let (_, first) = fixture.get(USER, "/v1/gh/repositories?limit=2").await?;
    assert_eq!(ids(&first), [uuid(6), uuid(5)].map(|id| id.to_string()));

    // A new star, and a star on a repository that the walk has already shown and on one that it
    // has not reached yet: the last two keep their places.
    fixture.repository(7).await?;
    fixture.star(1, 7, "2026-12-01T00:00:00Z").await?;
    fixture.star(1, 6, "2026-01-03T00:00:00Z").await?;
    fixture.track(USER, 1).await?;

    let mut rest = Vec::new();
    let mut cursor = first["next_cursor"].as_str().map(str::to_owned);
    while let Some(after) = cursor {
        let (_, page) = fixture
            .get(USER, &format!("/v1/gh/repositories?limit=2&cursor={after}"))
            .await?;
        rest.extend(ids(&page));
        cursor = page["next_cursor"].as_str().map(str::to_owned);
    }
    assert_eq!(rest, [4, 3, 2, 1].map(|id| uuid(id).to_string()));

    // A repository that left and came back is a new entry of the listing.
    fixture.unstar(1, 2).await?;
    fixture.star(1, 2, "2026-12-02T00:00:00Z").await?;
    let again = walk(&fixture, "/v1/gh/repositories", 3).await?;
    assert_eq!(again.len(), 7);
    assert_eq!(
        again.iter().position(|id| *id == uuid(2).to_string()),
        Some(1),
        "only the repository that was tracked today is newer: {again:?}"
    );
    fixture.cleanup().await
}

#[tokio::test]
async fn the_star_lists_are_walked_newest_first() -> TestResult {
    let fixture = Fixture::create().await?;
    fixture.account(USER, 1).await?;
    fixture.account(OTHER, 2).await?;
    let one = fixture.list(1, 50, "One", "2026-01-01T00:00:00Z").await?;
    let two = fixture.list(1, 51, "Two", "2026-01-01T00:00:00Z").await?;
    let three = fixture.list(1, 52, "Three", "2026-02-01T00:00:00Z").await?;
    fixture
        .list(2, 53, "Theirs", "2026-03-01T00:00:00Z")
        .await?;
    fixture.remove_list(1, 54).await?;

    let seen = walk(&fixture, "/v1/gh/lists", 1).await?;
    assert_eq!(seen, [three, two, one].map(|id| id.to_string()));
    fixture.cleanup().await
}

#[tokio::test]
async fn a_repository_without_facts_answers_null_and_never_a_made_up_value() -> TestResult {
    let fixture = Fixture::create().await?;
    fixture.account(USER, 1).await?;
    let list = fixture
        .list(1, 50, "Reading", "2026-01-01T00:00:00Z")
        .await?;
    fixture.bare_repository(1, "acme/listed").await?;
    fixture.member(list, 1).await?;

    let (status, body) = fixture
        .get(USER, &format!("/v1/gh/repositories/{}", uuid(1)))
        .await?;

    assert_eq!(status, 200);
    assert_eq!(body["full_name"], "acme/listed");
    assert_eq!(body["starred"], false);
    assert_eq!(body["tracked"], false);
    for unknown in [
        "description",
        "language",
        "stars",
        "forks",
        "pushed_at",
        "fetched_at",
        "starred_at",
        "analysis",
    ] {
        assert_eq!(body.get(unknown), Some(&Value::Null), "{unknown}");
    }
    fixture.cleanup().await
}

#[tokio::test]
async fn the_analysis_is_the_newest_request_of_this_user() -> TestResult {
    let fixture = Fixture::create().await?;
    fixture.repository(1).await?;
    fixture.track(USER, 1).await?;
    fixture.track(OTHER, 1).await?;
    fixture
        .analysis(USER, 1, 'a', "2026-01-01T00:00:00Z", "completed")
        .await?;
    fixture
        .analysis(USER, 1, 'b', "2026-01-02T00:00:00Z", "failed")
        .await?;
    fixture
        .analysis(OTHER, 1, 'c', "2026-01-03T00:00:00Z", "queued")
        .await?;

    let path = format!("/v1/gh/repositories/{}", uuid(1));
    let (_, body) = fixture.get(USER, &path).await?;

    assert_eq!(
        body["analysis"],
        json!({
            "status": "failed",
            "failure_code": "source_unavailable",
            "requested_at": "2026-01-02T00:00:00Z",
            "finished_at": "2026-01-02T00:01:00Z",
        })
    );
    fixture.cleanup().await
}

#[tokio::test]
async fn the_account_says_what_the_last_syncs_left_out() -> TestResult {
    let fixture = Fixture::create().await?;
    let (status, missing) = fixture.get(USER, "/v1/gh/account").await?;
    assert_eq!(
        (status, &missing["code"]),
        (404, &json!("github.account.not_found"))
    );

    fixture.account(USER, 1).await?;
    fixture.account(OTHER, 2).await?;
    let (_, fresh) = fixture.get(USER, "/v1/gh/account").await?;
    assert_eq!(
        fresh["syncs"],
        json!({ "full": null, "incremental": null, "star_lists": null })
    );
    assert_eq!(
        fresh["account_ref"],
        json!(format!("github-account:{}", uuid(1001))),
        "the value that an action takes as `account_ref`"
    );

    fixture.run(1, "full", "2026-01-01T00:00:00Z", None).await?;
    fixture
        .run(
            1,
            "full",
            "2026-01-02T00:00:00Z",
            Some(("provider_unavailable", None)),
        )
        .await?;
    fixture
        .run(1, "incremental", "2026-01-03T00:00:00Z", None)
        .await?;
    fixture
        .run(
            1,
            "star_lists",
            "2026-01-04T00:00:00Z",
            Some(("list_too_large", Some("Everything"))),
        )
        .await?;
    fixture
        .run(2, "star_lists", "2026-01-05T00:00:00Z", None)
        .await?;
    fixture.require_reauthorization(1).await?;

    let (_, account) = fixture.get(USER, "/v1/gh/account").await?;
    assert_eq!(account["status"], "reauthorization_required");
    assert_eq!(
        account.get("account_ref"),
        Some(&Value::Null),
        "no action can use an account that is not connected"
    );
    assert_eq!(
        account["syncs"],
        json!({
            "full": {
                "status": "failed",
                "ended_at": "2026-01-02T00:00:00Z",
                "last_completed_at": "2026-01-01T00:00:00Z",
                "failure_code": "provider_unavailable",
                "failed_list_name": null,
                "left_out": ["stars", "removed_stars"],
            },
            "incremental": {
                "status": "completed",
                "ended_at": "2026-01-03T00:00:00Z",
                "last_completed_at": "2026-01-03T00:00:00Z",
                "failure_code": null,
                "failed_list_name": null,
                "left_out": ["removed_stars"],
            },
            "star_lists": {
                "status": "failed",
                "ended_at": "2026-01-04T00:00:00Z",
                "last_completed_at": null,
                "failure_code": "list_too_large",
                "failed_list_name": "Everything",
                "left_out": ["star_lists"],
            },
        })
    );
    assert!(
        !account.to_string().contains("raw provider text"),
        "the stored reason stays inside the service"
    );
    fixture.cleanup().await
}

#[tokio::test]
async fn a_wrong_request_is_refused_and_every_answer_is_not_stored() -> TestResult {
    let fixture = Fixture::create().await?;
    fixture.account(USER, 1).await?;
    let id = uuid(1);
    for path in [
        "/v1/gh/repositories?limit=0".to_owned(),
        "/v1/gh/repositories?limit=101".to_owned(),
        "/v1/gh/repositories?limit=ten".to_owned(),
        "/v1/gh/repositories?limit=1&limit=2".to_owned(),
        "/v1/gh/repositories?page=2".to_owned(),
        "/v1/gh/repositories?relation=ignored".to_owned(),
        "/v1/gh/repositories?list_id=reading".to_owned(),
        "/v1/gh/repositories?cursor=".to_owned(),
        "/v1/gh/repositories?cursor=25".to_owned(),
        format!("/v1/gh/repositories?cursor={}", "z".repeat(48)),
        format!("/v1/gh/repositories?cursor={}", "f".repeat(48)),
        format!("/v1/gh/repositories?cursor=7fffffffffffffff{}", id.simple()),
        "/v1/gh/lists?limit=0".to_owned(),
        "/v1/gh/lists?relation=starred".to_owned(),
        "/v1/gh/lists?cursor=x".to_owned(),
        "/v1/gh/account?verbose=1".to_owned(),
        "/v1/gh/repositories/not-a-uuid".to_owned(),
        format!("/v1/gh/repositories/{id}?verbose=1"),
    ] {
        let (status, body) = fixture.get(USER, &path).await?;
        assert_eq!(
            (status, &body["code"]),
            (400, &json!("github.request.invalid")),
            "{path}"
        );
    }
    for path in [
        "/v1/gh/repositories".to_owned(),
        "/v1/gh/lists".to_owned(),
        "/v1/gh/account".to_owned(),
        format!("/v1/gh/repositories/{id}"),
    ] {
        let (status, body) = fixture.get("", &path).await?;
        assert_eq!(
            (status, &body["code"]),
            (401, &json!("github.request.unauthenticated")),
            "{path}"
        );
    }
    let (_, page) = fixture.get(USER, "/v1/gh/repositories").await?;
    assert_eq!(page, json!({ "items": [], "next_cursor": null }));
    fixture.cleanup().await
}
