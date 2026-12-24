//! Acceptance of the synchronization commands that the platform scheduler publishes.
//!
//! A scan can outlast the acknowledgement wait of the bus by minutes, and by an hour when it waits
//! for the rate limit. So a delivery is only validated and queued here, in one transaction with its
//! inbox row and its operation report, and [`crate::run_next_sync_command`] does the work later.

use ratatoskr_event_envelope::{CommandEnvelope, CommandPayload as _};
use ratatoskr_github_contracts::{GitHubSyncMode, GitHubSyncRequested};
use ratatoskr_identifiers::OperationId;
use ratatoskr_operation_contracts::OperationStatus;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::database::PersistenceError;
use crate::envelopes::{EnvelopeBuildError, Report, enqueue_operation_report};

/// The only producer of the command.
const PRODUCER: &str = "ratatoskr-platform";

/// What the delivery of one command changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptedSyncCommand {
    /// The command waits for [`crate::run_next_sync_command`].
    Queued,
    /// The command cannot run. Its operation was reported as failed.
    Refused,
}

/// A failure to accept or to run a command.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SyncCommandError {
    /// The envelope does not name a command, an owner and an operation, so nobody can be told.
    #[error("command envelope is invalid: {0}")]
    Invalid(&'static str),
    /// Persistence failed.
    #[error(transparent)]
    Persistence(#[from] PersistenceError),
    /// An operation report could not be built.
    #[error("the operation report could not be built")]
    Report,
}

impl From<EnvelopeBuildError> for SyncCommandError {
    fn from(_: EnvelopeBuildError) -> Self {
        Self::Report
    }
}

/// The members that every refusal and every report needs.
struct Request {
    command_id: Uuid,
    operation_id: Uuid,
    owner_ref: String,
    /// `None` when the payload is not the contract's.
    mode: Option<&'static str>,
}

/// Validates one delivered command and queues it, or reports its operation as failed.
///
/// The owner in the envelope decides the account, because an owner has at most one. Everything
/// happens in the transaction of the caller, which also holds the inbox row of the message.
///
/// # Errors
///
/// Returns [`SyncCommandError::Invalid`] when the envelope is unusable and no row was written, and
/// another [`SyncCommandError`] when the command could not be stored.
pub async fn accept_sync_command(
    connection: &mut PgConnection,
    envelope: &[u8],
) -> Result<AcceptedSyncCommand, SyncCommandError> {
    let command = parse(envelope)?;
    let account: Option<(Uuid, String)> = sqlx::query_as(
        "select account_id, status from github_catalog.github_accounts
         where owner_ref = $1 and status <> 'revoked'",
    )
    .bind(&command.owner_ref)
    .fetch_optional(&mut *connection)
    .await
    .map_err(PersistenceError::Query)?;
    let (accepted, report) = match (command.mode, account) {
        (None, _) => (AcceptedSyncCommand::Refused, Report::CommandInvalid),
        (Some(_), None) => (AcceptedSyncCommand::Refused, Report::AccountNotConnected),
        (Some(_), Some((_, status))) if status != "connected" => (
            AcceptedSyncCommand::Refused,
            Report::ReauthorizationRequired,
        ),
        (Some(mode), Some((account_id, _))) => {
            sqlx::query(
                "insert into github_catalog.pending_sync_commands
                     (command_id, account_id, operation_id, mode)
                 values ($1, $2, $3, $4)",
            )
            .bind(command.command_id)
            .bind(account_id)
            .bind(command.operation_id)
            .bind(mode)
            .execute(&mut *connection)
            .await
            .map_err(PersistenceError::Query)?;
            (
                AcceptedSyncCommand::Queued,
                Report::Progress(OperationStatus::Queued, None),
            )
        }
    };
    enqueue_operation_report(connection, &command.owner_ref, command.operation_id, report).await?;
    Ok(accepted)
}

fn parse(bytes: &[u8]) -> Result<Request, SyncCommandError> {
    let envelope = CommandEnvelope::from_json(bytes)
        .map_err(|_| SyncCommandError::Invalid("it is not a command envelope"))?;
    if envelope.command_type.to_wire() != GitHubSyncRequested::COMMAND_TYPE {
        return Err(SyncCommandError::Invalid("command_type is not a sync"));
    }
    if envelope.producer.as_str() != PRODUCER {
        return Err(SyncCommandError::Invalid("producer is not Platform"));
    }
    let operation = OperationId::try_from(&envelope.aggregate_id)
        .map_err(|_| SyncCommandError::Invalid("aggregate_id is not an operation"))?;
    let tenant = envelope
        .tenant_id
        .ok_or(SyncCommandError::Invalid("tenant_id is missing"))?;
    Ok(Request {
        command_id: envelope.command_id.0,
        operation_id: operation.0,
        owner_ref: tenant.to_string(),
        // The contract refuses an unknown member and has no default mode. A schedule row is typed by
        // hand, so a mistake in it is reported to the operation where the operator can see it.
        mode: envelope
            .payload_as::<GitHubSyncRequested>()
            .ok()
            .map(|command| match command.mode {
                GitHubSyncMode::Incremental => "incremental",
                GitHubSyncMode::Full => "full",
            }),
    })
}
