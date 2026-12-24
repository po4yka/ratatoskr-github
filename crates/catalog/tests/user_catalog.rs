//! What a synchronization and an action leave for the readers of a catalog.

use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::rate_limit::{RateLimitLedger, TokenRef};
use ratatoskr_github_catalog::reads::{
    PageRequest, RepositoryFilter, RepositoryView, read_account, read_repositories,
};
use ratatoskr_github_catalog::test_support::TestDatabase;
use ratatoskr_github_catalog::{
    WatchBaseline, register_repository_analysis_watch, run_full_snapshot, run_incremental_scan,
    run_star_list_snapshot, set_repository_analysis_watch_enabled, upsert_repository,
};
use ratatoskr_identifiers::{TenantRef, WireTimestamp};
use serde_json::{Value, json};
use uuid::Uuid;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const OWNER: &str = "user:018f0000-0000-7000-8000-000000000b01";

struct Fixture {
    database: TestDatabase,
    server: MockServer,
    gateway: ReqwestGithubApi,
    ledger: RateLimitLedger,
    token: TokenRef,
    account_id: Uuid,
}

impl Fixture {
    async fn create() -> Result<Self, Box<dyn std::error::Error>> {
        let database = TestDatabase::create().await?;
        let account_id = Uuid::now_v7();
        sqlx::query(
            "insert into github_catalog.github_accounts
                 (account_id, owner_ref, status, provider_user_id)
             values ($1, $2, 'connected', 1)",
        )
        .bind(account_id)
        .bind(OWNER)
        .execute(database.database.pool())
        .await?;
        let server = MockServer::start().await;
        let gateway = ReqwestGithubApi::for_base_url(&server.uri())?;
        Ok(Self {
            database,
            server,
            gateway,
            ledger: RateLimitLedger::new(),
            token: TokenRef::from_label("user-catalog"),
            account_id,
        })
    }

    /// Serves `stars` as the whole listing, in place of what was served before.
    async fn serve(&self, stars: &[Value]) {
        self.server.reset().await;
        for (page, body) in [("1", json!(stars)), ("2", json!([]))] {
            Mock::given(method("GET"))
                .and(path("/user/starred"))
                .and(query_param("page", page))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&self.server)
                .await;
        }
    }

    async fn full(&self) -> TestResult {
        run_full_snapshot(
            &self.database.database,
            &self.gateway,
            &self.ledger,
            &self.token,
            self.account_id,
        )
        .await?;
        Ok(())
    }

    async fn incremental(&self) -> TestResult {
        run_incremental_scan(
            &self.database.database,
            &self.gateway,
            &self.ledger,
            &self.token,
            self.account_id,
        )
        .await?;
        Ok(())
    }

    async fn repositories(&self) -> Result<Vec<RepositoryView>, Box<dyn std::error::Error>> {
        let page = PageRequest {
            limit: 100,
            after: None,
        };
        let filter = RepositoryFilter::default();
        Ok(
            read_repositories(&self.database.database, OWNER, filter, page)
                .await?
                .items,
        )
    }
}

fn star(id: i64, starred_at: &str, stargazers: i64) -> Value {
    json!({ "starred_at": starred_at, "repo": {
        "id": id, "full_name": format!("acme/widget-{id}"), "description": "Widgets",
        "language": "Rust", "stargazers_count": stargazers, "forks_count": 12, "topics": [],
        "default_branch": "main", "pushed_at": "2026-06-30T08:15:00Z",
    }})
}

