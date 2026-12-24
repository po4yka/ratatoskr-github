//! The routes that read the catalog of the user whom Edge names.

use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use ratatoskr_github_catalog::Database;
use ratatoskr_github_catalog::reads::{
    AccountView, Cursor, ListView, Page, PageRequest, Relation, RepositoryFilter, RepositoryView,
    active_list_exists, read_account, read_lists, read_repositories, read_repository,
};
use uuid::Uuid;

use crate::repository_api::{ApiFault, authenticated_user};

const DEFAULT_LIMIT: u8 = 25;
const MAX_LIMIT: u8 = 100;

type Parameters = Result<Query<Vec<(String, String)>>, QueryRejection>;

pub(crate) fn router(database: Database) -> Router {
    Router::new()
        .route("/v1/gh/account", get(account))
        .route("/v1/gh/lists", get(lists))
        .route("/v1/gh/repositories", get(repositories))
        .route("/v1/gh/repositories/{repository_id}", get(repository))
        .with_state(database)
}

async fn account(
    State(database): State<Database>,
    headers: HeaderMap,
    parameters: Parameters,
) -> Result<Json<AccountView>, ApiFault> {
    let owner = owner_ref(&headers)?;
    Arguments::read(parameters)?.finish()?;
    read_account(&database, &owner)
        .await
        .map_err(|_| ApiFault::Persistence)?
        .map(Json)
        .ok_or(ApiFault::AccountNotFound)
}

async fn lists(
    State(database): State<Database>,
    headers: HeaderMap,
    parameters: Parameters,
) -> Result<Json<Page<ListView>>, ApiFault> {
    let owner = owner_ref(&headers)?;
    let mut arguments = Arguments::read(parameters)?;
    let page = arguments.page()?;
    arguments.finish()?;
    read_lists(&database, &owner, page)
        .await
        .map(Json)
        .map_err(|_| ApiFault::Persistence)
}

async fn repositories(
    State(database): State<Database>,
    headers: HeaderMap,
    parameters: Parameters,
) -> Result<Json<Page<RepositoryView>>, ApiFault> {
    let owner = owner_ref(&headers)?;
    let mut arguments = Arguments::read(parameters)?;
    let page = arguments.page()?;
    let relation = match arguments.take("relation").as_deref() {
        None => None,
        Some("starred") => Some(Relation::Starred),
        Some("tracked") => Some(Relation::Tracked),
        Some(_) => return Err(ApiFault::InvalidRequest),
    };
    let list_id = arguments
        .take("list_id")
        .map(|value| Uuid::parse_str(&value).map_err(|_| ApiFault::InvalidRequest))
        .transpose()?;
    arguments.finish()?;
    if let Some(list_id) = list_id
        && !active_list_exists(&database, &owner, list_id)
            .await
            .map_err(|_| ApiFault::Persistence)?
    {
        return Err(ApiFault::ListNotFound);
    }
    read_repositories(
        &database,
        &owner,
        RepositoryFilter { relation, list_id },
        page,
    )
    .await
    .map(Json)
    .map_err(|_| ApiFault::Persistence)
}

async fn repository(
    State(database): State<Database>,
    headers: HeaderMap,
    repository_id: Result<Path<Uuid>, PathRejection>,
    parameters: Parameters,
) -> Result<Json<RepositoryView>, ApiFault> {
    let owner = owner_ref(&headers)?;
    let Path(repository_id) = repository_id.map_err(|_| ApiFault::InvalidRequest)?;
    Arguments::read(parameters)?.finish()?;
    read_repository(&database, &owner, repository_id)
        .await
        .map_err(|_| ApiFault::Persistence)?
        .map(Json)
        .ok_or(ApiFault::NotFound)
}

fn owner_ref(headers: &HeaderMap) -> Result<String, ApiFault> {
    authenticated_user(headers).map(|user_id| format!("user:{user_id}"))
}

/// The query parameters of one request. A handler takes the ones that it knows; any other one, and
/// a second value for the same name, is refused.
struct Arguments(Vec<(String, String)>);

impl Arguments {
    fn read(parameters: Parameters) -> Result<Self, ApiFault> {
        parameters
            .map(|Query(pairs)| Self(pairs))
            .map_err(|_| ApiFault::InvalidRequest)
    }

    fn take(&mut self, name: &str) -> Option<String> {
        let position = self.0.iter().position(|(key, _)| key == name)?;
        Some(self.0.swap_remove(position).1)
    }

    fn page(&mut self) -> Result<PageRequest, ApiFault> {
        let limit = match self.take("limit") {
            None => DEFAULT_LIMIT,
            Some(value) => value
                .parse()
                .ok()
                .filter(|limit| (1..=MAX_LIMIT).contains(limit))
                .ok_or(ApiFault::InvalidRequest)?,
        };
        let after = self
            .take("cursor")
            .map(|value| Cursor::parse(&value).ok_or(ApiFault::InvalidRequest))
            .transpose()?;
        Ok(PageRequest { limit, after })
    }

    fn finish(self) -> Result<(), ApiFault> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(ApiFault::InvalidRequest)
        }
    }
}
