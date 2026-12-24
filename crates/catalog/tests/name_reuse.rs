//! A GitHub name that moves from one repository to another. The newest answer of GitHub decides.

use ratatoskr_backup_contracts::VaultBackupPolicyApplyRequested;
use ratatoskr_event_envelope::CommandEnvelope;
use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::rate_limit::{RateLimitLedger, TokenRef};
use ratatoskr_github_catalog::test_support::TestDatabase;
use ratatoskr_github_catalog::{
    AliasKind, PublicationOutcome, apply_alias_observation, publish_due_backup_policy,
    resolve_alias, run_full_snapshot,
};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

mod erasure_support;

use erasure_support::{Owner, TestResult, owner, repository};

/// The live `owner/name` of each repository, by the id of the provider.
async fn live_names(
    database: &TestDatabase,
) -> Result<Vec<(i64, Option<String>)>, Box<dyn std::error::Error>> {
    Ok(sqlx::query_as(
        "select repository.provider_repository_id, alias.alias_value
         from github_catalog.repositories repository
         left join github_catalog.repository_aliases alias
             on alias.repository_id = repository.repository_id
            and alias.alias_kind = 'owner_name' and alias.status = 'active'
         order by repository.provider_repository_id",
    )
    .fetch_all(database.database.pool())
    .await?)
}

/// Runs one full snapshot over a listing with these repositories, in this order.
async fn scan(database: &TestDatabase, user: &Owner, listing: &[(i64, &str)]) -> TestResult {
    let server = MockServer::start().await;
    let stars: Vec<Value> = listing
        .iter()
        .map(|(id, full_name)| {
            json!({ "starred_at": "2026-01-01T00:00:00Z", "repo": {
                "id": id, "full_name": full_name, "description": null, "language": null,
                "stargazers_count": 1, "topics": [], "default_branch": "main",
                "pushed_at": null,
            }})
        })
        .collect();
    for (page, body) in [("1", json!(stars)), ("2", json!([]))] {
        Mock::given(method("GET"))
            .and(path("/user/starred"))
            .and(query_param("page", page))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    run_full_snapshot(
        &database.database,
        &ReqwestGithubApi::for_base_url(&server.uri())?,
        &RateLimitLedger::new(),
        &TokenRef::from_label("name-reuse"),
        user.account_id,
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn a_scan_follows_a_name_to_its_new_repository_in_any_order() -> TestResult {
    let listings: [&[(i64, &str)]; 3] = [
        // The repository that lost the name comes first, and then the one that has it.
        &[(1, "acme/moved"), (2, "acme/one")],
        &[(2, "acme/one"), (1, "acme/moved")],
        // Two repositories swap their names.
        &[(1, "acme/two"), (2, "acme/one")],
    ];
    for listing in listings {
        let database = TestDatabase::create().await?;
        let user = owner(&database).await?;
        scan(&database, &user, &[(1, "acme/one"), (2, "acme/two")]).await?;
        scan(&database, &user, listing).await?;
        let mut expected: Vec<(i64, Option<String>)> = listing
            .iter()
            .map(|(id, name)| (*id, Some((*name).to_owned())))
            .collect();
        expected.sort();
        assert_eq!(live_names(&database).await?, expected, "{listing:?}");
        database.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_repository_that_lost_its_name_stays_in_the_policy_without_a_source() -> TestResult {
    // GitHub ignores the case of a name, so the last one is the same name too.
    for taken in ["acme/one", "Acme/One"] {
        let database = TestDatabase::create().await?;
        let former = repository(&database, 1).await?;
        let current = repository(&database, 2).await?;
        let catalog = &database.database;
        let far_future = OffsetDateTime::UNIX_EPOCH + Duration::days(200 * 365);
        apply_alias_observation(catalog, 1, AliasKind::OwnerName, None, "acme/one").await?;
        publish_due_backup_policy(catalog, far_future).await?;

        apply_alias_observation(catalog, 2, AliasKind::OwnerName, None, taken).await?;

        assert_eq!(
            live_names(&database).await?,
            [(1, None), (2, Some(taken.to_owned()))]
        );
        assert_eq!(
            resolve_alias(catalog, AliasKind::OwnerName, taken).await?,
            Some(current)
        );
        assert_eq!(
            publish_due_backup_policy(catalog, far_future).await?,
            PublicationOutcome::Published { policy_version: 2 }
        );
        let payload: Value = sqlx::query_scalar(
            "select payload from github_catalog.outbox order by position desc limit 1",
        )
        .fetch_one(catalog.pool())
        .await?;
        let command: VaultBackupPolicyApplyRequested =
            CommandEnvelope::from_json(payload.to_string().as_bytes())?.payload_as()?;
        let mut sources: Vec<(String, bool)> = command
            .policy
            .repositories
            .iter()
            .map(|entry| (entry.repository_ref.to_wire(), entry.source.is_some()))
            .collect();
        sources.sort();
        let mut expected = [
            (format!("repository:{former}"), false),
            (format!("repository:{current}"), true),
        ];
        expected.sort();
        assert_eq!(sources, expected);
        database.cleanup().await?;
    }
    Ok(())
}
