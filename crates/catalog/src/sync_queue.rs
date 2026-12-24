//! Execution of the accepted synchronization commands, one at a time.
//!
//! Every change of a queued command commits together with its operation report. A command that is
//! interrupted at any point stays queued, and the scans resume from their own checkpoints. One
//! process runs the queue: two at once would scan the same run twice.

use std::time::{Duration, SystemTime};

use ratatoskr_operation_contracts::OperationStatus;
use sqlx::Row as _;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::commands::SyncCommandError;
use crate::credentials::{CredentialError, CredentialKey, load_active_pat};
use crate::database::{Database, PersistenceError};
use crate::envelopes::{Report, SyncStage, enqueue_operation_report};
use crate::incremental::{IncrementalScanOutcome, run_incremental_scan};
use crate::provider::{GithubApi, ReqwestGithubApi};
use crate::rate_limit::{RateLimitLedger, TokenRef};
use crate::reauthorization::{needs_new_token, note_failed_run};
use crate::snapshot::{FullSnapshotOutcome, run_full_snapshot};
use crate::star_lists::{StarListSnapshotOutcome, run_star_list_snapshot};

/// The internal failure that ends a command; the earlier ones retry it.
const MAX_FAILED_ATTEMPTS: i32 = 5;
/// The wait after the first internal failure. It doubles with each further one.
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(30);

/// What one call of [`run_next_sync_command`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStep {
    /// No command is due, or its owner was erased while it ran.
    Idle,
    /// The command waits for the rate limit or for a retry after an internal failure.
    Waiting {
        /// The command that waits.
        command_id: Uuid,
    },
    /// The command ended, and its operation has a terminal report.
    Finished {
        /// The command that ended.
        command_id: Uuid,
        /// The terminal status of the operation.
        status: OperationStatus,
    },
}

struct Pending {
    command_id: Uuid,
    account_id: Uuid,
    owner_ref: String,
    operation_id: Uuid,
    mode: String,
    started: bool,
    stars_succeeded: Option<bool>,
    failed_attempts: i32,
}

/// How one of the two scans ended.
enum Scan {
    Succeeded,
    Failed(Uuid),
    Paused(SystemTime),
}

