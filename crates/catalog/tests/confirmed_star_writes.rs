//! A star write that GitHub confirmed while a synchronization ran, and the star of one account
//! beside the star of another.
//!
//! The runs are paused by an exhausted budget after their first page. That is the moment at which
//! the write happens, so the pages before it are older than the write.

use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::rate_limit::{RateLimitLedger, TokenRef};
use ratatoskr_github_catalog::test_support::TestDatabase;
use ratatoskr_github_catalog::{
    FullSnapshotOutcome, IncrementalScanOutcome, MutationContext, MutationRequest, MutationSource,
    MutationStatus, RepositoryRef, execute_mutation, run_full_snapshot, run_incremental_scan,
    upsert_repository,
};
use std::time::Duration;
use uuid::Uuid;
use wiremock::matchers::{body_string_contains, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The repository that the user stars or unstars during the run.
const WRITTEN: i64 = 990_401;
/// A repository that nobody touches.
const STEADY: i64 = 990_402;
/// 2100-01-01: a budget that stays exhausted for the whole test.
const NEVER: &str = "4102444800";

struct Fixture {
    database: TestDatabase,
    server: MockServer,
    gateway: ReqwestGithubApi,
    account: Uuid,
}

impl Fixture {
    async fn new() -> TestResult<Self> {
        let database = TestDatabase::create().await?;
        let server = MockServer::start().await;
        let gateway = ReqwestGithubApi::for_base_url(&server.uri())?;
        let account = account(&database, 1).await?;
        Ok(Self {
            database,
            server,
            gateway,
            account,
        })
    }

    /// Serves one page. After an `exhausted` page the run pauses.
    async fn page(&self, number: u32, items: &[String], exhausted: bool) {
        Mock::given(method("GET"))
            .and(path("/user/starred"))
            .and(query_param("page", number.to_string()))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!("[{}]", items.join(",")))
                    .insert_header("x-ratelimit-limit", "5000")
                    .insert_header(
                        "x-ratelimit-remaining",
                        if exhausted { "0" } else { "4999" },
                    )
                    .insert_header("x-ratelimit-reset", NEVER),
            )
            .mount(&self.server)
            .await;
    }

    async fn run_full(&self) -> TestResult<FullSnapshotOutcome> {
        Ok(run_full_snapshot(
            &self.database.database,
            &self.gateway,
            &RateLimitLedger::new(),
            &TokenRef::from_label("confirmed-writes"),
            self.account,
        )
        .await?)
    }

    async fn run_incremental(&self) -> TestResult<IncrementalScanOutcome> {
        Ok(run_incremental_scan(
            &self.database.database,
            &self.gateway,
            &RateLimitLedger::new(),
            &TokenRef::from_label("confirmed-writes"),
            self.account,
        )
        .await?)
    }

    /// Stars or unstars `WRITTEN` with the answer of GitHub that confirms it.
    async fn write(&self, star: bool) -> TestResult {
        let field = if star { "addStar" } else { "removeStar" };
        for (needle, data) in [
            (
                "repository(owner",
                serde_json::json!({ "repository": { "id": "gid://repository/990401" } }),
            ),
            (
                field,
                serde_json::json!({ field: {
                    "starrable": { "databaseId": WRITTEN, "viewerHasStarred": star }
                } }),
            ),
        ] {
            Mock::given(method("POST"))
                .and(path("/graphql"))
                .and(body_string_contains(needle))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "data": data,
                    "rateLimit": { "remaining": 4_990, "resetAt": "2026-08-26T10:00:00Z" }
                })))
                .mount(&self.server)
                .await;
        }
        let repository = RepositoryRef {
            provider_repository_id: WRITTEN,
            owner: "acme".to_owned(),
            name: "widgets".to_owned(),
        };
        let idempotency_key = format!("confirmed-{field}");
        let outcome = execute_mutation(
            &self.database.database,
            &self.gateway,
            &RateLimitLedger::new(),
            &TokenRef::from_label("confirmed-writes"),
            None,
            &MutationContext {
                account_id: self.account,
                principal: "web:42".to_owned(),
                source: MutationSource::Web,
            },
            if star {
                MutationRequest::Star {
                    repository,
                    idempotency_key,
                }
            } else {
                MutationRequest::Unstar {
                    repository,
                    idempotency_key,
                }
            },
        )
        .await?;
        assert_eq!(outcome.status, MutationStatus::Applied);
        Ok(())
    }

    async fn starred(&self, repository: i64) -> TestResult<bool> {
        Ok(sqlx::query_scalar(
            "select star.starred from github_catalog.current_star_state star
             join github_catalog.repositories using (repository_id)
             where star.account_id = $1 and provider_repository_id = $2",
        )
        .bind(self.account)
        .bind(repository)
        .fetch_one(self.database.database.pool())
        .await?)
    }

    async fn mode(&self, repository: i64) -> TestResult<Option<String>> {
        Ok(sqlx::query_scalar(
            "select mode from github_catalog.repositories where provider_repository_id = $1",
        )
        .bind(repository)
        .fetch_one(self.database.database.pool())
        .await?)
    }

    async fn count(&self, table_and_filter: &'static str) -> TestResult<i64> {
        Ok(sqlx::query_scalar(table_and_filter)
            .fetch_one(self.database.database.pool())
            .await?)
    }
}

