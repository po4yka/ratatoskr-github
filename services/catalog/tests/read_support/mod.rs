//! A catalog with fixed ids and times behind the real router.

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, header};
use http_body_util::BodyExt as _;
use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::test_support::{TestDatabase, enter_user_repository};
use ratatoskr_github_catalog_service::{RepositoryApiState, domain_router};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tower::ServiceExt as _;
use uuid::Uuid;

pub(crate) type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(crate) const USER: &str = "018f0000-0000-7000-8000-000000000a01";
pub(crate) const OTHER: &str = "018f0000-0000-7000-8000-000000000a02";

/// A fixed id, so that the examples do not change between runs.
pub(crate) fn uuid(number: u128) -> Uuid {
    Uuid::from_u128(0x018f_0000_0000_7000_8000_0000_0000_0000 + number)
}

fn time(value: &str) -> Result<OffsetDateTime, time::error::Parse> {
    OffsetDateTime::parse(value, &Rfc3339)
}

pub(crate) struct Fixture {
    database: TestDatabase,
    router: axum::Router,
}

impl Fixture {
    pub(crate) async fn create() -> Result<Self, Box<dyn std::error::Error>> {
        let database = TestDatabase::create().await?;
        let router = domain_router(RepositoryApiState::new(
            database.database.clone(),
            ReqwestGithubApi::for_base_url("http://127.0.0.1:9")?,
            None,
        ));
        Ok(Self { database, router })
    }

    pub(crate) async fn cleanup(self) -> TestResult {
        self.database.cleanup().await?;
        Ok(())
    }

