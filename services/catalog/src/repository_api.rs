//! Edge-authenticated repository domain routes.

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ratatoskr_error_contracts::{ErrorCode, ErrorEnvelope};
use ratatoskr_github_catalog::provider::{
    FetchOutcome, FreshRepository, GithubApi, OwnerName, ProviderError, ReqwestGithubApi,
};
use ratatoskr_github_catalog::rate_limit::{RateLimitLedger, TokenRef};
use ratatoskr_github_catalog::{
    AliasKind, AppliedOutcome, CredentialKey, Database, MutationContext, MutationError,
    MutationRequest, MutationSource, MutationStatus, ObserveError, ProviderAccess, RefusalReason,
    RepositoryRef, TrackOutcome, allows_star_write, apply_alias_observation, execute_mutation,
    load_active_pat, note_refused_token, record_fresh_repository, track_repository,
};
use ratatoskr_github_contracts::{
    GitHubAccountRef, GitHubRepositoryNumericId, GitHubRepositoryUrl, RepositoryActionCapability,
    RepositoryActionFailureReason, RepositoryActionRefusalReason, RepositoryActionRequest,
    RepositoryActionResult, RepositoryActionSkipReason, RepositoryDescription,
    RepositoryDesiredBackupOutcome, RepositoryFullName, RepositoryLanguage,
    RepositoryMetadataOutcome, RepositoryPreviewRequest, RepositoryPreviewResponse,
    RepositoryPreviewTarget, RepositoryProviderStarOutcome,
};
use ratatoskr_identifiers::{SafeMessage, TenantRef};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::caller::mutation_source;
use crate::preview_answer::PreviewAnswer;
use crate::readme_blobs;
use crate::reads;
use crate::repository_action_attempts::{ActionClaim, claim_action, complete_action};

const USER_HEADER: &str = "x-ratatoskr-user-id";
const MAX_REQUEST_BYTES: usize = 16 * 1024;

/// Collaborators shared by repository domain handlers.
#[derive(Debug, Clone)]
pub struct RepositoryApiState {
    database: Database,
    provider: ReqwestGithubApi,
    ledger: Arc<RateLimitLedger>,
    credential_key: Option<CredentialKey>,
    reader_service_secret: Option<SecretString>,
}

impl RepositoryApiState {
    /// Builds API state without exposing provider credentials.
    #[must_use]
    pub fn new(
        database: Database,
        provider: ReqwestGithubApi,
        credential_key: Option<CredentialKey>,
    ) -> Self {
        Self {
            database,
            provider,
            ledger: Arc::new(RateLimitLedger::new()),
            credential_key,
            reader_service_secret: None,
        }
    }

    /// Mounts the internal README byte route behind this shared bearer secret.
    ///
    /// Without a secret the route is not mounted at all (XR-021 CONTRACTS.md S09).
    #[must_use]
    pub fn with_reader_service_secret(mut self, secret: SecretString) -> Self {
        self.reader_service_secret = Some(secret);
        self
    }
}

/// Builds the separately bound host-local domain router.
pub fn domain_router(state: RepositoryApiState) -> Router {
    let readme_blobs = state
        .reader_service_secret
        .clone()
        .map(|secret| readme_blobs::router(state.database.clone(), secret));
    let router = Router::new()
        .route("/v1/capabilities", get(capabilities))
        .route("/v1/gh/repositories/preview", post(preview))
        .route("/v1/gh/repositories/actions", post(action))
        .with_state(state.clone())
        .merge(reads::router(state.database));
    let router = match readme_blobs {
        Some(readme_blobs) => router.merge(readme_blobs),
        None => router,
    };
    router
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .layer(middleware::from_fn(no_store))
}

#[derive(Serialize)]
struct Capabilities {
    repository_preview: bool,
    repository_actions: [RepositoryActionCapability; 3],
}

/// The capability probe is the single loopback route exempt from the minted-claims requirement:
/// Edge probes it anonymously and it carries no tenant data (Platform ADR-0015 as amended by
/// XR-021 CONTRACTS.md S06 D2). It takes no header extractor on purpose. The document is read key
/// for key by the browser extension, so its shape never changes.
async fn capabilities() -> Json<Capabilities> {
    Json(Capabilities {
        repository_preview: true,
        repository_actions: [
            RepositoryActionCapability::Metadata,
            RepositoryActionCapability::Track,
            RepositoryActionCapability::Star,
        ],
    })
}

