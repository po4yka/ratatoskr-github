//! What a user may read about their own catalog.
//!
//! Every read starts from the owner. A repository is visible to a user only while the user stars
//! it, tracks it or has it in a star list. A value that the catalog does not have is `null`.

use ratatoskr_identifiers::WireTimestamp;
use serde::Serialize;
use sqlx::Row as _;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::database::{Database, PersistenceError};

/// The one query for a repository of the user `$1`, completed by the condition of the caller. Every
/// joined row is found by a key, so the cost follows the number of entries that are read.
macro_rules! repository_query {
    ($condition:literal) => {
        concat!(
            "select entry.repository_id as id, entry.added_at, repository.provider_repository_id,
                    name.alias_value as full_name, profile.description, profile.language,
                    profile.stargazers_count, profile.forks_count, profile.pushed_at,
                    profile.fetched_at, coalesce(star.starred, false) as starred, star.starred_at,
                    coalesce(watch.enabled, false) as tracked, held.lists,
                    analysis.status as analysis_status,
                    analysis.failure_code as analysis_failure_code,
                    analysis.created_at as analysis_requested_at,
                    analysis.terminal_at as analysis_finished_at
             from github_catalog.user_repositories entry
             join github_catalog.repositories repository
                 on repository.repository_id = entry.repository_id
             left join github_catalog.repository_profiles profile
                 on profile.repository_id = entry.repository_id
             left join github_catalog.github_accounts account
                 on account.owner_ref = entry.owner_ref
             left join github_catalog.current_star_state star
                 on star.account_id = account.account_id
                and star.repository_id = entry.repository_id
             left join github_catalog.repository_watches watch
                 on watch.owner_ref = entry.owner_ref
                and watch.repository_id = entry.repository_id
             left join lateral (
                 select alias.alias_value from github_catalog.repository_aliases alias
                 where alias.repository_id = entry.repository_id
                   and alias.alias_kind = 'owner_name'
                 order by (alias.status = 'active') desc, alias.created_at desc limit 1) name
                 on true
             cross join lateral (
                 select coalesce(jsonb_agg(jsonb_build_object('id', list.list_id, 'name', list.name)
                                           order by list.name, list.list_id), '[]'::jsonb) as lists
                 from github_catalog.star_list_memberships member
                 join github_catalog.star_lists list on list.list_id = member.list_id
                 where member.repository_id = entry.repository_id and member.member
                   and list.account_id = account.account_id and list.status = 'active') held
             left join lateral (
                 select request.status, request.failure_code, request.created_at,
                        request.terminal_at
                 from github_catalog.repository_analysis_requests request
                 where request.owner_ref = entry.owner_ref
                   and request.repository_id = entry.repository_id
                 order by request.created_at desc, request.request_id desc limit 1) analysis
                 on true
             where entry.owner_ref = $1
               and (star.starred or watch.enabled or held.lists <> '[]'::jsonb) ",
            $condition
        )
    };
}

/// One page of a listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Page<T> {
    /// The entries, newest first.
    pub items: Vec<T>,
    /// The position after the last entry, or `null` when nothing follows.
    pub next_cursor: Option<String>,
}

/// Which page of a listing to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageRequest {
    /// The most entries that the page holds.
    pub limit: u8,
    /// The position to continue from.
    pub after: Option<Cursor>,
}

/// A position in a listing: the time and the id of the last entry that was shown.
///
/// The text form is 16 hexadecimal digits of the time in microseconds and 32 of the id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    at: OffsetDateTime,
    id: Uuid,
}

impl Cursor {
    /// Reads the text form, and refuses anything that this service did not write.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let hexadecimal = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        if value.len() != 48 || !value.bytes().all(hexadecimal) {
            return None;
        }
        let (micros, id) = value.split_at_checked(16)?;
        let micros = i64::from_str_radix(micros, 16).ok()?;
        Some(Self {
            at: OffsetDateTime::from_unix_timestamp_nanos(i128::from(micros) * 1000).ok()?,
            id: Uuid::try_parse(id).ok()?,
        })
    }

    fn render(self) -> String {
        // The catalog holds no time before 1970, and PostgreSQL keeps microseconds.
        let micros = (self.at.unix_timestamp_nanos() / 1000).max(0);
        format!("{micros:016x}{}", self.id.simple())
    }
}

