//! The change of a star at GitHub for one action, and what it means for the answer.

use ratatoskr_github_catalog::rate_limit::TokenRef;
use ratatoskr_github_catalog::{
    MutationContext, MutationError, MutationRequest, MutationSource, MutationStatus, RefusalReason,
    RepositoryRef, allows_star_write, execute_mutation, load_active_pat,
};
use ratatoskr_github_contracts::{
    RepositoryActionCapability, RepositoryActionFailureReason, RepositoryActionRefusalReason,
    RepositoryActionRequest, RepositoryActionResult, RepositoryActionSkipReason,
    RepositoryDesiredBackupOutcome, RepositoryMetadataOutcome, RepositoryProviderStarOutcome,
};
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use crate::repository_api::{ApiFault, RepositoryApiState};

/// How the change of a star ended.
pub(crate) enum StarWrite {
    /// GitHub confirmed the state, and the catalog did not hold it before.
    Applied,
    /// GitHub confirmed the state that the catalog already held.
    AlreadyApplied,
    /// GitHub confirmed the state, but the catalog could not store it.
    NotStored,
    /// Refused before a change at GitHub.
    Refused(RepositoryActionRefusalReason),
    /// Not confirmed.
    Failed(RepositoryActionFailureReason),
}

impl StarWrite {
    /// The provider component of the answer.
    pub(crate) const fn provider_star(&self) -> RepositoryProviderStarOutcome {
        match self {
            Self::Applied | Self::NotStored => RepositoryProviderStarOutcome::Succeeded,
            Self::AlreadyApplied => RepositoryProviderStarOutcome::AlreadyApplied,
            Self::Refused(reason) => RepositoryProviderStarOutcome::Refused { reason: *reason },
            Self::Failed(reason) => RepositoryProviderStarOutcome::Failed { reason: *reason },
        }
    }

    /// The backup component of the answer when nothing else decides it.
    pub(crate) const fn desired_backup(&self) -> RepositoryDesiredBackupOutcome {
        match self {
            Self::Applied => RepositoryDesiredBackupOutcome::Accepted,
            Self::AlreadyApplied => RepositoryDesiredBackupOutcome::AlreadyApplied,
            Self::NotStored => RepositoryDesiredBackupOutcome::Failed {
                reason: RepositoryActionFailureReason::PolicyPublicationFailed,
            },
            Self::Refused(_) | Self::Failed(_) => RepositoryDesiredBackupOutcome::Skipped {
                reason: RepositoryActionSkipReason::PrerequisiteFailed,
            },
        }
    }
}

/// Stars or unstars the repository, as the mode of the request says.
pub(crate) async fn write_star(
    state: &RepositoryApiState,
    user_id: Uuid,
    source: MutationSource,
    request: &RepositoryActionRequest,
    provider_repository_id: i64,
) -> Result<StarWrite, ApiFault> {
    const UNAVAILABLE: StarWrite =
        StarWrite::Failed(RepositoryActionFailureReason::DependencyUnavailable);
    let account_id = star_account_id(request)?;
    let Some(key) = state.credential_key.as_ref() else {
        return Ok(UNAVAILABLE);
    };
    let Ok(credential) = load_active_pat(&state.database, account_id, key).await else {
        return Ok(UNAVAILABLE);
    };
    let (owner, name) = request
        .target
        .repository_full_name
        .as_str()
        .split_once('/')
        .ok_or(ApiFault::InvalidRequest)?;
    let repository = RepositoryRef {
        provider_repository_id,
        owner: owner.to_owned(),
        name: name.to_owned(),
    };
    let idempotency_key = request.idempotency_key.as_str().to_owned();
    let mutation = match request.mode {
        RepositoryActionCapability::Star => MutationRequest::Star {
            repository,
            idempotency_key,
        },
        RepositoryActionCapability::Unstar => MutationRequest::Unstar {
            repository,
            idempotency_key,
        },
        _ => return Err(ApiFault::InvalidRequest),
    };
    let outcome = execute_mutation(
        &state.database,
        &state.provider,
        &state.ledger,
        &TokenRef::from_label(account_id.to_string()),
        Some(credential.expose_secret()),
        &MutationContext {
            account_id,
            principal: format!("user:{user_id}"),
            source,
        },
        mutation,
    )
    .await;
    Ok(match outcome {
        Ok(outcome) => match outcome.status {
            MutationStatus::Applied => StarWrite::Applied,
            MutationStatus::AlreadyApplied => StarWrite::AlreadyApplied,
            MutationStatus::Rejected { reason } => StarWrite::Refused(map_mutation_refusal(reason)),
            MutationStatus::Failed { .. } => {
                StarWrite::Failed(RepositoryActionFailureReason::ProviderUnavailable)
            }
        },
        Err(MutationError::ProviderConfirmedPersistence { .. }) => StarWrite::NotStored,
        Err(_) => UNAVAILABLE,
    })
}

