//! The preview with a stored token that GitHub refuses.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::test_support::TestDatabase;
use ratatoskr_github_catalog::{
    CredentialKey, TokenPermissions, VerifiedGithubAccount, connect_pat,
};
use ratatoskr_github_catalog_service::{RepositoryApiState, domain_router};
use secrecy::SecretString;
use tower::ServiceExt as _;
use uuid::Uuid;
use wiremock::matchers::{header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const USER: Uuid = Uuid::from_u128(0x018f_0000_0000_7000_8000_0000_0000_0f11);

#[tokio::test]
async fn a_refused_token_disconnects_the_account_and_the_next_preview_works_without_it()
-> Result<(), Box<dyn std::error::Error>> {
    let database = TestDatabase::create().await?;
    let key = CredentialKey::from_hex(&"ab".repeat(32), "test-1")?;
    connect_pat(
        &database.database,
        USER,
        SecretString::from("synthetic-refused-token"),
        &key,
        &VerifiedGithubAccount {
            provider_user_id: 1,
            login: "octocat".to_owned(),
            granted_scopes: Vec::new(),
            permissions: TokenPermissions::default(),
        },
    )
    .await?;
    let github = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget"))
        .and(header_exists("authorization"))
        .respond_with(ResponseTemplate::new(401))
        .with_priority(1)
        .expect(1)
        .mount(&github)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widget"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": 7, "full_name": "acme/widget", "description": null, "language": null,
            "stargazers_count": 0, "default_branch": "main", "pushed_at": null,
        })))
        .mount(&github)
        .await;
    let router = domain_router(RepositoryApiState::new(
        database.database.clone(),
        ReqwestGithubApi::for_base_url(&github.uri())?,
        Some(key),
    ));
    let preview = || {
        Request::post("/v1/gh/repositories/preview")
            .header("x-ratatoskr-user-id", USER.to_string())
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"repository_url": "https://github.com/acme/widget"}"#,
            ))
    };

    let refused = router.clone().oneshot(preview()?).await?;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    let (status, notifications): (String, i64) = sqlx::query_as(
        "select status, (select count(*) from github_catalog.outbox_events
                         where subject = 'evt.platform.notification.raised.v1')
         from github_catalog.github_accounts",
    )
    .fetch_one(database.database.pool())
    .await?;
    assert_eq!(
        (status.as_str(), notifications),
        ("reauthorization_required", 1)
    );

    let anonymous = router.oneshot(preview()?).await?;
    assert_eq!(anonymous.status(), StatusCode::OK);
    github.verify().await;
    database.cleanup().await?;
    Ok(())
}