/// How the user holds a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    /// The user stars it.
    Starred,
    /// The user tracks it: an enabled watch asks for its analysis.
    Tracked,
}

impl Relation {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Starred => "starred",
            Self::Tracked => "tracked",
        }
    }
}

/// Which repositories of the user to read. Both conditions hold when both are given.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepositoryFilter {
    /// Only the repositories that the user holds in this way.
    pub relation: Option<Relation>,
    /// Only the repositories in this star list.
    pub list_id: Option<Uuid>,
}

/// One repository, as its user sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepositoryView {
    /// The id of the repository in the catalog.
    pub id: Uuid,
    /// The identity with which the facts of this service name the repository for Knowledge.
    pub source_id: String,
    /// The numeric id at GitHub.
    pub github_repository_numeric_id: i64,
    /// `owner/name`, as last observed.
    pub full_name: Option<String>,
    /// The description, as plain text of the provider.
    pub description: Option<String>,
    /// The primary language.
    pub language: Option<String>,
    /// The number of stars at the last fetch.
    pub stars: Option<i64>,
    /// The number of forks at the last fetch.
    pub forks: Option<i64>,
    /// Whether the user stars it.
    pub starred: bool,
    /// When the user starred it.
    pub starred_at: Option<WireTimestamp>,
    /// Whether the user tracks it.
    pub tracked: bool,
    /// The star lists of the user that hold it, by name.
    pub lists: Vec<ListReference>,
    /// When it entered the catalog of the user. The listing is in this order.
    pub added_at: WireTimestamp,
    /// The last push that GitHub reported.
    pub pushed_at: Option<WireTimestamp>,
    /// When the facts above were last fetched from GitHub.
    pub fetched_at: Option<WireTimestamp>,
    /// The newest analysis request of the user, or `null` when there was none.
    pub analysis: Option<AnalysisView>,
}

/// The name of a star list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct ListReference {
    /// The id of the list in the catalog.
    pub id: Uuid,
    /// The name, as plain text of the provider.
    pub name: String,
}

/// The state of an analysis request. It carries no id of a request or of a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AnalysisView {
    /// `queued`, `pending`, `completed` or `failed`.
    pub status: String,
    /// Why it failed.
    pub failure_code: Option<String>,
    /// When the request was made.
    pub requested_at: WireTimestamp,
    /// When it completed or failed.
    pub finished_at: Option<WireTimestamp>,
}

/// One star list of the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListView {
    /// The id of the list in the catalog.
    pub id: Uuid,
    /// The name, as plain text of the provider.
    pub name: String,
    /// How many repositories it holds.
    pub repository_count: i64,
    /// When the catalog first saw the list. GitHub gives no time of creation.
    pub first_observed_at: WireTimestamp,
}

/// The connected GitHub account of the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountView {
    /// The value that a star action takes as `account_ref`. `None` unless the account is connected.
    pub account_ref: Option<String>,
    /// The login at GitHub.
    pub login: Option<String>,
    /// `connected`, `reauthorization_required` or `revoked`.
    pub status: String,
    /// The permissions that the token does not have.
    pub missing_permissions: Vec<String>,
    /// The permissions that GitHub does not report and that no write has proved yet.
    pub unverified_permissions: Vec<String>,
    /// The last run of each synchronization.
    pub syncs: SyncsView,
}

/// The last run of each synchronization that has ended, or `null` when none has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncsView {
    /// The complete listing of the stars.
    pub full: Option<SyncView>,
    /// The listing of new stars.
    pub incremental: Option<SyncView>,
    /// The star lists.
    pub star_lists: Option<SyncView>,
}

