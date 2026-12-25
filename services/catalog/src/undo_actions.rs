//! `untrack` and `unstar`: the actions that undo `track` and `star`.
//!
//! Neither reads the metadata of the repository again, so that step is skipped as not applicable.

use ratatoskr_github_catalog::{
    MutationSource, PolicyAfterUndo, untrack_repository, user_holds_repository_in_policy,
};
use ratatoskr_github_contracts::{
    RepositoryActionFailureReason, RepositoryActionRefusalReason, RepositoryActionRequest,
    RepositoryActionResult, RepositoryActionSkipReason, RepositoryDesiredBackupOutcome,
    RepositoryMetadataOutcome, RepositoryProviderStarOutcome, RepositoryWatchOutcome,
};
use ratatoskr_identifiers::TenantRef;
use uuid::Uuid;

use crate::repository_api::{ActionStop, ApiFault, RepositoryApiState, fetch_action_metadata};
use crate::star_actions::{StarWrite, star_refusal, write_star};

const NO_METADATA_STEP: RepositoryMetadataOutcome = RepositoryMetadataOutcome::Skipped {
    reason: RepositoryActionSkipReason::NotApplicable,
};
const STILL_HELD: RepositoryDesiredBackupOutcome = RepositoryDesiredBackupOutcome::Skipped {
    reason: RepositoryActionSkipReason::StillHeld,
};

/// Ends the watch of the user. It asks GitHub nothing, so it also works for a repository that has
/// another name now or is gone.
pub(crate) async fn untrack(
    state: &RepositoryApiState,
    user_id: Uuid,
    request: &RepositoryActionRequest,
) -> Result<RepositoryActionResult, ApiFault> {
    // Nothing has changed when this fails, so the caller gets the error and can repeat the request.
    let outcome = untrack_repository(&state.database, tenant(user_id)?, numeric_id(request)?)
        .await
        .map_err(|_| ApiFault::Persistence)?;
    let desired_backup = match outcome.policy {
        PolicyAfterUndo::Changed => RepositoryDesiredBackupOutcome::Accepted,
        PolicyAfterUndo::Unchanged => RepositoryDesiredBackupOutcome::AlreadyApplied,
        PolicyAfterUndo::StillHeld => STILL_HELD,
    };
    let watch = if outcome.watch_ended {
        RepositoryWatchOutcome::Succeeded
    } else {
        RepositoryWatchOutcome::AlreadyApplied
    };
    Ok(RepositoryActionResult::new(
        NO_METADATA_STEP,
        RepositoryProviderStarOutcome::Skipped {
            reason: RepositoryActionSkipReason::NotApplicable,
        },
        desired_backup,
    )
    .with_watch(watch))
}

/// Removes the star of the account at GitHub.
pub(crate) async fn unstar(
    state: &RepositoryApiState,
    user_id: Uuid,
    source: MutationSource,
    request: &RepositoryActionRequest,
) -> Result<RepositoryActionResult, ApiFault> {
    let owner = tenant(user_id)?;
    let provider_repository_id = numeric_id(request)?;
    let write = match star_refusal(state, user_id, request).await? {
        Some(reason) => StarWrite::Refused(reason),
        // The write names the repository by its name. The read before it makes sure that the name
        // still belongs to the repository that the user confirmed.
        None => match fetch_action_metadata(state, user_id, request).await? {
            Ok(_) => write_star(state, user_id, source, request, provider_repository_id).await?,
            Err(ActionStop::TargetChanged) => {
                StarWrite::Refused(RepositoryActionRefusalReason::TargetChanged)
            }
            Err(ActionStop::ProviderUnavailable) => {
                StarWrite::Failed(RepositoryActionFailureReason::ProviderUnavailable)
            }
        },
    };
    let desired_backup = match write {
        StarWrite::Applied | StarWrite::AlreadyApplied => {
            match user_holds_repository_in_policy(&state.database, owner, provider_repository_id)
                .await
            {
                Ok(true) => STILL_HELD,
                Ok(false) => write.desired_backup(),
                Err(_) => RepositoryDesiredBackupOutcome::Failed {
                    reason: RepositoryActionFailureReason::DependencyUnavailable,
                },
            }
        }
        _ => write.desired_backup(),
    };
    Ok(RepositoryActionResult::new(
        NO_METADATA_STEP,
        write.provider_star(),
        desired_backup,
    ))
}

fn tenant(user_id: Uuid) -> Result<TenantRef, ApiFault> {
    TenantRef::parse(&format!("user:{user_id}")).map_err(|_| ApiFault::InvalidRequest)
}

fn numeric_id(request: &RepositoryActionRequest) -> Result<i64, ApiFault> {
    i64::try_from(request.target.github_repository_numeric_id.get())
        .map_err(|_| ApiFault::InvalidRequest)
}