    /// Sends one request as `user`, checks that the answer may not be stored, and decodes it.
    pub(crate) async fn get(
        &self,
        user: &str,
        path: &str,
    ) -> Result<(u16, Value), Box<dyn std::error::Error>> {
        let mut request = Request::builder().uri(path);
        if !user.is_empty() {
            request = request.header("x-ratatoskr-user-id", user);
        }
        let response = self
            .router
            .clone()
            .oneshot(request.body(Body::empty())?)
            .await?;
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&header::HeaderValue::from_static("no-store")),
            "{path}"
        );
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await?.to_bytes();
        Ok((status, serde_json::from_slice(&bytes)?))
    }

    async fn execute(
        &self,
        query: sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>,
    ) -> TestResult {
        query.execute(self.database.database.pool()).await?;
        Ok(())
    }

    /// The account of `user` has the id `uuid(1000 + number)`.
    pub(crate) async fn account(&self, user: &str, number: u128) -> TestResult {
        self.execute(
            sqlx::query(
                "insert into github_catalog.github_accounts
                     (account_id, owner_ref, status, provider_user_id, provider_login,
                      missing_permissions)
                 values ($1, $2, 'connected', $3, 'octo-reader', array['lists:write'])",
            )
            .bind(uuid(1000 + number))
            .bind(format!("user:{user}"))
            .bind(i64::try_from(number)?),
        )
        .await
    }

    pub(crate) async fn require_reauthorization(&self, account: u128) -> TestResult {
        self.execute(
            sqlx::query(
                "update github_catalog.github_accounts set status = 'reauthorization_required'
                 where account_id = $1",
            )
            .bind(uuid(1000 + account)),
        )
        .await
    }

    /// A repository that only a star list named: it has an alias and no facts.
    pub(crate) async fn bare_repository(&self, number: u128, full_name: &str) -> TestResult {
        self.execute(
            sqlx::query(
                "insert into github_catalog.repositories (repository_id, provider_repository_id)
                 values ($1, $2)",
            )
            .bind(uuid(number))
            .bind(i64::try_from(number)?),
        )
        .await?;
        self.execute(
            sqlx::query(
                "insert into github_catalog.repository_aliases
                     (alias_id, repository_id, alias_kind, alias_value)
                 values ($1, $2, 'owner_name', $3)",
            )
            .bind(Uuid::now_v7())
            .bind(uuid(number))
            .bind(full_name),
        )
        .await
    }

    pub(crate) async fn repository(&self, number: u128) -> TestResult {
        let full_name = format!("acme/widget-{number}");
        self.bare_repository(number, &full_name).await?;
        self.execute(
            sqlx::query(
                "insert into github_catalog.repository_profiles
                     (repository_id, description, language, stargazers_count,
                      forks_count, pushed_at, fetched_at)
                 values ($1, 'Widgets for <b>everyone</b>', 'Rust', 321, 12,
                         '2026-06-30T08:15:00Z', '2026-07-01T09:00:00.5Z')",
            )
            .bind(uuid(number)),
        )
        .await
    }

    async fn enter(&self, owner: &str, number: u128, at: OffsetDateTime) -> TestResult {
        enter_user_repository(&self.database.database, owner, uuid(number), at).await?;
        Ok(())
    }

    pub(crate) async fn star(&self, account: u128, number: u128, at: &str) -> TestResult {
        let owner: String = sqlx::query_scalar(
            "select owner_ref from github_catalog.github_accounts where account_id = $1",
        )
        .bind(uuid(1000 + account))
        .fetch_one(self.database.database.pool())
        .await?;
        self.enter(&owner, number, time(at)?).await?;
        self.execute(
            sqlx::query(
                "insert into github_catalog.current_star_state
                     (account_id, repository_id, starred, starred_at, last_observed_at)
                 values ($1, $2, true, $3, now())
                 on conflict (account_id, repository_id) do update set
                     starred = true, starred_at = excluded.starred_at,
                     observed_unstarred_at = null",
            )
            .bind(uuid(1000 + account))
            .bind(uuid(number))
            .bind(time(at)?),
        )
        .await
    }

    pub(crate) async fn unstar(&self, account: u128, number: u128) -> TestResult {
        self.execute(
            sqlx::query(
                "update github_catalog.current_star_state
                 set starred = false, starred_at = null, observed_unstarred_at = now()
                 where account_id = $1 and repository_id = $2",
            )
            .bind(uuid(1000 + account))
            .bind(uuid(number)),
        )
        .await
    }

    /// Tracks through the library, so the entry gets the current time.
    pub(crate) async fn track(&self, user: &str, number: u128) -> TestResult {
        ratatoskr_github_catalog::register_repository_analysis_watch(
            &self.database.database,
            ratatoskr_identifiers::TenantRef::parse(&format!("user:{user}"))?,
            uuid(number),
            ratatoskr_github_catalog::WatchBaseline::Unevaluated,
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn list(
        &self,
        account: u128,
        number: u128,
        name: &str,
        first_observed_at: &str,
    ) -> Result<Uuid, Box<dyn std::error::Error>> {
        self.execute(
            sqlx::query(
                "insert into github_catalog.star_lists
                     (list_id, account_id, provider_list_id, name, created_at)
                 values ($1, $2, $3, $4, $5)",
            )
            .bind(uuid(number))
            .bind(uuid(1000 + account))
            .bind(format!("UL_{number}"))
            .bind(name)
            .bind(time(first_observed_at)?),
        )
        .await?;
        Ok(uuid(number))
    }

    pub(crate) async fn remove_list(&self, account: u128, number: u128) -> TestResult {
        let list = self
            .list(account, number, "Gone", "2026-04-01T00:00:00Z")
            .await?;
        self.execute(
            sqlx::query(
                "update github_catalog.star_lists
                 set status = 'removed', observed_removed_at = now() where list_id = $1",
            )
            .bind(list),
        )
        .await
    }

    pub(crate) async fn member(&self, list: Uuid, number: u128) -> TestResult {
        let owner: String = sqlx::query_scalar(
            "select account.owner_ref from github_catalog.star_lists list
             join github_catalog.github_accounts account on account.account_id = list.account_id
             where list.list_id = $1",
        )
        .bind(list)
        .fetch_one(self.database.database.pool())
        .await?;
        self.enter(&owner, number, time("2026-02-01T00:00:00Z")?)
            .await?;
        self.execute(
            sqlx::query(
                "insert into github_catalog.star_list_memberships
                     (list_id, repository_id, member, last_observed_at)
                 values ($1, $2, true, now())",
            )
            .bind(list)
            .bind(uuid(number)),
        )
        .await
    }

    /// One analysis request that ended a minute after it was made, unless it is queued.
    pub(crate) async fn analysis(
        &self,
        user: &str,
        number: u128,
        digest: char,
        requested_at: &str,
        status: &str,
    ) -> TestResult {
        self.execute(
            sqlx::query(
                "insert into github_catalog.repository_analysis_requests
                     (request_id, watch_id, owner_ref, repository_id, github_repository_numeric_id,
                      source_revision, repository_attributes, request_payload,
                      attributes_digest_hex, idempotency_digest_hex, requested_contract, status,
                      not_before, outbox_message_id, analysis_result_ref, failure_code, retryable,
                      terminal_at, created_at)
                 select gen_random_uuid(), watch_id, owner_ref, repository_id, $3, '{}', '{}', '{}',
                        repeat($4, 64), repeat($4, 64), 'repository_analysis', $5, $6::timestamptz,
                        case when $5 <> 'queued' then gen_random_uuid() end,
                        case when $5 = 'completed' then 'analysis:' || gen_random_uuid() end,
                        case when $5 = 'failed' then 'source_unavailable' end,
                        case when $5 = 'failed' then false end,
                        case when $5 <> 'queued' then $6::timestamptz + interval '1 minute' end,
                        $6::timestamptz
                 from github_catalog.repository_watches
                 where owner_ref = $1 and repository_id = $2",
            )
            .bind(format!("user:{user}"))
            .bind(uuid(number))
            .bind(i64::try_from(number)?)
            .bind(digest.to_string())
            .bind(status)
            .bind(time(requested_at)?),
        )
        .await
    }

    /// One ended run. `failure` is its code and the name of the list that caused it.
    pub(crate) async fn run(
        &self,
        account: u128,
        mode: &str,
        ended_at: &str,
        failure: Option<(&str, Option<&str>)>,
    ) -> TestResult {
        self.execute(
            sqlx::query(
                "insert into github_catalog.sync_runs
                     (sync_run_id, account_id, mode, status, started_at, finished_at,
                      failure_reason, failure_code, failed_list_name)
                 values ($1, $2, $3, case when $5 is null then 'completed' else 'failed' end,
                         $4, $4, case when $5 is not null then 'raw provider text' end, $5, $6)",
            )
            .bind(Uuid::now_v7())
            .bind(uuid(1000 + account))
            .bind(mode)
            .bind(time(ended_at)?)
            .bind(failure.map(|(code, _)| code))
            .bind(failure.and_then(|(_, list)| list)),
        )
        .await
    }

    /// The catalog that the committed examples show. Every id and every time is fixed.
    pub(crate) async fn seed_example(&self) -> TestResult {
        self.account(USER, 1).await?;
        let reading = self.list(1, 50, "Reading", "2026-05-02T07:00:00Z").await?;
        self.list(1, 51, "Tools", "2026-05-01T07:00:00Z").await?;
        for (number, starred_at) in [
            (1, "2026-06-03T12:00:00Z"),
            (2, "2026-06-02T12:00:00Z"),
            (3, "2026-06-01T12:00:00Z"),
        ] {
            if number == 2 {
                self.bare_repository(2, "acme/unread").await?;
            } else {
                self.repository(number).await?;
            }
            self.star(1, number, starred_at).await?;
        }
        self.track(USER, 1).await?;
        self.member(reading, 1).await?;
        self.analysis(USER, 1, 'a', "2026-07-01T09:00:01Z", "completed")
            .await?;
        self.run(1, "full", "2026-06-28T03:00:20Z", None).await?;
        self.run(1, "incremental", "2026-07-01T03:00:05Z", None)
            .await?;
        self.run(
            1,
            "star_lists",
            "2026-07-01T03:00:07Z",
            Some(("list_too_large", Some("Everything"))),
        )
        .await
    }
}

/// Compares an answer with its committed example. `UPDATE_EXAMPLES=1` writes the file instead.
#[expect(
    clippy::disallowed_methods,
    reason = "the switch belongs to the test run and is not process configuration"
)]
pub(crate) fn assert_example(name: &str, body: &Value) -> TestResult {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples/catalog-read")
        .join(format!("{name}.json"));
    let rendered = format!("{}\n", serde_json::to_string_pretty(body)?);
    if std::env::var("UPDATE_EXAMPLES").is_ok() {
        std::fs::write(&path, &rendered)?;
    }
    assert_eq!(
        std::fs::read_to_string(&path)?,
        rendered,
        "{name}: run the test with UPDATE_EXAMPLES=1 and review the change"
    );
    Ok(())
}
