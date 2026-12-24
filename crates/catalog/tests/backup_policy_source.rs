//! What a policy entry says about its repository, the current name and the users, and what makes the
//! catalog publish it again.

use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};

use ratatoskr_backup_contracts::{DesiredBackupPolicy, VaultBackupPolicyApplyRequested};
use ratatoskr_event_envelope::CommandEnvelope;
use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::rate_limit::{RateLimitLedger, TokenRef};
use ratatoskr_github_catalog::reads::{PageRequest, RepositoryFilter, read_repositories};
use ratatoskr_github_catalog::test_support::{TestDatabase, enter_user_repository};
use ratatoskr_github_catalog::{
    AliasKind, PublicationOutcome, WatchBaseline, apply_alias_observation,
    mark_backup_policy_dirty, publish_due_backup_policy, record_alias,
    register_repository_analysis_watch, resolve_alias, run_full_snapshot, run_incremental_scan,
    run_star_list_snapshot, set_repository_analysis_watch_enabled,
};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;
use wiremock::matchers::{body_string_contains, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod erasure_support;

use erasure_support::{Owner, TestResult, count, erase, owner, repository};

type Fallible<T> = Result<T, Box<dyn std::error::Error>>;

/// A time after every deadline that the marks of a test set.
fn far_future() -> OffsetDateTime {
    OffsetDateTime::UNIX_EPOCH + Duration::days(200 * 365)
}

async fn publish(database: &TestDatabase) -> Fallible<PublicationOutcome> {
    Ok(publish_due_backup_policy(&database.database, far_future()).await?)
}

/// The policy that was queued last.
async fn latest_policy(database: &TestDatabase) -> Fallible<DesiredBackupPolicy> {
    let payload: Value = sqlx::query_scalar(
        "select payload from github_catalog.outbox
         where subject = 'cmd.vault.backup_policy.apply_requested.v1'
         order by position desc limit 1",
    )
    .fetch_one(database.database.pool())
    .await?;
    let envelope = CommandEnvelope::from_json(payload.to_string().as_bytes())?;
    let command: VaultBackupPolicyApplyRequested = envelope.payload_as()?;
    Ok(command.policy)
}

/// The name in the entry of `repository_id`, as `owner/name`.
fn source_of(policy: &DesiredBackupPolicy, repository_id: Uuid) -> Fallible<Option<String>> {
    let reference = format!("repository:{repository_id}");
    let entry = policy
        .repositories
        .iter()
        .find(|entry| entry.repository_ref.to_wire() == reference)
        .ok_or("the entry")?;
    Ok(entry
        .source
        .as_ref()
        .map(|source| format!("{}/{}", source.owner.as_str(), source.name.as_str())))
}

/// The users in the entry of `repository_id`, in the spelling of an owner reference.
fn users_of(policy: &DesiredBackupPolicy, repository_id: Uuid) -> Fallible<Vec<String>> {
    let reference = format!("repository:{repository_id}");
    let entry = policy
        .repositories
        .iter()
        .find(|entry| entry.repository_ref.to_wire() == reference)
        .ok_or("the entry")?;
    Ok(entry
        .user_ids
        .iter()
        .map(|user| format!("user:{user}"))
        .collect())
}

async fn name(database: &TestDatabase, repository_id: Uuid, value: &str) -> TestResult {
    record_alias(
        &database.database,
        repository_id,
        AliasKind::OwnerName,
        value,
    )
    .await?;
    Ok(())
}

async fn star(database: &TestDatabase, owner: &Owner, repository_id: Uuid) -> TestResult {
    enter(database, owner, repository_id).await?;
    sqlx::query(
        "insert into github_catalog.current_star_state
             (account_id, repository_id, starred, starred_at, last_observed_at)
         values ($1, $2, true, now(), now())",
    )
    .bind(owner.account_id)
    .bind(repository_id)
    .execute(database.database.pool())
    .await?;
    Ok(())
}

async fn unstar(database: &TestDatabase, owner: &Owner, repository_id: Uuid) -> TestResult {
    sqlx::query(
        "update github_catalog.current_star_state
         set starred = false, starred_at = null, observed_unstarred_at = now()
         where account_id = $1 and repository_id = $2",
    )
    .bind(owner.account_id)
    .bind(repository_id)
    .execute(database.database.pool())
    .await?;
    Ok(())
}

async fn list(
    database: &TestDatabase,
    owner: &Owner,
    repository_id: Uuid,
    active: bool,
) -> TestResult {
    enter(database, owner, repository_id).await?;
    let list_id = Uuid::now_v7();
    sqlx::query(
        "insert into github_catalog.star_lists
             (list_id, account_id, provider_list_id, name, status, observed_removed_at)
         values ($1, $2, $3, 'list', case when $4 then 'active' else 'removed' end,
                 case when $4 then null else now() end)",
    )
    .bind(list_id)
    .bind(owner.account_id)
    .bind(list_id.to_string())
    .bind(active)
    .execute(database.database.pool())
    .await?;
    sqlx::query(
        "insert into github_catalog.star_list_memberships
             (list_id, repository_id, member, last_observed_at) values ($1, $2, true, now())",
    )
    .bind(list_id)
    .bind(repository_id)
    .execute(database.database.pool())
    .await?;
    Ok(())
}

async fn enter(database: &TestDatabase, owner: &Owner, repository_id: Uuid) -> TestResult {
    enter_user_repository(
        &database.database,
        &owner.reference,
        repository_id,
        OffsetDateTime::UNIX_EPOCH,
    )
    .await?;
    Ok(())
}

/// Whether the catalog waits to publish the policy.
async fn is_dirty(database: &TestDatabase) -> Fallible<bool> {
    Ok(sqlx::query_scalar(
        "select coalesce(
             (select dirty_generation > published_generation
              from github_catalog.backup_policy_publication_cursor), false)",
    )
    .fetch_one(database.database.pool())
    .await?)
}