async fn preview(
    State(state): State<RepositoryApiState>,
    headers: HeaderMap,
    payload: Result<Json<RepositoryPreviewRequest>, JsonRejection>,
) -> Result<Json<PreviewAnswer>, ApiFault> {
    let user_id = authenticated_user(&headers)?;
    let Json(request) = payload.map_err(|_| ApiFault::InvalidRequest)?;
    let (owner, name) = repository_parts(&request.repository_url)?;
    let account = eligible_account(&state, user_id).await?;
    let used_since = OffsetDateTime::now_utc();
    let credential = match (&account, &state.credential_key) {
        (Some(account), Some(key)) => load_active_pat(&state.database, account.account_id, key)
            .await
            .ok(),
        _ => None,
    };
    let token_ref = TokenRef::from_label(account.as_ref().map_or_else(
        || format!("anonymous:{user_id}"),
        |account| account.account_id.to_string(),
    ));
    state
        .ledger
        .acquire(&token_ref)
        .map_err(|_| ApiFault::RateLimited)?;
    let reply = state
        .provider
        .fetch_repository(
            credential
                .as_ref()
                .map(secrecy::ExposeSecret::expose_secret),
            owner,
            name,
            None,
        )
        .await;
    if let Err(error) = &reply {
        note_failure(
            &state,
            credential.as_ref().and(account.as_ref()),
            used_since,
            error,
        )
        .await;
    }
    let reply = reply.map_err(|error| ApiFault::from_provider(&error))?;
    state.ledger.observe(&token_ref, &reply.rate_limit);
    let FetchOutcome::Fresh(fresh) = reply.outcome else {
        return Err(ApiFault::ProviderUnavailable);
    };
    let requested_full_name = format!("{owner}/{name}");
    if !fresh
        .body
        .full_name
        .eq_ignore_ascii_case(&requested_full_name)
    {
        return Err(ApiFault::NotFound);
    }
    let star_account = account
        .filter(|account| account.may_star && credential.is_some())
        .map(|account| account.account_id);
    map_preview(&fresh.body, star_account).map(|preview| Json(preview.into()))
}

async fn action(
    State(state): State<RepositoryApiState>,
    headers: HeaderMap,
    payload: Result<Json<RepositoryActionRequest>, JsonRejection>,
) -> Result<Json<RepositoryActionResult>, ApiFault> {
    let user_id = authenticated_user(&headers)?;
    let source = mutation_source(&headers)?;
    let Json(request) = payload.map_err(|_| ApiFault::InvalidRequest)?;
    validate_action_target(&request)?;
    let owner_ref = format!("user:{user_id}");
    match claim_action(&state.database, &owner_ref, &request)
        .await
        .map_err(|_| ApiFault::Persistence)?
    {
        ActionClaim::Execute => {}
        ActionClaim::Replay(result) => return Ok(Json(result)),
        ActionClaim::Conflict => return Err(ApiFault::IdempotencyConflict),
    }
    let result = if request.mode == RepositoryActionCapability::Star {
        if let Some(reason) = star_refusal(&state, user_id, &request).await? {
            refused_star_result(reason)
        } else {
            execute_catalog_action(&state, user_id, source, &request).await?
        }
    } else {
        execute_catalog_action(&state, user_id, source, &request).await?
    };
    // The in-flight response preserves observed component truth even when the
    // final replay write fails after a provider-confirmed mutation.
    let _recorded = complete_action(&state.database, &owner_ref, &request, &result).await;
    Ok(Json(result))
}