/// How a synchronization last ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncView {
    /// `completed`, `failed` or `cancelled`.
    pub status: String,
    /// When the last run ended.
    pub ended_at: WireTimestamp,
    /// When a run last completed. The catalog is as old as this.
    pub last_completed_at: Option<WireTimestamp>,
    /// Why the last run failed.
    pub failure_code: Option<String>,
    /// The star list that made the last run fail.
    pub failed_list_name: Option<String>,
    /// What the last run did not bring up to date.
    pub left_out: Vec<&'static str>,
}

/// Reads one page of the repositories of a user, the latest addition first.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the read fails.
pub async fn read_repositories(
    database: &Database,
    owner_ref: &str,
    filter: RepositoryFilter,
    page: PageRequest,
) -> Result<Page<RepositoryView>, PersistenceError> {
    let rows = sqlx::query(repository_query!(
        "and (entry.added_at, entry.repository_id)
                 < (coalesce($2, 'infinity'::timestamptz),
                    coalesce($3, 'ffffffff-ffff-ffff-ffff-ffffffffffff'::uuid))
           and ($4::text is null or ($4 = 'starred' and star.starred)
                or ($4 = 'tracked' and watch.enabled))
           and ($5::uuid is null or exists (
                select 1 from github_catalog.star_list_memberships member
                where member.list_id = $5 and member.repository_id = entry.repository_id
                  and member.member))
         order by entry.added_at desc, entry.repository_id desc
         limit $6"
    ))
    .bind(owner_ref)
    .bind(page.after.map(|cursor| cursor.at))
    .bind(page.after.map(|cursor| cursor.id))
    .bind(filter.relation.map(Relation::as_str))
    .bind(filter.list_id)
    .bind(i64::from(page.limit) + 1)
    .fetch_all(database.pool())
    .await
    .map_err(PersistenceError::Query)?;
    page_of(&rows, page.limit, "added_at", repository_view).map_err(PersistenceError::Query)
}

/// Reads one repository of a user. A repository that the user does not hold is `None`.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the read fails.
pub async fn read_repository(
    database: &Database,
    owner_ref: &str,
    repository_id: Uuid,
) -> Result<Option<RepositoryView>, PersistenceError> {
    sqlx::query(repository_query!("and entry.repository_id = $2"))
        .bind(owner_ref)
        .bind(repository_id)
        .fetch_optional(database.pool())
        .await
        .and_then(|row| row.as_ref().map(repository_view).transpose())
        .map_err(PersistenceError::Query)
}

/// Whether the user has this star list now.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the read fails.
pub async fn active_list_exists(
    database: &Database,
    owner_ref: &str,
    list_id: Uuid,
) -> Result<bool, PersistenceError> {
    sqlx::query_scalar(
        "select exists (
             select 1 from github_catalog.star_lists list
             join github_catalog.github_accounts account on account.account_id = list.account_id
             where list.list_id = $2 and list.status = 'active' and account.owner_ref = $1)",
    )
    .bind(owner_ref)
    .bind(list_id)
    .fetch_one(database.pool())
    .await
    .map_err(PersistenceError::Query)
}

/// Reads one page of the star lists of a user, the latest one first.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the read fails.
pub async fn read_lists(
    database: &Database,
    owner_ref: &str,
    page: PageRequest,
) -> Result<Page<ListView>, PersistenceError> {
    let rows = sqlx::query(
        "select list.list_id as id, list.name, list.created_at,
                (select count(*) from github_catalog.star_list_memberships member
                 where member.list_id = list.list_id and member.member) as repository_count
         from github_catalog.star_lists list
         where list.account_id = (select account_id from github_catalog.github_accounts
                                  where owner_ref = $1)
           and list.status = 'active'
           and (list.created_at, list.list_id)
                 < (coalesce($2, 'infinity'::timestamptz),
                    coalesce($3, 'ffffffff-ffff-ffff-ffff-ffffffffffff'::uuid))
         order by list.created_at desc, list.list_id desc
         limit $4",
    )
    .bind(owner_ref)
    .bind(page.after.map(|cursor| cursor.at))
    .bind(page.after.map(|cursor| cursor.id))
    .bind(i64::from(page.limit) + 1)
    .fetch_all(database.pool())
    .await
    .map_err(PersistenceError::Query)?;
    page_of(&rows, page.limit, "created_at", |row| {
        Ok(ListView {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            repository_count: row.try_get("repository_count")?,
            first_observed_at: wire(row.try_get("created_at")?)?,
        })
    })
    .map_err(PersistenceError::Query)
}

