//! The action route: one run for each idempotency key, which its caller does not have to await.

use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::HeaderMap;
use ratatoskr_github_catalog::MutationSource;
use ratatoskr_github_contracts::{RepositoryActionRequest, RepositoryActionResult};
use tracing::Instrument as _;
use uuid::Uuid;

use crate::caller::mutation_source;
use crate::repository_action_attempts::{
    ActionClaim, claim_action, complete_action, release_action,
};
use crate::repository_api::{
    ApiFault, RepositoryApiState, authenticated_user, perform_action, validate_action_target,
};

/// Answers one action request. The run is a task of its own, so it goes on and stores its result
/// when the caller leaves and this future is dropped.
pub(crate) async fn action(
    State(state): State<RepositoryApiState>,
    headers: HeaderMap,
    payload: Result<Json<RepositoryActionRequest>, JsonRejection>,
) -> Result<Json<RepositoryActionResult>, ApiFault> {
    let user_id = authenticated_user(&headers)?;
    let source = mutation_source(&headers)?;
    let Json(request) = payload.map_err(|_| ApiFault::InvalidRequest)?;
    validate_action_target(&request)?;
    let runs = state.action_runs.clone();
    // The claim belongs to the task too: a claim without a run would block the key.
    runs.spawn(
        async move { claim_and_run(&state, user_id, source, &request).await }
            .instrument(tracing::Span::current()),
    )
    .await
    .map_err(|_| ApiFault::Persistence)?
    .map(Json)
}

async fn claim_and_run(
    state: &RepositoryApiState,
    user_id: Uuid,
    source: MutationSource,
    request: &RepositoryActionRequest,
) -> Result<RepositoryActionResult, ApiFault> {
    let owner_ref = format!("user:{user_id}");
    let claim_id = match claim_action(&state.database, &owner_ref, request)
        .await
        .map_err(|_| ApiFault::Persistence)?
    {
        ActionClaim::Execute(claim_id) => claim_id,
        ActionClaim::Replay(result) => return Ok(result),
        ActionClaim::InProgress => return Err(ApiFault::ActionInProgress),
        ActionClaim::Conflict => return Err(ApiFault::IdempotencyConflict),
    };
    match perform_action(state, user_id, source, request).await {
        Ok(result) => {
            // The answer keeps the observed truth even when the result cannot be stored after a
            // write that GitHub confirmed. The claim then ends with its time.
            if complete_action(&state.database, claim_id, &result)
                .await
                .is_err()
            {
                tracing::warn!("the result of a repository action could not be stored");
            }
            Ok(result)
        }
        Err(fault) => {
            // An error is no result: a repeat runs the action again, and each step that was done
            // is found done.
            if release_action(&state.database, claim_id).await.is_err() {
                tracing::warn!("the claim of a failed repository action could not be released");
            }
            Err(fault)
        }
    }
}