async fn execute_catalog_action(
    state: &RepositoryApiState,
    user_id: Uuid,
    source: MutationSource,
    request: &RepositoryActionRequest,
) -> Result<RepositoryActionResult, ApiFault> {
    let fetched = match fetch_action_metadata(state, user_id, request).await? {
        Ok(fetched) => fetched,
        Err(result) => return Ok(result),
    };
    let fresh = &fetched.fresh;
    let Ok(provider_repository_id) =
        i64::try_from(request.target.github_repository_numeric_id.get())
    else {
        return Ok(target_changed_result(request.mode));
    };
    // The metadata is GitHub's answer for this numeric id and name, so both aliases are observations.
    let observe = |kind, value| {
        apply_alias_observation(&state.database, provider_repository_id, kind, None, value)
    };
    let (Ok(identity), Ok(_)) = (
        observe(AliasKind::OwnerName, &fresh.body.full_name).await,
        observe(AliasKind::HtmlUrl, request.target.canonical_url.as_str()).await,
    ) else {
        return Ok(metadata_persistence_failure(request.mode));
    };
    let (owner, name) = repository_parts(&request.target.canonical_url)?;
    let alias = OwnerName {
        owner: owner.to_owned(),
        name: name.to_owned(),
    };
    let access = ProviderAccess {
        gateway: &state.provider,
        ledger: &state.ledger,
        token: &fetched.token,
        credential: fetched
            .credential
            .as_ref()
            .map(secrecy::ExposeSecret::expose_secret),
    };
    // Only a track originates analysis: it registers an unevaluated watch for the acting user, so
    // the evaluation inside the shared function queues the first request (R2-08 a).
    let track_for = (request.mode == RepositoryActionCapability::Track)
        .then(|| TenantRef::parse(&format!("user:{user_id}")))
        .transpose()
        .map_err(|_| ApiFault::InvalidRequest)?;
    let metadata = match record_fresh_repository(
        &state.database,
        &access,
        identity.repository_id,
        &alias,
        fresh,
        track_for,
        OffsetDateTime::now_utc(),
    )
    .await
    {
        Ok(AppliedOutcome::Unchanged) => RepositoryMetadataOutcome::AlreadyApplied,
        Ok(AppliedOutcome::Created | AppliedOutcome::Updated) => {
            RepositoryMetadataOutcome::Succeeded
        }
        Err(ObserveError::Provider(_) | ObserveError::RateLimited { .. }) => {
            return Ok(metadata_provider_failure(request.mode));
        }
        Err(_) => return Ok(metadata_persistence_failure(request.mode)),
    };
    if request.mode == RepositoryActionCapability::Star {
        return execute_star_action(
            state,
            user_id,
            source,
            request,
            provider_repository_id,
            metadata,
        )
        .await;
    }
    let desired_backup = match request.mode {
        RepositoryActionCapability::Track => {
            match track_repository(&state.database, provider_repository_id).await {
                Ok(TrackOutcome::Accepted) => RepositoryDesiredBackupOutcome::Accepted,
                Ok(TrackOutcome::AlreadyApplied) => RepositoryDesiredBackupOutcome::AlreadyApplied,
                Err(_) => RepositoryDesiredBackupOutcome::Failed {
                    reason: RepositoryActionFailureReason::PolicyPublicationFailed,
                },
            }
        }
        RepositoryActionCapability::Metadata => RepositoryDesiredBackupOutcome::Skipped {
            reason: RepositoryActionSkipReason::NotApplicable,
        },
        RepositoryActionCapability::Star => unreachable!("star handled above"),
        _ => return Err(ApiFault::InvalidRequest),
    };
    Ok(RepositoryActionResult::new(
        metadata,
        RepositoryProviderStarOutcome::Skipped {
            reason: RepositoryActionSkipReason::NotApplicable,
        },
        desired_backup,
    ))
}

