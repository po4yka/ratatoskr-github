//! `POST /internal/library/restatements`: states one repository to Knowledge again, after its user
//! brought the deleted item back to the library.
//!
//! The caller is Edge, on the same host, after it told Knowledge that the item returns. Knowledge
//! only consumes the fact. Edge proxies only the `/v1/` prefixes, so no user
//! reaches the route, and the body names the user. A peer that is not loopback, and a request whose
//! peer is not known, get the answer of an unknown route, so a listener that is bound wider by
//! mistake does not disclose it.

use std::net::SocketAddr;

use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use ratatoskr_github_catalog::{Database, Restatement, restate_repository};
use ratatoskr_identifiers::TenantRef;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::repository_api::ApiFault;

const ROUTE: &str = "/internal/library/restatements";

/// The families of sources that this service owns.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Family {
    Repository,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RestatementRequest {
    owner: Uuid,
    #[serde(rename = "family")]
    _family: Family,
    source_id: Uuid,
}

#[derive(Serialize)]
struct RestatementAnswer {
    state: &'static str,
}

/// Builds the route fragment for callers on this host.
pub(crate) fn router(database: Database) -> Router {
    Router::new()
        .route(
            ROUTE,
            post(restate).layer(middleware::from_fn(loopback_only)),
        )
        .with_state(database)
}

/// Answers any peer but a loopback one as an unknown route does: `404` with an empty body.
async fn loopback_only(request: Request, next: Next) -> Response {
    let loopback = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(peer)| peer.ip().to_canonical().is_loopback());
    if loopback {
        next.run(request).await
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn restate(
    State(database): State<Database>,
    payload: Result<Json<RestatementRequest>, JsonRejection>,
) -> Result<Json<RestatementAnswer>, ApiFault> {
    let Json(request) = payload.map_err(|_| ApiFault::InvalidRestatement)?;
    let owner = TenantRef::parse(&format!("user:{}", request.owner))
        .map_err(|_| ApiFault::InvalidRestatement)?;
    let restatement = restate_repository(
        &database,
        owner,
        request.source_id,
        OffsetDateTime::now_utc(),
    )
    .await
    .map_err(|error| {
        tracing::error!(%error, "a repository could not be stated again");
        ApiFault::Persistence
    })?;
    let state = match restatement {
        Restatement::Stated => "stated",
        Restatement::Unavailable => "unavailable",
        Restatement::NotFound => return Err(ApiFault::SourceNotFound),
    };
    Ok(Json(RestatementAnswer { state }))
}