async fn account(database: &TestDatabase, number: i64) -> TestResult<Uuid> {
    let account_id = Uuid::now_v7();
    sqlx::query(
        "insert into github_catalog.github_accounts
             (account_id, owner_ref, status, provider_user_id, granted_scopes)
         values ($1, $2, 'connected', $3, '{public_repo}')",
    )
    .bind(account_id)
    .bind(format!("tester-{number}"))
    .bind(number)
    .execute(database.database.pool())
    .await?;
    Ok(account_id)
}

/// A star that the catalog already holds, with the mode that a star gives.
async fn seed_star(fixture: &Fixture, account: Uuid, repository: i64) -> TestResult {
    let identity = upsert_repository(&fixture.database.database, repository).await?;
    sqlx::query(
        "insert into github_catalog.current_star_state
             (account_id, repository_id, starred, starred_at, last_observed_at)
         values ($1, $2, true, '2026-01-10T00:00:00Z', now())",
    )
    .bind(account)
    .bind(identity.repository_id)
    .execute(fixture.database.database.pool())
    .await?;
    sqlx::query("update github_catalog.repositories set mode = 'auto' where repository_id = $1")
        .bind(identity.repository_id)
        .execute(fixture.database.database.pool())
        .await?;
    Ok(())
}

async fn seed_watermark(fixture: &Fixture) -> TestResult {
    sqlx::query(
        "insert into github_catalog.star_watermarks (account_id, high_water_mark)
         values ($1, '2026-01-01T00:00:00Z')",
    )
    .bind(fixture.account)
    .execute(fixture.database.database.pool())
    .await?;
    Ok(())
}

fn item(id: i64, name: &str, starred_at: &str) -> String {
    serde_json::json!({
        "starred_at": starred_at,
        "repo": {
            "id": id, "full_name": name, "description": null, "language": "Rust",
            "stargazers_count": 1, "topics": [], "default_branch": "main", "pushed_at": null
        }
    })
    .to_string()
}

fn written() -> String {
    item(WRITTEN, "acme/widgets", "2026-01-10T00:00:00Z")
}

fn steady() -> String {
    item(STEADY, "acme/steady", "2026-01-11T00:00:00Z")
}