/// Reads the account of a user and how its synchronizations last ended.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the read fails.
pub async fn read_account(
    database: &Database,
    owner_ref: &str,
) -> Result<Option<AccountView>, PersistenceError> {
    let account = sqlx::query(
        "select account_id, provider_login, status, missing_permissions, unverified_permissions
         from github_catalog.github_accounts where owner_ref = $1",
    )
    .bind(owner_ref)
    .fetch_optional(database.pool())
    .await
    .map_err(PersistenceError::Query)?;
    let Some(account) = account else {
        return Ok(None);
    };
    let syncs = read_syncs(
        database,
        account
            .try_get("account_id")
            .map_err(PersistenceError::Query)?,
    )
    .await?;
    account_view(&account, syncs)
        .map(Some)
        .map_err(PersistenceError::Query)
}

fn account_view(row: &PgRow, syncs: SyncsView) -> Result<AccountView, sqlx::Error> {
    let account_id: Uuid = row.try_get("account_id")?;
    let status: String = row.try_get("status")?;
    Ok(AccountView {
        account_ref: (status == "connected").then(|| format!("github-account:{account_id}")),
        login: row.try_get("provider_login")?,
        status,
        missing_permissions: row.try_get("missing_permissions")?,
        unverified_permissions: row.try_get("unverified_permissions")?,
        syncs,
    })
}

async fn read_syncs(database: &Database, account_id: Uuid) -> Result<SyncsView, PersistenceError> {
    let runs = sqlx::query(
        "select last.mode, last.status, last.finished_at, last.failure_code,
                last.failed_list_name,
                (select done.finished_at from github_catalog.sync_runs done
                 where done.account_id = $1 and done.mode = kind.mode
                   and done.finished_at is not null and done.status = 'completed'
                 order by done.finished_at desc limit 1) as last_completed_at
         from (values ('full'), ('incremental'), ('star_lists')) as kind (mode)
         cross join lateral (
             select run.mode, run.status, run.finished_at, run.failure_code, run.failed_list_name
             from github_catalog.sync_runs run
             where run.account_id = $1 and run.mode = kind.mode and run.finished_at is not null
             order by run.finished_at desc limit 1) last",
    )
    .bind(account_id)
    .fetch_all(database.pool())
    .await
    .map_err(PersistenceError::Query)?;
    let mut syncs = SyncsView {
        full: None,
        incremental: None,
        star_lists: None,
    };
    for row in &runs {
        let mode: String = row.try_get("mode").map_err(PersistenceError::Query)?;
        let view = Some(sync_view(&mode, row).map_err(PersistenceError::Query)?);
        match mode.as_str() {
            "full" => syncs.full = view,
            "incremental" => syncs.incremental = view,
            _ => syncs.star_lists = view,
        }
    }
    Ok(syncs)
}

fn sync_view(mode: &str, row: &PgRow) -> Result<SyncView, sqlx::Error> {
    let status: String = row.try_get("status")?;
    Ok(SyncView {
        left_out: left_out(mode, status == "completed"),
        status,
        ended_at: wire(row.try_get("finished_at")?)?,
        last_completed_at: optional_wire(row.try_get("last_completed_at")?)?,
        failure_code: row.try_get("failure_code")?,
        failed_list_name: row.try_get("failed_list_name")?,
    })
}

