//! What a personal access token is found to allow, and how that finding is stored and used.

use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::test_support::TestDatabase;
use ratatoskr_github_catalog::{
    CredentialError, CredentialKey, TokenPermission, TokenPermissions, VerifiedGithubAccount,
    connect_pat, load_active_pat, register_pat,
};
use secrecy::{ExposeSecret as _, SecretString};
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FORBIDDEN: &str = r#"{"message":"Resource not accessible by personal access token"}"#;

fn key() -> Result<CredentialKey, CredentialError> {
    CredentialKey::from_hex(
        "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
        "key-2026-12",
    )
}

fn verified(provider_user_id: i64, permissions: TokenPermissions) -> VerifiedGithubAccount {
    VerifiedGithubAccount {
        provider_user_id,
        login: "verified-login".to_owned(),
        granted_scopes: Vec::new(),
        permissions,
    }
}

async fn mount(server: &MockServer, verb: &str, route: &str, reply: ResponseTemplate) {
    Mock::given(method(verb))
        .and(path(route))
        .respond_with(reply)
        .mount(server)
        .await;
}

#[tokio::test]
async fn a_fine_grained_token_without_permissions_reports_each_missing_one() -> TestResult {
    let server = MockServer::start().await;
    let identity = r#"{"id": 42, "login": "verified-login"}"#;
    mount(
        &server,
        "GET",
        "/user",
        ResponseTemplate::new(200).set_body_string(identity),
    )
    .await;
    for route in ["/user/starred", "/user/repos"] {
        let refusal = ResponseTemplate::new(403).set_body_string(FORBIDDEN);
        mount(&server, "GET", route, refusal).await;
    }
    let refusal = ResponseTemplate::new(403).set_body_string(FORBIDDEN);
    mount(&server, "POST", "/graphql", refusal).await;

    let account = ReqwestGithubApi::for_base_url(&server.uri())?
        .verify_pat("token")
        .await?;

    assert_eq!(account.granted_scopes, Vec::<String>::new());
    assert_eq!(
        account.permissions,
        TokenPermissions {
            granted: vec![],
            missing: vec![
                TokenPermission::StarringRead,
                TokenPermission::StarringWrite,
                TokenPermission::ListsRead,
                TokenPermission::ListsWrite,
                TokenPermission::PrivateMetadataRead,
            ],
            unverified: vec![],
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_classic_token_proves_its_writes_by_its_scopes() -> TestResult {
    let server = MockServer::start().await;
    let identity = ResponseTemplate::new(200)
        .set_body_string(r#"{"id": 42, "login": "verified-login"}"#)
        .insert_header("x-oauth-scopes", "repo, user");
    mount(&server, "GET", "/user", identity).await;
    mount(
        &server,
        "GET",
        "/user/starred",
        ResponseTemplate::new(200).set_body_string("[]"),
    )
    .await;
    mount(
        &server,
        "GET",
        "/user/repos",
        ResponseTemplate::new(200).set_body_string(r#"[{"id": 1}]"#),
    )
    .await;
    mount(
        &server,
        "POST",
        "/graphql",
        ResponseTemplate::new(200)
            .set_body_string(r#"{"data":{"viewer":{"lists":{"totalCount":2}}}}"#),
    )
    .await;

    let account = ReqwestGithubApi::for_base_url(&server.uri())?
        .verify_pat("token")
        .await?;

    assert_eq!(account.granted_scopes, ["repo", "user"]);
    assert_eq!(
        account.permissions.granted,
        [
            TokenPermission::StarringRead,
            TokenPermission::StarringWrite,
            TokenPermission::ListsRead,
            TokenPermission::ListsWrite,
            TokenPermission::PrivateMetadataRead,
        ]
    );
    Ok(())
}

#[tokio::test]
async fn an_exhausted_rate_limit_is_not_a_missing_permission() -> TestResult {
    let server = MockServer::start().await;
    let identity = r#"{"id": 42, "login": "verified-login"}"#;
    mount(
        &server,
        "GET",
        "/user",
        ResponseTemplate::new(200).set_body_string(identity),
    )
    .await;
    let limited = ResponseTemplate::new(403).insert_header("x-ratelimit-remaining", "0");
    mount(&server, "GET", "/user/starred", limited).await;

    let outcome = ReqwestGithubApi::for_base_url(&server.uri())?
        .verify_pat("token")
        .await;

    assert!(
        outcome.is_err(),
        "a rate limit must stop the check: {outcome:?}"
    );
    Ok(())
}

#[tokio::test]
async fn connecting_stores_the_permissions_and_only_one_account_per_user() -> TestResult {
    let database = TestDatabase::create().await?;
    let user_id = Uuid::now_v7();
    let permissions = TokenPermissions {
        granted: vec![TokenPermission::StarringRead],
        missing: vec![TokenPermission::ListsWrite],
        unverified: vec![TokenPermission::StarringWrite],
    };
    let account_id = connect_pat(
        &database.database,
        user_id,
        SecretString::from("first-token"),
        &key()?,
        &verified(42, permissions),
    )
    .await?;

    let stored: (Vec<String>, Vec<String>, Vec<String>) = sqlx::query_as(
        "select granted_scopes, missing_permissions, unverified_permissions
         from github_catalog.github_accounts where account_id = $1 and status = 'connected'",
    )
    .bind(account_id)
    .fetch_one(database.database.pool())
    .await?;
    assert_eq!(stored.0, ["starring:read"]);
    assert_eq!(stored.1, ["lists:write"]);
    assert_eq!(stored.2, ["starring:write"]);
    let loaded = load_active_pat(&database.database, account_id, &key()?).await?;
    assert_eq!(loaded.expose_secret(), "first-token");

    let second = connect_pat(
        &database.database,
        user_id,
        SecretString::from("second-token"),
        &key()?,
        &verified(43, TokenPermissions::default()),
    )
    .await;
    assert!(
        matches!(second, Err(CredentialError::AccountExists { account_id: existing }) if existing == account_id),
        "a second connect names the existing account: {second:?}"
    );
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_connected_account_takes_a_new_token_of_the_same_github_user_only() -> TestResult {
    let database = TestDatabase::create().await?;
    let account_id = connect_pat(
        &database.database,
        Uuid::now_v7(),
        SecretString::from("first-token"),
        &key()?,
        &verified(42, TokenPermissions::default()),
    )
    .await?;

    let foreign = register_pat(
        &database.database,
        account_id,
        SecretString::from("foreign-token"),
        &key()?,
        &verified(43, TokenPermissions::default()),
    )
    .await;
    assert!(
        matches!(foreign, Err(CredentialError::DifferentGithubUser)),
        "a token of another GitHub user must not take the account over: {foreign:?}"
    );
    let kept = load_active_pat(&database.database, account_id, &key()?).await?;
    assert_eq!(kept.expose_secret(), "first-token");

    register_pat(
        &database.database,
        account_id,
        SecretString::from("rotated-token"),
        &key()?,
        &verified(42, TokenPermissions::default()),
    )
    .await?;
    let rotated = load_active_pat(&database.database, account_id, &key()?).await?;
    assert_eq!(rotated.expose_secret(), "rotated-token");
    database.cleanup().await?;
    Ok(())
}
