//! Complete bus envelopes for the two producers' outbox rows (XR-021 CONTRACTS.md S02 and S09).
//!
//! An outbox message holds the whole canonical envelope, never a bare payload. Its identity and its
//! subject come from the envelope.

use ratatoskr_backup_contracts::{DesiredBackupPolicy, VaultBackupPolicyApplyRequested};
use ratatoskr_error_contracts::{ErrorCode, ErrorEnvelope, WarningEnvelope};
use ratatoskr_event_envelope::{
    CommandEnvelope, CommandPayload as _, EnvelopeSchemaVersion, EventEnvelope, EventPayload,
    EventType, ProducerName,
};
use ratatoskr_github_contracts::RepositoryAnalysisRequested;
use ratatoskr_identifiers::{
    CommandId, EntityRef, EventId, Extensions, OperationId, SafeMessage, TenantRef, WireTimestamp,
};
use ratatoskr_operation_contracts::{
    OperationReported, OperationStage, OperationStatus, PlatformScheduleRegistrationRequested,
};
use ratatoskr_service_runtime::OutboxMessage;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::commands::SyncCommandError;
use crate::messaging::enqueue;

pub(crate) const PRODUCER: &str = "ratatoskr-github";

/// A contract value that could not be formed into an envelope.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EnvelopeBuildError {
    /// An identity or reference violated the published identifier contract.
    #[error("an envelope identity violates the published contract")]
    Identity,
    /// The envelope could not be serialized for the outbox.
    #[error("the envelope could not be serialized")]
    Encode(#[source] serde_json::Error),
}

/// Wraps a repository analysis request in its event envelope.
pub(crate) fn analysis_requested_envelope(
    event_id: Uuid,
    request: &RepositoryAnalysisRequested,
) -> Result<OutboxMessage, EnvelopeBuildError> {
    owner_event_envelope(
        event_id,
        RepositoryAnalysisRequested::event_type(),
        EntityRef::parse(&format!("repository:{}", request.repository_id))
            .map_err(|_| EnvelopeBuildError::Identity)?,
        EntityRef::parse(&format!("repository_analysis:{}", request.request_id))
            .map_err(|_| EnvelopeBuildError::Identity)?,
        request.owner,
        request,
    )
}

/// Wraps a fact about one owner in its event envelope.
pub(crate) fn owner_event_envelope<P: EventPayload>(
    event_id: Uuid,
    event_type: EventType,
    aggregate_id: EntityRef,
    correlation_id: EntityRef,
    owner: TenantRef,
    payload: &P,
) -> Result<OutboxMessage, EnvelopeBuildError> {
    let mut envelope = EventEnvelope {
        event_id: EventId(event_id),
        event_type,
        occurred_at: WireTimestamp::now(),
        producer: ProducerName::parse(PRODUCER).map_err(|_| EnvelopeBuildError::Identity)?,
        aggregate_id,
        correlation_id,
        causation_id: None,
        tenant_id: Some(owner),
        schema_version: EnvelopeSchemaVersion::CURRENT,
        payload: serde_json::Map::new(),
        extensions: Extensions::default(),
    };
    envelope
        .set_payload(payload)
        .map_err(|_| EnvelopeBuildError::Identity)?;
    OutboxMessage::event(&envelope).map_err(EnvelopeBuildError::Encode)
}

/// Wraps one desired policy version in the catalog-wide command envelope.
pub(crate) fn backup_policy_apply_envelope(
    command_id: Uuid,
    policy: DesiredBackupPolicy,
) -> Result<OutboxMessage, EnvelopeBuildError> {
    let version_ref = EntityRef::parse(&format!("backup_policy:{}", policy.policy_version))
        .map_err(|_| EnvelopeBuildError::Identity)?;
    let mut envelope = CommandEnvelope {
        command_id: CommandId(command_id),
        command_type: VaultBackupPolicyApplyRequested::command_type(),
        issued_at: WireTimestamp::now(),
        producer: ProducerName::parse(PRODUCER).map_err(|_| EnvelopeBuildError::Identity)?,
        aggregate_id: version_ref.clone(),
        correlation_id: version_ref,
        causation_id: None,
        tenant_id: None,
        schema_version: EnvelopeSchemaVersion::CURRENT,
        payload: serde_json::Map::new(),
        extensions: Extensions::default(),
    };
    envelope
        .set_payload(&VaultBackupPolicyApplyRequested {
            policy,
            extensions: Extensions::default(),
        })
        .map_err(|_| EnvelopeBuildError::Identity)?;
    OutboxMessage::command(&envelope).map_err(EnvelopeBuildError::Encode)
}

/// Wraps the registration of one schedule of `owner` in its command envelope.
pub(crate) fn schedule_registration_envelope(
    command_id: Uuid,
    owner: TenantRef,
    registration: &PlatformScheduleRegistrationRequested,
) -> Result<OutboxMessage, EnvelopeBuildError> {
    let reference =
        |value: String| EntityRef::parse(&value).map_err(|_| EnvelopeBuildError::Identity);
    let mut envelope = CommandEnvelope {
        command_id: CommandId(command_id),
        command_type: PlatformScheduleRegistrationRequested::command_type(),
        issued_at: WireTimestamp::now(),
        producer: ProducerName::parse(PRODUCER).map_err(|_| EnvelopeBuildError::Identity)?,
        aggregate_id: reference(format!(
            "schedule-registration:{PRODUCER}.{}",
            registration.name
        ))?,
        correlation_id: reference(format!("command:{command_id}"))?,
        causation_id: None,
        tenant_id: Some(owner),
        schema_version: EnvelopeSchemaVersion::CURRENT,
        payload: serde_json::Map::new(),
        extensions: Extensions::default(),
    };
    envelope
        .set_payload(registration)
        .map_err(|_| EnvelopeBuildError::Identity)?;
    OutboxMessage::command(&envelope).map_err(EnvelopeBuildError::Encode)
}