/// A scan failed inside this service, not at GitHub. The class is safe to log.
struct InternalFailure(&'static str);

const STATE_NOT_STORED: InternalFailure = InternalFailure("account_state");

/// Runs the oldest due command until it ends or has to wait.
///
/// # Errors
///
/// Returns [`SyncCommandError`] when the state of the command could not be stored.
pub async fn run_next_sync_command(
    database: &Database,
    github: &ReqwestGithubApi,
    key: Option<&CredentialKey>,
    ledger: &RateLimitLedger,
) -> Result<SyncStep, SyncCommandError> {
    let Some(mut command) = next_due(database).await? else {
        return Ok(SyncStep::Idle);
    };
    if !command.started
        && !change(
            database,
            &command,
            Change::Start,
            Report::Progress(OperationStatus::Running, Some(SyncStage::Stars)),
        )
        .await?
    {
        return Ok(SyncStep::Idle);
    }
    let Some(key) = key else {
        return finish(database, &command, Report::CredentialUnavailable).await;
    };
    // Taken before the token, so that a token that is stored later is not mistaken for this one.
    let used_since = OffsetDateTime::now_utc();
    let credential = match load_active_pat(database, command.account_id, key).await {
        Ok(credential) => credential,
        Err(CredentialError::Persistence(error)) => return Err(error.into()),
        Err(_) => {
            let report = if needs_new_token(database, command.account_id).await? {
                Report::ReauthorizationRequired
            } else {
                Report::CredentialUnavailable
            };
            return finish(database, &command, report).await;
        }
    };
    let gateway = github.clone().authenticated(credential);
    let token = TokenRef::from_label(command.account_id.to_string());

    let stars_succeeded = if let Some(succeeded) = command.stars_succeeded {
        succeeded
    } else {
        let succeeded = match scan_stars(database, &gateway, ledger, &token, &mut command).await {
            Ok(Scan::Succeeded) => true,
            Ok(Scan::Failed(run_id)) => {
                match note_failed_run(database, command.account_id, used_since, run_id).await {
                    Ok(true) => {
                        return finish(database, &command, Report::ReauthorizationRequired).await;
                    }
                    Ok(false) => false,
                    Err(_) => return retry(database, &command, &STATE_NOT_STORED).await,
                }
            }
            Ok(Scan::Paused(until)) => return wait_for_budget(database, &command, until).await,
            Err(failure) => return retry(database, &command, &failure).await,
        };
        if !change(
            database,
            &command,
            Change::StarsEnded(succeeded),
            Report::Progress(OperationStatus::Running, Some(SyncStage::StarLists)),
        )
        .await?
        {
            return Ok(SyncStep::Idle);
        }
        succeeded
    };

    // The lists are an authority of their own, so they are scanned also when the stars failed.
    let lists = match run_star_list_snapshot(database, &gateway, ledger, &token, command.account_id)
        .await
    {
        Ok(StarListSnapshotOutcome::Completed { .. }) => true,
        Ok(StarListSnapshotOutcome::Failed { run_id }) => {
            if note_failed_run(database, command.account_id, used_since, run_id)
                .await
                .is_err()
            {
                return retry(database, &command, &STATE_NOT_STORED).await;
            }
            false
        }
        Ok(StarListSnapshotOutcome::Paused { retry_at, .. }) => {
            return wait_for_budget(database, &command, retry_at).await;
        }
        Err(_) => return retry(database, &command, &InternalFailure("star_lists")).await,
    };
    let report = match (stars_succeeded, lists) {
        (true, true) => Report::Succeeded,
        (true, false) => Report::StarListsFailed,
        (false, true) => Report::StarsFailed,
        (false, false) => Report::ProviderFailed,
    };
    finish(database, &command, report).await
}

async fn next_due(database: &Database) -> Result<Option<Pending>, PersistenceError> {
    sqlx::query(
        "select command.command_id, command.account_id, account.owner_ref, command.operation_id,
                command.mode, command.started_at is not null as started, command.stars_succeeded,
                command.failed_attempts
         from github_catalog.pending_sync_commands command
         join github_catalog.github_accounts account on account.account_id = command.account_id
         where command.next_attempt_at <= now()
         order by command.accepted_at, command.command_id
         limit 1",
    )
    .try_map(|row: sqlx::postgres::PgRow| {
        Ok(Pending {
            command_id: row.try_get("command_id")?,
            account_id: row.try_get("account_id")?,
            owner_ref: row.try_get("owner_ref")?,
            operation_id: row.try_get("operation_id")?,
            mode: row.try_get("mode")?,
            started: row.try_get("started")?,
            stars_succeeded: row.try_get("stars_succeeded")?,
            failed_attempts: row.try_get("failed_attempts")?,
        })
    })
    .fetch_optional(database.pool())
    .await
    .map_err(PersistenceError::Query)
}

/// Runs the star scan of the requested mode. An incremental scan that finds an ordering gap turns
/// the command into a full one, so a pause in the full snapshot does not repeat the gap.
async fn scan_stars<G: GithubApi>(
    database: &Database,
    gateway: &G,
    ledger: &RateLimitLedger,
    token: &TokenRef,
    command: &mut Pending,
) -> Result<Scan, InternalFailure> {
    if command.mode == "incremental" {
        match run_incremental_scan(database, gateway, ledger, token, command.account_id)
            .await
            .map_err(|_| InternalFailure("incremental"))?
        {
            IncrementalScanOutcome::Completed { .. } => return Ok(Scan::Succeeded),
            IncrementalScanOutcome::Failed { run_id } => return Ok(Scan::Failed(run_id)),
            IncrementalScanOutcome::Paused { retry_at, .. } => return Ok(Scan::Paused(retry_at)),
            IncrementalScanOutcome::DeferredToFull(outcome) => return Ok(full_scan(&outcome)),
            IncrementalScanOutcome::GapDetected { .. } => {
                sqlx::query(
                    "update github_catalog.pending_sync_commands set mode = 'full'
                     where command_id = $1",
                )
                .bind(command.command_id)
                .execute(database.pool())
                .await
                .map_err(|_| InternalFailure("mode"))?;
                "full".clone_into(&mut command.mode);
            }
        }
    }
    run_full_snapshot(database, gateway, ledger, token, command.account_id)
        .await
        .map(|outcome| full_scan(&outcome))
        .map_err(|_| InternalFailure("full"))
}

const fn full_scan(outcome: &FullSnapshotOutcome) -> Scan {
    match outcome {
        FullSnapshotOutcome::Completed { .. } => Scan::Succeeded,
        FullSnapshotOutcome::Failed { run_id } => Scan::Failed(*run_id),
        FullSnapshotOutcome::Paused { retry_at, .. } => Scan::Paused(*retry_at),
    }
}

async fn wait_for_budget(
    database: &Database,
    command: &Pending,
    until: SystemTime,
) -> Result<SyncStep, SyncCommandError> {
    let kept = change(
        database,
        command,
        Change::WaitUntil(until.into()),
        Report::Progress(
            OperationStatus::Running,
            Some(SyncStage::WaitingForRateLimit),
        ),
    )
    .await?;
    Ok(waiting(command, kept))
}

async fn retry(
    database: &Database,
    command: &Pending,
    failure: &InternalFailure,
) -> Result<SyncStep, SyncCommandError> {
    let failed_attempts = command.failed_attempts.saturating_add(1);
    tracing::warn!(
        class = failure.0,
        failed_attempts,
        "a sync command failed inside the service"
    );
    if failed_attempts >= MAX_FAILED_ATTEMPTS {
        return finish(database, command, Report::InternalError).await;
    }
    let doublings = u32::try_from(command.failed_attempts).unwrap_or_default();
    let delay = FIRST_RETRY_DELAY.saturating_mul(2_u32.saturating_pow(doublings));
    let retried = sqlx::query(
        "update github_catalog.pending_sync_commands
         set failed_attempts = $2, next_attempt_at = now() + make_interval(secs => $3)
         where command_id = $1",
    )
    .bind(command.command_id)
    .bind(failed_attempts)
    .bind(delay.as_secs_f64())
    .execute(database.pool())
    .await
    .map_err(PersistenceError::Query)?
    .rows_affected();
    Ok(waiting(command, retried > 0))
}

const fn waiting(command: &Pending, kept: bool) -> SyncStep {
    if kept {
        SyncStep::Waiting {
            command_id: command.command_id,
        }
    } else {
        SyncStep::Idle
    }
}

async fn finish(
    database: &Database,
    command: &Pending,
    report: Report,
) -> Result<SyncStep, SyncCommandError> {
    if !change(database, command, Change::Finish, report).await? {
        return Ok(SyncStep::Idle);
    }
    Ok(SyncStep::Finished {
        command_id: command.command_id,
        status: report.status(),
    })
}

enum Change {
    Start,
    StarsEnded(bool),
    WaitUntil(OffsetDateTime),
    Finish,
}

/// Applies one change of a command together with its report. `false` means that the command is gone,
/// because its owner was erased, and that nothing was written.
async fn change(
    database: &Database,
    command: &Pending,
    change: Change,
    report: Report,
) -> Result<bool, SyncCommandError> {
    let mut transaction = database
        .pool()
        .begin()
        .await
        .map_err(PersistenceError::Query)?;
    let query = match change {
        Change::Start => sqlx::query(
            "update github_catalog.pending_sync_commands set started_at = now()
             where command_id = $1",
        )
        .bind(command.command_id),
        Change::StarsEnded(succeeded) => sqlx::query(
            "update github_catalog.pending_sync_commands set stars_succeeded = $2
             where command_id = $1",
        )
        .bind(command.command_id)
        .bind(succeeded),
        Change::WaitUntil(until) => sqlx::query(
            "update github_catalog.pending_sync_commands set next_attempt_at = $2
             where command_id = $1",
        )
        .bind(command.command_id)
        .bind(until),
        Change::Finish => {
            sqlx::query("delete from github_catalog.pending_sync_commands where command_id = $1")
                .bind(command.command_id)
        }
    };
    let changed = query
        .execute(&mut *transaction)
        .await
        .map_err(PersistenceError::Query)?
        .rows_affected();
    if changed == 0 {
        return Ok(false);
    }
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
    Ok(true)
}