async fn execute_star_action(
    state: &RepositoryApiState,
    user_id: Uuid,
    source: MutationSource,
    request: &RepositoryActionRequest,
    provider_repository_id: i64,
    metadata: RepositoryMetadataOutcome,
) -> Result<RepositoryActionResult, ApiFault> {
    let account_id = star_account_id(request)?;
    let Some(key) = state.credential_key.as_ref() else {
        return Ok(star_component_failed(
            metadata,
            RepositoryActionFailureReason::DependencyUnavailable,
        ));
    };
    let Ok(credential) = load_active_pat(&state.database, account_id, key).await else {
        return Ok(star_component_failed(
            metadata,
            RepositoryActionFailureReason::DependencyUnavailable,
        ));
    };
    let (owner, name) = request
        .target
        .repository_full_name
        .as_str()
        .split_once('/')
        .ok_or(ApiFault::InvalidRequest)?;
    let token = TokenRef::from_label(account_id.to_string());
    let context = MutationContext {
        account_id,
        principal: format!("user:{user_id}"),
        source,
    };
    let outcome = execute_mutation(
        &state.database,
        &state.provider,
        &state.ledger,
        &token,
        Some(credential.expose_secret()),
        &context,
        MutationRequest::Star {
            repository: RepositoryRef {
                provider_repository_id,
                owner: owner.to_owned(),
                name: name.to_owned(),
            },
            idempotency_key: request.idempotency_key.as_str().to_owned(),
        },
    )
    .await;
    let (provider_star, desired_backup) = match outcome {
        Ok(outcome) => match outcome.status {
            MutationStatus::Applied => (
                RepositoryProviderStarOutcome::Succeeded,
                RepositoryDesiredBackupOutcome::Accepted,
            ),
            MutationStatus::AlreadyApplied => (
                RepositoryProviderStarOutcome::AlreadyApplied,
                RepositoryDesiredBackupOutcome::AlreadyApplied,
            ),
            MutationStatus::Rejected { reason } => (
                RepositoryProviderStarOutcome::Refused {
                    reason: map_mutation_refusal(reason),
                },
                RepositoryDesiredBackupOutcome::Skipped {
                    reason: RepositoryActionSkipReason::PrerequisiteFailed,
                },
            ),
            MutationStatus::Failed { .. } => (
                RepositoryProviderStarOutcome::Failed {
                    reason: RepositoryActionFailureReason::ProviderUnavailable,
                },
                RepositoryDesiredBackupOutcome::Skipped {
                    reason: RepositoryActionSkipReason::PrerequisiteFailed,
                },
            ),
        },
        Err(MutationError::ProviderConfirmedPersistence { .. }) => (
            RepositoryProviderStarOutcome::Succeeded,
            RepositoryDesiredBackupOutcome::Failed {
                reason: RepositoryActionFailureReason::PolicyPublicationFailed,
            },
        ),
        Err(_) => {
            return Ok(star_component_failed(
                metadata,
                RepositoryActionFailureReason::DependencyUnavailable,
            ));
        }
    };
    Ok(RepositoryActionResult::new(
        metadata,
        provider_star,
        desired_backup,
    ))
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

fn star_component_failed(
    metadata: RepositoryMetadataOutcome,
    reason: RepositoryActionFailureReason,
) -> RepositoryActionResult {
    RepositoryActionResult::new(
        metadata,
        RepositoryProviderStarOutcome::Failed { reason },
        RepositoryDesiredBackupOutcome::Skipped {
            reason: RepositoryActionSkipReason::PrerequisiteFailed,
        },
    )
}

/// The fresh repository an action fetched with the caller's access, kept with that access so the
/// README is fetched through the same credential and rate-limit budget.
struct FetchedMetadata {
    fresh: FreshRepository,
    token: TokenRef,
    credential: Option<SecretString>,
}

/// Disconnects the account whose token a request carried when GitHub refused that token. The answer of the request does not depend
/// on it, and the next use of the token finds the same refusal.
async fn note_failure(
    state: &RepositoryApiState,
    account: Option<&EligibleAccount>,
    used_since: OffsetDateTime,
    error: &ProviderError,
) {
    let Some(account) = account else { return };
    if note_refused_token(&state.database, account.account_id, used_since, error)
        .await
        .is_err()
    {
        tracing::warn!("the state of an account could not be stored");
    }
}

async fn fetch_action_metadata(
    state: &RepositoryApiState,
    user_id: Uuid,
    request: &RepositoryActionRequest,
) -> Result<Result<FetchedMetadata, RepositoryActionResult>, ApiFault> {
    let account = eligible_account(state, user_id).await?;
    let used_since = OffsetDateTime::now_utc();
    let credential = match (&account, &state.credential_key) {
        (Some(account), Some(key)) => load_active_pat(&state.database, account.account_id, key)
            .await
            .ok(),
        _ => None,
    };
    let token_ref = TokenRef::from_label(account.as_ref().map_or_else(
        || format!("anonymous:{user_id}"),
        |account| account.account_id.to_string(),
    ));
    if state.ledger.acquire(&token_ref).is_err() {
        return Ok(Err(metadata_provider_failure(request.mode)));
    }
    let (owner, name) = repository_parts(&request.target.canonical_url)?;
    let reply = state
        .provider
        .fetch_repository(
            credential
                .as_ref()
                .map(secrecy::ExposeSecret::expose_secret),
            owner,
            name,
            None,
        )
        .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            note_failure(
                state,
                credential.as_ref().and(account.as_ref()),
                used_since,
                &error,
            )
            .await;
            return Ok(Err(metadata_provider_failure(request.mode)));
        }
    };
    state.ledger.observe(&token_ref, &reply.rate_limit);
    let FetchOutcome::Fresh(fresh) = reply.outcome else {
        return Ok(Err(metadata_provider_failure(request.mode)));
    };
    let numeric_matches = i64::try_from(request.target.github_repository_numeric_id.get())
        .is_ok_and(|expected| expected == fresh.body.provider_repository_id);
    let name_matches = fresh
        .body
        .full_name
        .eq_ignore_ascii_case(request.target.repository_full_name.as_str());
    if numeric_matches && name_matches {
        Ok(Ok(FetchedMetadata {
            fresh,
            token: token_ref,
            credential,
        }))
    } else {
        Ok(Err(target_changed_result(request.mode)))
    }
}