#[tokio::test]
async fn a_listing_of_stars_gives_the_facts_of_each_repository() -> TestResult {
    let fixture = Fixture::create().await?;
    fixture.serve(&[star(1, "2026-01-01T00:00:00Z", 5)]).await;
    fixture.full().await?;

    let seen = fixture.repositories().await?;
    let [first] = seen.as_slice() else {
        return Err(format!("one repository, got {seen:?}").into());
    };
    assert_eq!(first.full_name.as_deref(), Some("acme/widget-1"));
    assert_eq!(first.description.as_deref(), Some("Widgets"));
    assert_eq!(first.language.as_deref(), Some("Rust"));
    assert_eq!((first.stars, first.forks), (Some(5), Some(12)));
    assert_eq!(
        first.pushed_at.map(WireTimestamp::to_wire).as_deref(),
        Some("2026-06-30T08:15:00Z")
    );
    assert_eq!(first.added_at.to_wire(), "2026-01-01T00:00:00Z");
    assert!(first.fetched_at.is_some());

    // An incremental scan brings the facts of a new star, and a full one refreshes the old ones.
    let listing = [
        star(2, "2026-01-02T00:00:00Z", 9),
        star(1, "2026-01-01T00:00:00Z", 6),
    ];
    fixture.serve(&listing).await;
    fixture.incremental().await?;
    let stars = |seen: &[RepositoryView]| seen.iter().map(|view| view.stars).collect::<Vec<_>>();
    assert_eq!(
        stars(&fixture.repositories().await?),
        [Some(9), Some(5)],
        "the scan stops at the first known star"
    );
    fixture.full().await?;
    assert_eq!(stars(&fixture.repositories().await?), [Some(9), Some(6)]);
    fixture.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_repository_keeps_its_place_until_the_user_lets_it_go() -> TestResult {
    let fixture = Fixture::create().await?;
    let database = &fixture.database.database;
    let repository = upsert_repository(database, 1).await?.repository_id;
    let watch = register_repository_analysis_watch(
        database,
        TenantRef::parse(OWNER)?,
        repository,
        WatchBaseline::Unevaluated,
    )
    .await?
    .watch_id;
    let tracked = fixture.repositories().await?;
    assert_eq!(tracked.len(), 1);

    // A star on a tracked repository does not move it.
    fixture.serve(&[star(1, "2026-01-01T00:00:00Z", 5)]).await;
    fixture.full().await?;
    let starred = fixture.repositories().await?;
    assert!(starred[0].starred && starred[0].tracked);
    assert_eq!(starred[0].added_at, tracked[0].added_at);

    // It leaves with its last relation and takes a new place when it comes back.
    set_repository_analysis_watch_enabled(database, watch, false).await?;
    assert_eq!(fixture.repositories().await?.len(), 1);
    fixture.serve(&[]).await;
    fixture.full().await?;
    assert_eq!(fixture.repositories().await?, []);
    set_repository_analysis_watch_enabled(database, watch, true).await?;
    assert!(fixture.repositories().await?[0].added_at > tracked[0].added_at);
    fixture.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_failed_run_stores_a_code_and_the_name_of_the_list() -> TestResult {
    let fixture = Fixture::create().await?;
    fixture.server.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&fixture.server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": { "viewer": {
            "lists": { "pageInfo": { "hasNextPage": false, "endCursor": null }, "edges": [{ "node": {
                "id": "UL_1", "name": "Everything",
                "items": { "pageInfo": { "hasNextPage": true }, "edges": [] },
            }}]}
        }}})))
        .mount(&fixture.server)
        .await;
    fixture.full().await?;
    run_star_list_snapshot(
        &fixture.database.database,
        &fixture.gateway,
        &fixture.ledger,
        &fixture.token,
        fixture.account_id,
    )
    .await?;

    let account = read_account(&fixture.database.database, OWNER)
        .await?
        .ok_or("the account exists")?;
    let full = account.syncs.full.ok_or("a full run ended")?;
    assert_eq!(full.failure_code.as_deref(), Some("access_refused"));
    let lists = account.syncs.star_lists.ok_or("a list run ended")?;
    assert_eq!(lists.failure_code.as_deref(), Some("list_too_large"));
    assert_eq!(lists.failed_list_name.as_deref(), Some("Everything"));
    fixture.database.cleanup().await?;
    Ok(())
}