/// Collects the log lines of the thread that installs it.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn lines_with(&self, text: &str) -> usize {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes)
            .lines()
            .filter(|line| line.contains(text))
            .count()
    }
}

#[tokio::test]
async fn an_entry_has_the_name_as_stored_and_a_bad_name_stops_nothing() -> TestResult {
    let database = TestDatabase::create().await?;
    let dotted = repository(&database, 970_001).await?;
    name(&database, dotted, "acme/.github").await?;
    let refused = repository(&database, 970_002).await?;
    name(&database, refused, "acme/two words").await?;
    let unnamed = repository(&database, 970_003).await?;
    mark_backup_policy_dirty(&database.database, OffsetDateTime::UNIX_EPOCH).await?;

    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let published = publish(&database).await?;
    drop(guard);

    assert_eq!(
        published,
        PublicationOutcome::Published { policy_version: 1 }
    );
    let policy = latest_policy(&database).await?;
    assert_eq!(
        source_of(&policy, dotted)?.as_deref(),
        Some("acme/.github"),
        "RepositoryFullName refuses this name, and GitHub does not"
    );
    assert_eq!(source_of(&policy, refused)?, None);
    assert_eq!(source_of(&policy, unnamed)?, None);
    assert_eq!(log.lines_with(&refused.to_string()), 1);
    assert_eq!(log.lines_with(&unnamed.to_string()), 0);
    assert_eq!(log.lines_with("two words"), 0, "the log has the id only");
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_scan_that_sees_a_new_name_replaces_the_old_one() -> TestResult {
    let database = TestDatabase::create().await?;
    let renamed = repository(&database, 970_011).await?;
    // A listing gives the name of a repository and says nothing about the name it had before.
    for (version, current) in [(1, "acme/one"), (2, "acme/two"), (3, "acme/one")] {
        apply_alias_observation(
            &database.database,
            970_011,
            AliasKind::OwnerName,
            None,
            current,
        )
        .await?;
        assert_eq!(
            publish(&database).await?,
            PublicationOutcome::Published {
                policy_version: version
            },
            "{current}"
        );
        let policy = latest_policy(&database).await?;
        assert_eq!(source_of(&policy, renamed)?.as_deref(), Some(current));
        let active: Vec<String> = sqlx::query_scalar(
            "select alias_value from github_catalog.repository_aliases where status = 'active'",
        )
        .fetch_all(database.database.pool())
        .await?;
        assert_eq!(active, [current]);
    }
    let former = resolve_alias(&database.database, AliasKind::OwnerName, "acme/two").await?;
    assert_eq!(former, Some(renamed), "the old name still leads here");

    // The same name again is no change.
    name(&database, renamed, "acme/one").await?;
    assert!(!is_dirty(&database).await?);
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn an_entry_names_the_users_who_see_the_repository() -> TestResult {
    let database = TestDatabase::create().await?;
    let shared = repository(&database, 970_021).await?;
    let nobody = repository(&database, 970_022).await?;
    let mut owners = Vec::new();
    for _ in 0..5 {
        owners.push(owner(&database).await?);
    }
    let [starred, tracked, listed, former, everything] = owners.as_slice() else {
        return Err("five users".into());
    };
    let watch = |user: &Owner| {
        register_repository_analysis_watch(
            &database.database,
            user.tenant,
            shared,
            WatchBaseline::Unevaluated,
        )
    };
    // The last user holds it in every way, and is still named once.
    star(&database, everything, shared).await?;
    list(&database, everything, shared, true).await?;
    watch(everything).await?;
    star(&database, starred, shared).await?;
    watch(tracked).await?;
    list(&database, listed, shared, true).await?;
    // This one let it go: an ended star, a paused watch and a list that GitHub no longer has.
    star(&database, former, shared).await?;
    unstar(&database, former, shared).await?;
    let paused = watch(former).await?;
    set_repository_analysis_watch_enabled(&database.database, paused.watch_id, false).await?;
    list(&database, former, shared, false).await?;
    mark_backup_policy_dirty(&database.database, OffsetDateTime::UNIX_EPOCH).await?;
    publish(&database).await?;

    let policy = latest_policy(&database).await?;
    let mut visible = Vec::new();
    for user in &owners {
        let page = PageRequest {
            limit: 10,
            after: None,
        };
        let filter = RepositoryFilter::default();
        let seen = read_repositories(&database.database, &user.reference, filter, page).await?;
        if !seen.items.is_empty() {
            visible.push(user.reference.clone());
        }
    }
    visible.sort();
    assert_eq!(visible.len(), 4);
    assert_eq!(
        users_of(&policy, shared)?,
        visible,
        "the policy and the read routes agree"
    );
    assert_eq!(users_of(&policy, nobody)?, Vec::<String>::new());
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn a_change_of_the_users_is_published_and_a_return_is_published_too() -> TestResult {
    let database = TestDatabase::create().await?;
    let repository_id = repository(&database, 970_031).await?;
    let user = owner(&database).await?;
    let watch = register_repository_analysis_watch(
        &database.database,
        user.tenant,
        repository_id,
        WatchBaseline::Unevaluated,
    )
    .await?;
    let mut versions = Vec::new();
    for enabled in [true, false, true, true] {
        set_repository_analysis_watch_enabled(&database.database, watch.watch_id, enabled).await?;
        versions.push(publish(&database).await?);
        let users = users_of(&latest_policy(&database).await?, repository_id)?;
        assert_eq!(users.len(), usize::from(enabled));
    }
    assert_eq!(
        versions,
        [
            PublicationOutcome::Published { policy_version: 1 },
            PublicationOutcome::Published { policy_version: 2 },
            // The desired state is the first one again, and Vault still has the second.
            PublicationOutcome::Published { policy_version: 3 },
            PublicationOutcome::Unchanged,
        ]
    );
    database.cleanup().await?;
    Ok(())
}

/// A server that serves `stars` as the listing of the user and `lists` as the star lists.
async fn github(stars: Value, lists: Value) -> MockServer {
    let server = MockServer::start().await;
    for (page, body) in [("1", stars), ("2", json!([]))] {
        Mock::given(method("GET"))
            .and(path("/user/starred"))
            .and(query_param("page", page))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    // The enumeration ends with an empty page.
    for (after, edges) in [(r#""after":null"#, lists), (r#""after":"MQ""#, json!([]))] {
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_string_contains(after))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": {
                "viewer": { "lists": {
                    "pageInfo": { "hasNextPage": true, "endCursor": "MQ" }, "edges": edges } },
                "rateLimit": {
                    "cost": 1, "remaining": 4998, "resetAt": "2026-08-25T22:00:00Z" },
            }})))
            .mount(&server)
            .await;
    }
    server
}