/// The answer of a `star` after its metadata step.
pub(crate) fn star_result(
    metadata: RepositoryMetadataOutcome,
    write: &StarWrite,
) -> RepositoryActionResult {
    RepositoryActionResult::new(metadata, write.provider_star(), write.desired_backup())
}

fn map_mutation_refusal(reason: RefusalReason) -> RepositoryActionRefusalReason {
    match reason {
        RefusalReason::MissingScope => RepositoryActionRefusalReason::ScopeMissing,
        RefusalReason::AccountNotConnected => RepositoryActionRefusalReason::AccountRequired,
        RefusalReason::AutoNotDirectlyRequestable
        | RefusalReason::RepositoryCurrentlyStarred
        | RefusalReason::RepositoryIgnored => RepositoryActionRefusalReason::NotAuthorized,
    }
}

/// Why the account of the request may not change a star, before any contact with GitHub.
pub(crate) async fn star_refusal(
    state: &RepositoryApiState,
    user_id: Uuid,
    request: &RepositoryActionRequest,
) -> Result<Option<RepositoryActionRefusalReason>, ApiFault> {
    let account_id = star_account_id(request)?;
    let account = sqlx::query_as::<_, (String, Vec<String>, Vec<String>)>(
        "select status, granted_scopes, unverified_permissions
         from github_catalog.github_accounts
         where account_id = $1 and owner_ref = $2",
    )
    .bind(account_id)
    .bind(format!("user:{user_id}"))
    .fetch_optional(state.database.pool())
    .await
    .map_err(|_| ApiFault::Persistence)?;
    let Some((status, granted, unverified)) = account else {
        return Ok(Some(RepositoryActionRefusalReason::NotAuthorized));
    };
    if status != "connected" {
        return Ok(Some(RepositoryActionRefusalReason::AccountRequired));
    }
    if !allows_star_write(&granted, &unverified) {
        return Ok(Some(RepositoryActionRefusalReason::ScopeMissing));
    }
    if state.credential_key.is_none() {
        return Ok(Some(RepositoryActionRefusalReason::AccountRequired));
    }
    Ok(None)
}

fn star_account_id(request: &RepositoryActionRequest) -> Result<Uuid, ApiFault> {
    request
        .account_ref
        .as_ref()
        .and_then(|account| account.as_str().strip_prefix("github-account:"))
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or(ApiFault::InvalidRequest)
}

pub(crate) fn refused_star_result(reason: RepositoryActionRefusalReason) -> RepositoryActionResult {
    RepositoryActionResult::new(
        RepositoryMetadataOutcome::Skipped {
            reason: RepositoryActionSkipReason::PrerequisiteFailed,
        },
        RepositoryProviderStarOutcome::Refused { reason },
        RepositoryDesiredBackupOutcome::Skipped {
            reason: RepositoryActionSkipReason::PrerequisiteFailed,
        },
    )
}