fn metadata_provider_failure(mode: RepositoryActionCapability) -> RepositoryActionResult {
    action_stopped_at_metadata(
        mode,
        RepositoryMetadataOutcome::Failed {
            reason: RepositoryActionFailureReason::ProviderUnavailable,
        },
    )
}

fn metadata_persistence_failure(mode: RepositoryActionCapability) -> RepositoryActionResult {
    action_stopped_at_metadata(
        mode,
        RepositoryMetadataOutcome::Failed {
            reason: RepositoryActionFailureReason::CatalogPersistenceFailed,
        },
    )
}

fn target_changed_result(mode: RepositoryActionCapability) -> RepositoryActionResult {
    action_stopped_at_metadata(
        mode,
        RepositoryMetadataOutcome::Refused {
            reason: RepositoryActionRefusalReason::TargetChanged,
        },
    )
}

fn action_stopped_at_metadata(
    mode: RepositoryActionCapability,
    metadata: RepositoryMetadataOutcome,
) -> RepositoryActionResult {
    RepositoryActionResult::new(
        metadata,
        RepositoryProviderStarOutcome::Skipped {
            reason: if mode == RepositoryActionCapability::Star {
                RepositoryActionSkipReason::PrerequisiteFailed
            } else {
                RepositoryActionSkipReason::NotApplicable
            },
        },
        RepositoryDesiredBackupOutcome::Skipped {
            reason: RepositoryActionSkipReason::PrerequisiteFailed,
        },
    )
}

fn validate_action_target(request: &RepositoryActionRequest) -> Result<(), ApiFault> {
    let (owner, name) = repository_parts(&request.target.canonical_url)?;
    let expected = format!("{owner}/{name}");
    if request
        .target
        .repository_full_name
        .as_str()
        .eq_ignore_ascii_case(&expected)
    {
        Ok(())
    } else {
        Err(ApiFault::InvalidRequest)
    }
}