fn listed(id: i64, starred_at: &str) -> Value {
    json!({ "starred_at": starred_at, "repo": {
        "id": id, "full_name": format!("acme/widget-{id}"), "description": null,
        "language": null, "stargazers_count": 1, "topics": [], "default_branch": "main",
        "pushed_at": null,
    }})
}

#[tokio::test]
async fn every_scan_that_ends_leads_to_a_publication_and_an_equal_one_to_no_version() -> TestResult
{
    let database = TestDatabase::create().await?;
    let user = owner(&database).await?;
    let ledger = RateLimitLedger::new();
    let token = TokenRef::from_label("policy");
    let first = json!([listed(1, "2026-01-01T00:00:00Z")]);
    let both = json!([
        listed(2, "2026-01-02T00:00:00Z"),
        listed(1, "2026-01-01T00:00:00Z")
    ]);
    let in_a_list = json!([{ "node": { "id": "L1", "name": "tools", "items": {
        "pageInfo": { "hasNextPage": false },
        "edges": [{ "node": { "__typename": "Repository", "databaseId": 2,
                              "nameWithOwner": "acme/widget-2" } }],
    }}}]);

    let server = github(first, json!([])).await;
    let gateway = ReqwestGithubApi::for_base_url(&server.uri())?;
    let catalog = &database.database;
    run_full_snapshot(catalog, &gateway, &ledger, &token, user.account_id).await?;
    assert_eq!(
        publish(&database).await?,
        PublicationOutcome::Published { policy_version: 1 }
    );

    let server = github(both, in_a_list).await;
    let gateway = ReqwestGithubApi::for_base_url(&server.uri())?;
    run_incremental_scan(catalog, &gateway, &ledger, &token, user.account_id).await?;
    assert_eq!(
        publish(&database).await?,
        PublicationOutcome::Published { policy_version: 2 }
    );
    assert_eq!(latest_policy(&database).await?.repositories.len(), 2);

    // Both ends mark the policy. The user has each repository already, so nothing is published.
    run_star_list_snapshot(catalog, &gateway, &ledger, &token, user.account_id).await?;
    assert!(is_dirty(&database).await?);
    assert_eq!(publish(&database).await?, PublicationOutcome::Unchanged);
    run_full_snapshot(catalog, &gateway, &ledger, &token, user.account_id).await?;
    assert!(is_dirty(&database).await?);
    assert_eq!(publish(&database).await?, PublicationOutcome::Unchanged);
    let commands = count(
        &database,
        "select count(*) from github_catalog.outbox where subject like 'cmd.vault.%'",
    )
    .await?;
    assert_eq!(commands, 2);
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn only_the_newest_documents_and_the_applied_one_stay() -> TestResult {
    let database = TestDatabase::create().await?;
    let repository_id = repository(&database, 970_035).await?;
    // Vault took version 2, and refused a later one while it still had version 2.
    sqlx::query(
        "insert into github_catalog.backup_policy_feedback
             (message_id, acknowledged_policy_version, outcome, last_applied_policy_version)
         values (gen_random_uuid(), 2, 'accepted', 1), (gen_random_uuid(), 3, 'rejected', 2)",
    )
    .execute(database.database.pool())
    .await?;
    for version in 1..=24_u64 {
        name(&database, repository_id, &format!("acme/name-{version}")).await?;
        assert_eq!(
            publish(&database).await?,
            PublicationOutcome::Published {
                policy_version: version
            }
        );
    }
    let without: Vec<i64> = sqlx::query_scalar(
        "select policy_version from github_catalog.backup_policy_publications
         where document is null order by policy_version",
    )
    .fetch_all(database.database.pool())
    .await?;
    assert_eq!(without, [1, 3, 4]);
    let versions = count(
        &database,
        "select count(*) from github_catalog.backup_policy_publications",
    )
    .await?;
    assert_eq!(versions, 24);
    database.cleanup().await?;
    Ok(())
}

/// Where a user id can be in the publication of the policy.
async fn places_with(database: &TestDatabase, user: &Owner) -> Fallible<i64> {
    Ok(sqlx::query_scalar(
        "select (select count(*) from github_catalog.backup_policy_publications publication
                 where publication::text like '%' || $1 || '%')
              + (select count(*) from github_catalog.backup_policy_publication_cursor cursor
                 where cursor::text like '%' || $1 || '%')
              + (select count(*) from github_catalog.outbox message
                 where message::text like '%' || $1 || '%')",
    )
    .bind(user.tenant.user_id().to_string())
    .fetch_one(database.database.pool())
    .await?)
}

