//! Acceptance of the synchronization commands that the platform scheduler publishes.
//!
//! A scan can outlast the acknowledgement wait of the bus by minutes, and by an hour when it waits
//! for the rate limit. So a delivery is only validated and queued here, in one transaction with its
//! inbox row and its operation report, and [`crate::run_next_sync_command`] does the work later.

use ratatoskr_operation_contracts::OperationStatus;
use serde_json::Value;
use uuid::Uuid;

use crate::database::{Database, PersistenceError};
use crate::envelopes::{EnvelopeBuildError, Report, enqueue_operation_report};

/// The contract type of the command; Platform publishes it to `cmd.` plus this name.
const SYNC_REQUESTED_TYPE: &str = "github.sync.requested.v1";

/// What the delivery of one command changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptedSyncCommand {
    /// The command waits for [`crate::run_next_sync_command`].
    Queued,
    /// The command id is already recorded; nothing changed.
    Duplicate,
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
    raw: Value,
    command_id: Uuid,
    operation_id: Uuid,
    owner_ref: String,
}

/// Validates one delivered command and queues it, or reports its operation as failed.
///
/// The owner in the envelope decides the account, because an owner has at most one. Everything
/// commits together, so the caller may acknowledge the delivery as soon as this returns.
///
/// # Errors
///
/// Returns [`SyncCommandError::Invalid`] when the envelope is unusable and no row was written, and
/// another [`SyncCommandError`] when the command could not be stored.
pub async fn accept_sync_command(
    database: &Database,
    envelope: &[u8],
) -> Result<AcceptedSyncCommand, SyncCommandError> {
    let command = parse(envelope)?;
    let mut transaction = database
        .pool()
        .begin()
        .await
        .map_err(PersistenceError::Query)?;
    let claimed = sqlx::query(
        "insert into github_catalog.inbox_events (message_id, subject, payload, consumed_at)
         values ($1, $2, $3, now())
         on conflict (message_id) do nothing",
    )
    .bind(command.command_id)
    .bind(SYNC_REQUESTED_TYPE)
    .bind(&command.raw)
    .execute(&mut *transaction)
    .await
    .map_err(PersistenceError::Query)?
    .rows_affected();
    if claimed == 0 {
        return Ok(AcceptedSyncCommand::Duplicate);
    }

    let account_id: Option<Uuid> = sqlx::query_scalar(
        "select account_id from github_catalog.github_accounts
         where owner_ref = $1 and status = 'connected'",
    )
    .bind(&command.owner_ref)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(PersistenceError::Query)?;
    let (accepted, report) = match (requested_mode(&command.raw), account_id) {
        (None, _) => (AcceptedSyncCommand::Refused, Report::CommandInvalid),
        (Some(_), None) => (AcceptedSyncCommand::Refused, Report::AccountNotConnected),
        (Some(mode), Some(account_id)) => {
            sqlx::query(
                "insert into github_catalog.pending_sync_commands
                     (command_id, account_id, operation_id, mode)
                 values ($1, $2, $3, $4)",
            )
            .bind(command.command_id)
            .bind(account_id)
            .bind(command.operation_id)
            .bind(mode)
            .execute(&mut *transaction)
            .await
            .map_err(PersistenceError::Query)?;
            (
                AcceptedSyncCommand::Queued,
                Report::Progress(OperationStatus::Queued, None),
            )
        }
    };
    enqueue_operation_report(
        &mut transaction,
        &command.owner_ref,
        command.operation_id,
        report,
    )
    .await?;
    transaction
        .commit()
        .await
        .map_err(PersistenceError::Query)?;
    Ok(accepted)
}

fn parse(envelope: &[u8]) -> Result<Request, SyncCommandError> {
    let raw: Value = serde_json::from_slice(envelope)
        .map_err(|_| SyncCommandError::Invalid("the envelope is not valid JSON"))?;
    if text(&raw, "command_type") != Some(SYNC_REQUESTED_TYPE) {
        return Err(SyncCommandError::Invalid("command_type is not a sync"));
    }
    let command_id =
        uuid(&raw, "command_id").ok_or(SyncCommandError::Invalid("command_id is not a UUID"))?;
    let operation_id = uuid(&raw, "operation_id")
        .ok_or(SyncCommandError::Invalid("operation_id is not a UUID"))?;
    let owner = text(&raw, "tenant_id")
        .and_then(|tenant| tenant.strip_prefix("user:"))
        .and_then(|user| Uuid::parse_str(user).ok())
        .ok_or(SyncCommandError::Invalid("tenant_id is not user:<uuid>"))?;
    Ok(Request {
        raw,
        command_id,
        operation_id,
        owner_ref: format!("user:{owner}"),
    })
}

fn text<'a>(envelope: &'a Value, member: &str) -> Option<&'a str> {
    envelope.get(member).and_then(Value::as_str)
}

fn uuid(envelope: &Value, member: &str) -> Option<Uuid> {
    Uuid::parse_str(text(envelope, member)?).ok()
}

/// The scan mode, or `None` when the payload has another member or another value. A schedule row is
/// typed by hand, so an unknown member is refused where the operator can see it.
fn requested_mode(envelope: &Value) -> Option<&'static str> {
    let payload = envelope.get("payload")?.as_object()?;
    if payload.keys().any(|member| member != "mode") {
        return None;
    }
    match payload.get("mode") {
        None => Some("incremental"),
        Some(mode) => match mode.as_str()? {
            "incremental" => Some("incremental"),
            "full" => Some("full"),
            _ => None,
        },
    }
}