#[tokio::test]
async fn a_full_snapshot_does_not_bring_back_a_star_removed_while_it_ran() -> TestResult {
    let fixture = Fixture::new().await?;
    seed_star(&fixture, fixture.account, WRITTEN).await?;
    fixture.page(1, &[written(), steady()], true).await;
    fixture.page(2, &[], false).await;

    let paused = fixture.run_full().await?;
    assert!(
        matches!(paused, FullSnapshotOutcome::Paused { .. }),
        "{paused:?}"
    );
    fixture.write(false).await?;
    let completed = fixture.run_full().await?;

    assert!(
        matches!(
            completed,
            FullSnapshotOutcome::Completed {
                items_observed: 2,
                additions: 1,
                unstars: 0,
                ..
            }
        ),
        "the listing showed two, and only the steady one is an addition: {completed:?}"
    );
    assert!(!fixture.starred(WRITTEN).await?, "the older page lost");
    assert!(fixture.starred(STEADY).await?, "the rest still counts");
    assert_eq!(fixture.mode(WRITTEN).await?, None);
    assert_eq!(
        fixture
            .count("select count(*) from github_catalog.reconciliation_repairs")
            .await?,
        0,
        "an older page is no drift"
    );
    assert_eq!(
        fixture
            .count("select count(*) from github_catalog.star_observations")
            .await?,
        1,
        "the older page is no observation of a star after the write"
    );
    fixture.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_full_snapshot_does_not_remove_a_star_given_while_it_ran() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.page(1, &[steady()], true).await;
    fixture.page(2, &[], false).await;

    let paused = fixture.run_full().await?;
    assert!(
        matches!(paused, FullSnapshotOutcome::Paused { .. }),
        "{paused:?}"
    );
    fixture.write(true).await?;
    let completed = fixture.run_full().await?;

    assert!(
        matches!(completed, FullSnapshotOutcome::Completed { unstars: 0, .. }),
        "{completed:?}"
    );
    assert!(fixture.starred(WRITTEN).await?);
    assert_eq!(fixture.mode(WRITTEN).await?.as_deref(), Some("auto"));

    // The next run started after the write, so its listing is newer and has the authority again.
    let next = fixture.run_full().await?;
    assert!(
        matches!(next, FullSnapshotOutcome::Paused { .. }),
        "{next:?}"
    );
    let next = fixture.run_full().await?;
    assert!(
        matches!(next, FullSnapshotOutcome::Completed { unstars: 1, .. }),
        "{next:?}"
    );
    assert!(!fixture.starred(WRITTEN).await?);
    fixture.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn an_incremental_scan_does_not_bring_back_a_star_removed_while_it_ran() -> TestResult {
    let fixture = Fixture::new().await?;
    seed_star(&fixture, fixture.account, WRITTEN).await?;
    seed_watermark(&fixture).await?;
    fixture.page(1, &[steady()], true).await;
    fixture.page(2, &[written()], false).await;
    fixture.page(3, &[], false).await;

    let paused = fixture.run_incremental().await?;
    assert!(
        matches!(paused, IncrementalScanOutcome::Paused { .. }),
        "{paused:?}"
    );
    fixture.write(false).await?;
    let completed = fixture.run_incremental().await?;

    assert!(
        matches!(completed, IncrementalScanOutcome::Completed { .. }),
        "{completed:?}"
    );
    assert!(!fixture.starred(WRITTEN).await?, "the older answer lost");
    assert!(fixture.starred(STEADY).await?);
    assert_eq!(fixture.mode(WRITTEN).await?, None);
    fixture.database.cleanup().await?;
    Ok(())
}

/// The write holds the row of its account until it commits. A run that ends at that moment waits,
/// or it would decide without a write that it cannot see yet.
#[tokio::test]
async fn a_snapshot_that_ends_during_a_write_waits_for_it() -> TestResult {
    let fixture = Fixture::new().await?;
    seed_star(&fixture, fixture.account, WRITTEN).await?;
    fixture.page(1, &[written()], true).await;
    fixture.page(2, &[], false).await;
    let paused = fixture.run_full().await?;
    assert!(
        matches!(paused, FullSnapshotOutcome::Paused { .. }),
        "{paused:?}"
    );

    // What `execute_mutation` does in its transaction, held open.
    let mut write = fixture.database.database.pool().begin().await?;
    sqlx::query(
        "select 1 from github_catalog.github_accounts where account_id = $1 for no key update",
    )
    .bind(fixture.account)
    .execute(&mut *write)
    .await?;
    sqlx::query(
        "update github_catalog.current_star_state
         set starred = false, starred_at = null, observed_unstarred_at = now()
         where account_id = $1",
    )
    .bind(fixture.account)
    .execute(&mut *write)
    .await?;
    sqlx::query(
        "insert into github_catalog.mutation_audit
             (audit_id, idempotency_key, account_id, repository_id, operation_kind, principal,
              source, outcome)
         select gen_random_uuid(), 'held-open', $1, repository_id, 'unstar', 'web:42', 'web',
                'applied'
         from github_catalog.repositories where provider_repository_id = $2",
    )
    .bind(fixture.account)
    .bind(WRITTEN)
    .execute(&mut *write)
    .await?;

    let (completed, committed) = tokio::join!(fixture.run_full(), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        write.commit().await
    });
    committed?;
    let completed = completed?;
    assert!(
        matches!(completed, FullSnapshotOutcome::Completed { .. }),
        "{completed:?}"
    );
    assert!(!fixture.starred(WRITTEN).await?);
    fixture.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn an_unstar_keeps_the_backup_that_the_star_of_another_account_holds() -> TestResult {
    let fixture = Fixture::new().await?;
    let other = account(&fixture.database, 2).await?;
    seed_star(&fixture, fixture.account, WRITTEN).await?;
    seed_star(&fixture, other, WRITTEN).await?;

    fixture.write(false).await?;

    assert!(!fixture.starred(WRITTEN).await?);
    assert_eq!(
        fixture.mode(WRITTEN).await?.as_deref(),
        Some("auto"),
        "the other account still stars it"
    );
    fixture.database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_snapshot_keeps_the_backup_that_the_star_of_another_account_holds() -> TestResult {
    let fixture = Fixture::new().await?;
    let other = account(&fixture.database, 2).await?;
    seed_star(&fixture, fixture.account, WRITTEN).await?;
    seed_star(&fixture, fixture.account, STEADY).await?;
    seed_star(&fixture, other, WRITTEN).await?;
    fixture.page(1, &[], false).await;

    let completed = fixture.run_full().await?;

    assert!(
        matches!(completed, FullSnapshotOutcome::Completed { unstars: 2, .. }),
        "{completed:?}"
    );
    assert_eq!(
        fixture.mode(WRITTEN).await?.as_deref(),
        Some("auto"),
        "the other account still stars it"
    );
    assert_eq!(fixture.mode(STEADY).await?, None, "nobody stars it");
    fixture.database.cleanup().await?;
    Ok(())
}
