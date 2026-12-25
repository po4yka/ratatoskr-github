//! Durable replay boundary for confirmed repository actions.

use ratatoskr_github_catalog::Database;
use ratatoskr_github_contracts::{RepositoryActionRequest, RepositoryActionResult};
use uuid::Uuid;

/// How long a claim holds without a result. A run makes four requests to GitHub, each of at most
/// 120 s by the configuration, so a run that lives has ended by then.
const CLAIM_SECONDS: f64 = 600.0;

/// Result of atomically claiming an owner/key pair.
pub(crate) enum ActionClaim {
    /// This run holds the key and may execute the action.
    Execute(Uuid),
    /// An exact completed request already has recorded component truth.
    Replay(RepositoryActionResult),
    /// Another run of the same request holds the key.
    InProgress,
    /// The key belongs to another request or owner.
    Conflict,
}

/// Storage failures at the replay boundary.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ActionAttemptError {
    /// The request or result could not be represented as bounded JSON.
    #[error("repository action JSON could not be represented")]
    Json(#[from] serde_json::Error),
    /// `PostgreSQL` could not read or write the action attempt.
    #[error("repository action attempt persistence failed")]
    Persistence(#[from] sqlx::Error),
}

/// Claims one action, or says why this run may not execute it.
pub(crate) async fn claim_action(
    database: &Database,
    owner_ref: &str,
    request: &RepositoryActionRequest,
) -> Result<ActionClaim, ActionAttemptError> {
    let fingerprint = serde_json::to_value(request)?;
    let claim_id = Uuid::now_v7();
    let inserted = sqlx::query(
        "insert into github_catalog.repository_action_attempts
             (owner_ref, idempotency_key, request_fingerprint, mode,
              github_repository_numeric_id, repository_full_name, canonical_url,
              account_ref, confirmation_evidence_ref, claim_id)
         values ($1, $2, $3, $4, $5::numeric, $6, $7, $8, $9, $10)
         on conflict do nothing",
    )
    .bind(owner_ref)
    .bind(request.idempotency_key.as_str())
    .bind(&fingerprint)
    .bind(action_mode(request))
    .bind(
        request
            .target
            .github_repository_numeric_id
            .get()
            .to_string(),
    )
    .bind(request.target.repository_full_name.as_str())
    .bind(request.target.canonical_url.as_str())
    .bind(
        request
            .account_ref
            .as_ref()
            .map(ratatoskr_github_contracts::GitHubAccountRef::as_str),
    )
    .bind(
        request
            .confirmation_evidence_ref
            .as_ref()
            .map(ratatoskr_github_contracts::ConfirmationEvidenceRef::as_str),
    )
    .bind(claim_id)
    .execute(database.pool())
    .await?
    .rows_affected();
    if inserted == 1 {
        return Ok(ActionClaim::Execute(claim_id));
    }
    let taken = sqlx::query(
        "update github_catalog.repository_action_attempts
         set claim_id = $4, claimed_at = now()
         where owner_ref = $1 and idempotency_key = $2 and request_fingerprint = $3
           and status = 'in_progress' and claimed_at < now() - make_interval(secs => $5)",
    )
    .bind(owner_ref)
    .bind(request.idempotency_key.as_str())
    .bind(&fingerprint)
    .bind(claim_id)
    .bind(CLAIM_SECONDS)
    .execute(database.pool())
    .await?
    .rows_affected();
    if taken == 1 {
        return Ok(ActionClaim::Execute(claim_id));
    }

    let existing = sqlx::query_as::<_, (String, serde_json::Value, Option<serde_json::Value>)>(
        "select owner_ref, request_fingerprint, result
             from github_catalog.repository_action_attempts
             where idempotency_key = $1",
    )
    .bind(request.idempotency_key.as_str())
    .fetch_optional(database.pool())
    .await?;
    match existing {
        Some((owner, stored, _)) if owner != owner_ref || stored != fingerprint => {
            Ok(ActionClaim::Conflict)
        }
        Some((_, _, Some(result))) => Ok(ActionClaim::Replay(serde_json::from_value(result)?)),
        // Without a row, the run that held the key has just failed and released it.
        Some((_, _, None)) | None => Ok(ActionClaim::InProgress),
    }
}

/// Stores the result of the run that holds the claim. The caller may still return its observed
/// result when this fails.
pub(crate) async fn complete_action(
    database: &Database,
    claim_id: Uuid,
    result: &RepositoryActionResult,
) -> Result<(), ActionAttemptError> {
    let updated = sqlx::query(
        "update github_catalog.repository_action_attempts
         set status = 'completed', result = $2, completed_at = now()
         where claim_id = $1 and status = 'in_progress'",
    )
    .bind(claim_id)
    .bind(serde_json::to_value(result)?)
    .execute(database.pool())
    .await?
    .rows_affected();
    if updated == 1 {
        Ok(())
    } else {
        Err(ActionAttemptError::Persistence(sqlx::Error::RowNotFound))
    }
}

/// Gives the key back after a run that ended without a result.
pub(crate) async fn release_action(
    database: &Database,
    claim_id: Uuid,
) -> Result<(), ActionAttemptError> {
    sqlx::query(
        "delete from github_catalog.repository_action_attempts
         where claim_id = $1 and status = 'in_progress'",
    )
    .bind(claim_id)
    .execute(database.pool())
    .await?;
    Ok(())
}

fn action_mode(request: &RepositoryActionRequest) -> &'static str {
    use ratatoskr_github_contracts::RepositoryActionCapability;

    match request.mode {
        RepositoryActionCapability::Metadata => "metadata",
        RepositoryActionCapability::Track => "track",
        RepositoryActionCapability::Star => "star",
        RepositoryActionCapability::Untrack => "untrack",
        RepositoryActionCapability::Unstar => "unstar",
        _ => "unsupported",
    }
}