async fn star_refusal(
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

fn refused_star_result(reason: RepositoryActionRefusalReason) -> RepositoryActionResult {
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

/// The one connected account of a user, and whether its token may star.
struct EligibleAccount {
    account_id: Uuid,
    may_star: bool,
}

async fn eligible_account(
    state: &RepositoryApiState,
    user_id: Uuid,
) -> Result<Option<EligibleAccount>, ApiFault> {
    let owner_ref = format!("user:{user_id}");
    let accounts = sqlx::query_as::<_, (Uuid, Vec<String>, Vec<String>)>(
        "select account_id, granted_scopes, unverified_permissions
         from github_catalog.github_accounts
         where owner_ref = $1 and status = 'connected'
         order by account_id",
    )
    .bind(owner_ref)
    .fetch_all(state.database.pool())
    .await
    .map_err(|_| ApiFault::Persistence)?;
    Ok(match accounts.as_slice() {
        [(account_id, granted, unverified)] => Some(EligibleAccount {
            account_id: *account_id,
            may_star: allows_star_write(granted, unverified),
        }),
        _ => None,
    })
}

fn map_preview(
    body: &ratatoskr_github_catalog::provider::ProviderRepositoryBody,
    account_id: Option<Uuid>,
) -> Result<RepositoryPreviewResponse, ApiFault> {
    let numeric_id = u64::try_from(body.provider_repository_id)
        .ok()
        .and_then(|value| GitHubRepositoryNumericId::new(value).ok())
        .ok_or(ApiFault::ProviderUnavailable)?;
    let full_name =
        RepositoryFullName::parse(&body.full_name).map_err(|_| ApiFault::ProviderUnavailable)?;
    let canonical_url =
        GitHubRepositoryUrl::parse(&format!("https://github.com/{}", body.full_name))
            .map_err(|_| ApiFault::ProviderUnavailable)?;
    let description = body
        .description
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(RepositoryDescription::parse)
        .transpose()
        .map_err(|_| ApiFault::ProviderUnavailable)?;
    let primary_language = body
        .language
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(RepositoryLanguage::parse)
        .transpose()
        .map_err(|_| ApiFault::ProviderUnavailable)?;
    let stargazer_count =
        u64::try_from(body.stargazers).map_err(|_| ApiFault::ProviderUnavailable)?;
    let account_ref = account_id
        .map(|id| GitHubAccountRef::parse(&format!("github-account:{id}")))
        .transpose()
        .map_err(|_| ApiFault::ProviderUnavailable)?;
    let mut available_actions = vec![
        RepositoryActionCapability::Metadata,
        RepositoryActionCapability::Track,
    ];
    if account_ref.is_some() {
        available_actions.push(RepositoryActionCapability::Star);
    }
    Ok(RepositoryPreviewResponse {
        target: RepositoryPreviewTarget {
            github_repository_numeric_id: numeric_id,
            repository_full_name: full_name,
            canonical_url,
        },
        description,
        stargazer_count,
        primary_language,
        account_ref,
        available_actions,
    })
}

pub(crate) fn authenticated_user(headers: &HeaderMap) -> Result<Uuid, ApiFault> {
    headers
        .get(USER_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or(ApiFault::Unauthenticated)
}

fn repository_parts(url: &GitHubRepositoryUrl) -> Result<(&str, &str), ApiFault> {
    url.as_str()
        .strip_prefix("https://github.com/")
        .and_then(|value| value.split_once('/'))
        .ok_or(ApiFault::InvalidRequest)
}

async fn no_store(request: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ApiFault {
    Unauthenticated,
    InvalidRequest,
    NotFound,
    AccountNotFound,
    ListNotFound,
    RateLimited,
    ProviderUnavailable,
    Persistence,
    IdempotencyConflict,
}

impl ApiFault {
    fn from_provider(error: &ProviderError) -> Self {
        match error {
            ProviderError::NotFound | ProviderError::Unauthorized => Self::NotFound,
            _ => Self::ProviderUnavailable,
        }
    }

    const fn status(self) -> StatusCode {
        match self {
            Self::Unauthenticated => StatusCode::UNAUTHORIZED,
            Self::InvalidRequest => StatusCode::BAD_REQUEST,
            Self::NotFound | Self::AccountNotFound | Self::ListNotFound => StatusCode::NOT_FOUND,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::ProviderUnavailable | Self::Persistence => StatusCode::SERVICE_UNAVAILABLE,
            Self::IdempotencyConflict => StatusCode::CONFLICT,
        }
    }

    const fn fields(self) -> (&'static str, &'static str, bool) {
        match self {
            Self::Unauthenticated => (
                "github.request.unauthenticated",
                "Authentication is required.",
                false,
            ),
            Self::InvalidRequest => (
                "github.request.invalid",
                "The repository request is invalid.",
                false,
            ),
            Self::NotFound => (
                "github.repository.not_found",
                "The repository is unavailable.",
                false,
            ),
            Self::AccountNotFound => (
                "github.account.not_found",
                "No GitHub account is connected.",
                false,
            ),
            Self::ListNotFound => (
                "github.list.not_found",
                "The star list is unavailable.",
                false,
            ),
            Self::RateLimited => (
                "github.provider.rate_limited",
                "GitHub is temporarily rate limited.",
                true,
            ),
            Self::ProviderUnavailable => (
                "github.provider.unavailable",
                "GitHub is temporarily unavailable.",
                true,
            ),
            Self::Persistence => (
                "github.catalog.unavailable",
                "The GitHub catalog is temporarily unavailable.",
                true,
            ),
            Self::IdempotencyConflict => (
                "github.action.idempotency_conflict",
                "The repository action key conflicts with another request.",
                false,
            ),
        }
    }
}

impl IntoResponse for ApiFault {
    fn into_response(self) -> Response {
        let (code, message, retryable) = self.fields();
        match (ErrorCode::parse(code), SafeMessage::parse(message)) {
            (Ok(code), Ok(message)) => (
                self.status(),
                Json(ErrorEnvelope::new(code, message, retryable)),
            )
                .into_response(),
            _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}