#[tokio::test]
async fn erasure_removes_the_user_from_every_stored_policy_and_from_the_next() -> TestResult {
    let database = TestDatabase::create().await?;
    let repository_id = repository(&database, 970_041).await?;
    let kept = owner(&database).await?;
    let erased = owner(&database).await?;
    star(&database, &kept, repository_id).await?;
    mark_backup_policy_dirty(&database.database, OffsetDateTime::UNIX_EPOCH).await?;
    publish(&database).await?;
    star(&database, &erased, repository_id).await?;
    mark_backup_policy_dirty(&database.database, OffsetDateTime::UNIX_EPOCH).await?;
    publish(&database).await?;
    assert!(places_with(&database, &erased).await? > 0);

    erase(&database, &erased).await?;

    assert_eq!(places_with(&database, &erased).await?, 0);
    let versions: Vec<(i64, i32)> = sqlx::query_as(
        "select policy_version,
                jsonb_array_length(document #> '{repositories,0,user_ids}')
         from github_catalog.backup_policy_publications order by policy_version",
    )
    .fetch_all(database.database.pool())
    .await?;
    assert_eq!(
        versions,
        [(1, 1), (2, 1)],
        "each version stays, and names the other user"
    );
    let waiting = count(&database, "select count(*) from github_catalog.outbox").await?;
    assert_eq!(waiting, 1, "the command that never named the user stays");
    assert_eq!(
        publish(&database).await?,
        PublicationOutcome::Published { policy_version: 3 }
    );
    let users = users_of(&latest_policy(&database).await?, repository_id)?;
    assert_eq!(users, [kept.reference]);
    database.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn erasure_waits_for_a_publication_that_still_names_the_user() -> TestResult {
    let database = TestDatabase::create().await?;
    let user = owner(&database).await?;
    mark_backup_policy_dirty(&database.database, OffsetDateTime::UNIX_EPOCH).await?;
    // A publication holds the cursor and has read the user. It commits after the erasure began.
    let mut publication = database.database.pool().begin().await?;
    sqlx::query("select 1 from github_catalog.backup_policy_publication_cursor for update")
        .execute(&mut *publication)
        .await?;
    let document = json!({ "repositories": [{ "user_ids": [user.tenant.user_id()] }] });
    sqlx::query(
        "insert into github_catalog.backup_policy_publications
             (policy_version, fingerprint, document) values (1, 'late', $1)",
    )
    .bind(&document)
    .execute(&mut *publication)
    .await?;
    sqlx::query(
        "insert into github_catalog.outbox (message_id, subject, payload)
         values ($1, 'cmd.vault.backup_policy.apply_requested.v1', $2)",
    )
    .bind(Uuid::now_v7())
    .bind(json!({ "payload": { "policy": document } }))
    .execute(&mut *publication)
    .await?;
    let commit = async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_stat_activity
                 where datname = current_database() and wait_event_type = 'Lock')",
            )
            .fetch_one(&mut *publication)
            .await?;
            if waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        publication.commit().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let bounded = tokio::time::timeout(std::time::Duration::from_secs(20), commit);
    let (erased, committed) = tokio::join!(erase(&database, &user), bounded);
    committed??;
    erased?;
    assert_eq!(places_with(&database, &user).await?, 0);
    database.cleanup().await?;
    Ok(())
}