/// What a run does not bring up to date. Only a complete full run proves that a star is gone, and
/// a run of the lists does not see a list without repositories.
fn left_out(mode: &str, completed: bool) -> Vec<&'static str> {
    match (mode, completed) {
        ("full", true) => vec![],
        ("incremental", true) => vec!["removed_stars"],
        ("full" | "incremental", false) => vec!["stars", "removed_stars"],
        (_, true) => vec!["empty_star_lists"],
        (_, false) => vec!["star_lists"],
    }
}

/// Turns the rows of a page into its answer. The query asked for one row more than the page holds;
/// that row only says that another page follows.
fn page_of<T>(
    rows: &[PgRow],
    limit: u8,
    time_column: &str,
    view: impl Fn(&PgRow) -> Result<T, sqlx::Error>,
) -> Result<Page<T>, sqlx::Error> {
    let shown = rows.get(..usize::from(limit)).unwrap_or(rows);
    let next_cursor = match shown.last() {
        Some(last) if rows.len() > shown.len() => Some(
            Cursor {
                at: last.try_get(time_column)?,
                id: last.try_get("id")?,
            }
            .render(),
        ),
        _ => None,
    };
    Ok(Page {
        items: shown.iter().map(view).collect::<Result<_, _>>()?,
        next_cursor,
    })
}

fn repository_view(row: &PgRow) -> Result<RepositoryView, sqlx::Error> {
    let id: Uuid = row.try_get("id")?;
    let sqlx::types::Json(lists) = row.try_get("lists")?;
    let analysis = match row.try_get::<Option<String>, _>("analysis_status")? {
        Some(status) => Some(AnalysisView {
            status,
            failure_code: row.try_get("analysis_failure_code")?,
            requested_at: wire(row.try_get("analysis_requested_at")?)?,
            finished_at: optional_wire(row.try_get("analysis_finished_at")?)?,
        }),
        None => None,
    };
    Ok(RepositoryView {
        id,
        source_id: id.to_string(),
        github_repository_numeric_id: row.try_get("provider_repository_id")?,
        full_name: row.try_get("full_name")?,
        description: row.try_get("description")?,
        language: row.try_get("language")?,
        stars: row.try_get("stargazers_count")?,
        forks: row.try_get("forks_count")?,
        starred: row.try_get("starred")?,
        starred_at: optional_wire(row.try_get("starred_at")?)?,
        tracked: row.try_get("tracked")?,
        lists,
        added_at: wire(row.try_get("added_at")?)?,
        pushed_at: optional_wire(row.try_get("pushed_at")?)?,
        fetched_at: optional_wire(row.try_get("fetched_at")?)?,
        analysis,
    })
}

fn optional_wire(at: Option<OffsetDateTime>) -> Result<Option<WireTimestamp>, sqlx::Error> {
    at.map(wire).transpose()
}

/// Writes a stored time in the one form that the contracts allow.
fn wire(at: OffsetDateTime) -> Result<WireTimestamp, sqlx::Error> {
    let text = at
        .to_offset(time::UtcOffset::UTC)
        .format(&Rfc3339)
        .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
    WireTimestamp::parse(&text).map_err(|error| sqlx::Error::Decode(Box::new(error)))
}

#[cfg(test)]
mod tests {
    use super::{Cursor, wire};
    use time::OffsetDateTime;
    use uuid::Uuid;

    #[test]
    fn a_cursor_reads_back_what_it_wrote() {
        let cursor = Cursor {
            at: OffsetDateTime::from_unix_timestamp_nanos(1_790_000_000_123_456_000)
                .expect("a time in range"),
            id: Uuid::from_u128(7),
        };
        assert_eq!(Cursor::parse(&cursor.render()), Some(cursor));
    }

    #[test]
    fn a_time_has_the_canonical_wire_form() {
        let at = |nanos| {
            wire(OffsetDateTime::from_unix_timestamp_nanos(nanos).expect("a time in range"))
                .expect("a canonical time")
                .to_wire()
        };
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(120_000_000), "1970-01-01T00:00:00.12Z");
    }
}