/// The phase of a running synchronization.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SyncStage {
    Stars,
    StarLists,
    WaitingForRateLimit,
}

impl SyncStage {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Stars => "stars",
            Self::StarLists => "star_lists",
            Self::WaitingForRateLimit => "waiting_for_rate_limit",
        }
    }
}

/// What the operation of a sync command is told.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Report {
    Progress(OperationStatus, Option<SyncStage>),
    Succeeded,
    StarsFailed,
    StarListsFailed,
    ProviderFailed,
    CredentialUnavailable,
    ReauthorizationRequired,
    InternalError,
    AccountNotConnected,
    CommandInvalid,
}

impl Report {
    pub(crate) const fn status(self) -> OperationStatus {
        match self {
            Self::Progress(status, _) => status,
            Self::Succeeded => OperationStatus::Succeeded,
            Self::StarsFailed | Self::StarListsFailed => OperationStatus::PartiallySucceeded,
            Self::ProviderFailed
            | Self::CredentialUnavailable
            | Self::ReauthorizationRequired
            | Self::InternalError
            | Self::AccountNotConnected
            | Self::CommandInvalid => OperationStatus::Failed,
        }
    }

    /// The stable code, the message for the owner, and whether the same command can succeed later.
    const fn problem(self) -> Option<(&'static str, &'static str, bool)> {
        match self {
            Self::Progress(..) | Self::Succeeded => None,
            Self::StarsFailed => Some((
                "github.sync.stars_failed",
                "GitHub did not return the complete list of stars. The star lists were updated.",
                true,
            )),
            Self::StarListsFailed => Some((
                "github.sync.star_lists_failed",
                "GitHub did not return the complete star lists. The stars were updated.",
                true,
            )),
            Self::ProviderFailed => Some((
                "github.sync.provider_failed",
                "GitHub returned neither the stars nor the star lists. Check the token if this repeats.",
                true,
            )),
            Self::CredentialUnavailable => Some((
                "github.sync.credential_unavailable",
                "The GitHub account has no usable token. Connect it again.",
                false,
            )),
            Self::ReauthorizationRequired => Some((
                "github.sync.reauthorization_required",
                "GitHub no longer accepts the token of this account. Replace the token.",
                false,
            )),
            Self::InternalError => Some((
                "github.sync.internal_error",
                "The synchronization failed inside Ratatoskr.",
                true,
            )),
            Self::AccountNotConnected => Some((
                "github.sync.account_not_connected",
                "No connected GitHub account belongs to this user.",
                false,
            )),
            Self::CommandInvalid => Some((
                "github.sync.command_invalid",
                "The synchronization request has a payload that is not supported.",
                false,
            )),
        }
    }

    fn payload(self, operation_id: Uuid) -> Result<OperationReported, EnvelopeBuildError> {
        let mut payload = OperationReported {
            operation_id: OperationId(operation_id),
            status: self.status(),
            stage: None,
            progress_percent: None,
            results: Vec::new(),
            error: None,
            warnings: Vec::new(),
            extensions: Extensions::new(),
        };
        if let Self::Progress(_, Some(stage)) = self {
            payload.stage = Some(
                OperationStage::parse(stage.as_str()).map_err(|_| EnvelopeBuildError::Identity)?,
            );
        }
        if let Some((code, message, retryable)) = self.problem() {
            let code = ErrorCode::parse(code).map_err(|_| EnvelopeBuildError::Identity)?;
            let message = SafeMessage::parse(message).map_err(|_| EnvelopeBuildError::Identity)?;
            if payload.status == OperationStatus::Failed {
                payload.error = Some(ErrorEnvelope::new(code, message, retryable));
            } else {
                payload.warnings.push(WarningEnvelope {
                    code,
                    message,
                    field_path: None,
                    extensions: Extensions::new(),
                });
            }
        }
        payload
            .validate()
            .map_err(|_| EnvelopeBuildError::Identity)?;
        Ok(payload)
    }
}

/// Stores one report about the operation of `owner_ref` in the outbox.
pub(crate) async fn enqueue_operation_report(
    connection: &mut PgConnection,
    owner_ref: &str,
    operation_id: Uuid,
    report: Report,
) -> Result<(), SyncCommandError> {
    let message = operation_reported_envelope(Uuid::now_v7(), owner_ref, operation_id, report)?;
    enqueue(connection, &message).await?;
    Ok(())
}

fn operation_reported_envelope(
    event_id: Uuid,
    owner_ref: &str,
    operation_id: Uuid,
    report: Report,
) -> Result<OutboxMessage, EnvelopeBuildError> {
    let operation = EntityRef::parse(&format!("operation:{operation_id}"))
        .map_err(|_| EnvelopeBuildError::Identity)?;
    owner_event_envelope(
        event_id,
        OperationReported::event_type(),
        operation.clone(),
        operation,
        TenantRef::parse(owner_ref).map_err(|_| EnvelopeBuildError::Identity)?,
        &report.payload(operation_id)?,
    )
}