/// The largest message that the deployed broker takes: `max_payload` of 8 MiB, less the 1 KiB that
/// the relay keeps free.
const BROKER_LIMIT: i64 = 8 * 1024 * 1024 - 1024;

#[tokio::test]
async fn a_policy_of_five_thousand_repositories_fits_the_broker() -> TestResult {
    let database = TestDatabase::create().await?;
    let pool = database.database.pool();
    sqlx::raw_sql(
        "insert into github_catalog.repositories (repository_id, provider_repository_id, mode)
         select gen_random_uuid(), number, 'auto' from generate_series(1, 5000) as number;
         insert into github_catalog.repository_aliases
             (alias_id, repository_id, alias_kind, alias_value)
         select gen_random_uuid(), repository_id, 'owner_name',
                rpad('owner-' || provider_repository_id, 39, 'o') || '/'
                || rpad('name-' || provider_repository_id, 100, 'n')
         from github_catalog.repositories;",
    )
    .execute(pool)
    .await?;
    let mut sizes = Vec::new();
    for users in [1, 10] {
        while count(
            &database,
            "select count(*) from github_catalog.github_accounts",
        )
        .await?
            < users
        {
            let user = owner(&database).await?;
            sqlx::query(
                "insert into github_catalog.current_star_state
                     (account_id, repository_id, starred, starred_at, last_observed_at)
                 select $1, repository_id, true, now(), now() from github_catalog.repositories",
            )
            .bind(user.account_id)
            .execute(pool)
            .await?;
            sqlx::query(
                "insert into github_catalog.user_repositories (owner_ref, repository_id, added_at)
                 select $1, repository_id, now() from github_catalog.repositories",
            )
            .bind(&user.reference)
            .execute(pool)
            .await?;
        }
        mark_backup_policy_dirty(&database.database, OffsetDateTime::UNIX_EPOCH).await?;
        assert!(matches!(
            publish(&database).await?,
            PublicationOutcome::Published { .. }
        ));
        let payload: Value = sqlx::query_scalar(
            "select payload from github_catalog.outbox order by position desc limit 1",
        )
        .fetch_one(pool)
        .await?;
        let size = i64::try_from(serde_json::to_vec(&payload)?.len())?;
        sizes.push(size);
    }
    let [one_user, ten_users] = sizes[..] else {
        return Err("two sizes".into());
    };
    assert!(ten_users < BROKER_LIMIT, "{sizes:?}");
    // The numbers of the specification: 1.7 MB, and 0.2 MB for each further user.
    assert!(one_user < 1_750_000, "{sizes:?}");
    assert!(ten_users - one_user <= 9 * 200_000, "{sizes:?}");
    database.cleanup().await?;
    Ok(())
}
