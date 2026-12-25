//! The registration of the sync schedules with Platform's scheduler.
//!
//! The schedules belong to the user and not to the account: one sync command covers every connected
//! account of its user. Platform keeps one schedule for each pair of service and name, and it sends
//! no answer, so the registration is repeated, and a repetition changes nothing there.

use ratatoskr_event_envelope::CommandPayload as _;
use ratatoskr_github_contracts::GitHubSyncRequested;
use ratatoskr_identifiers::{Extensions, TenantRef};
use ratatoskr_operation_contracts::{
    OperationKind, PlatformScheduleRegistrationRequested, ScheduleCronExpression,
    ScheduleRegistrationLabel,
};
use ratatoskr_service_runtime::OutboxMessage;
use uuid::Uuid;

use crate::envelopes::{EnvelopeBuildError, PRODUCER, schedule_registration_envelope};
use crate::messaging::enqueue;
use crate::{Database, PersistenceError};

const OPERATION_KIND: &str = "github.sync";

/// One of the two schedules that each user has.
struct SyncSchedule {
    /// The start of the name; the user id follows.
    name: &'static str,
    mode: &'static str,
    /// Five fields in UTC.
    cron: &'static str,
}

const SCHEDULES: [SyncSchedule; 2] = [
    SyncSchedule {
        name: "incremental-sync",
        mode: "incremental",
        cron: "*/5 * * * *",
    },
    SyncSchedule {
        name: "full-sync",
        mode: "full",
        cron: "30 4 * * *",
    },
];

/// Registers the schedules of every user who has an account, with the state of the account.
///
/// # Errors
///
/// Returns [`PersistenceError`] when an account cannot be read or a message cannot be queued.
pub async fn register_sync_schedules(database: &Database) -> Result<(), PersistenceError> {
    let owners: Vec<String> = sqlx::query_scalar(
        "select distinct owner_ref from github_catalog.github_accounts
         where owner_ref like 'user:%' order by owner_ref",
    )
    .fetch_all(database.pool())
    .await
    .map_err(PersistenceError::Query)?;
    for owner_ref in owners {
        let mut transaction = database
            .pool()
            .begin()
            .await
            .map_err(PersistenceError::Query)?;
        // A refused token and a reconnect hold the same row, so the state cannot change before the
        // commit. An owner who was erased in the meantime has no row.
        let accounts = sqlx::query(
            "select account_id from github_catalog.github_accounts
             where owner_ref = $1 order by account_id for update",
        )
        .bind(&owner_ref)
        .fetch_all(&mut *transaction)
        .await
        .map_err(PersistenceError::Query)?;
        if !accounts.is_empty() {
            register_in_tx(&mut transaction, &owner_ref).await?;
        }
        transaction
            .commit()
            .await
            .map_err(PersistenceError::Query)?;
    }
    Ok(())
}

/// Queues the two registrations of one user in the transaction that changed an account. They are
/// enabled while the user has a connected account.
pub(crate) async fn register_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner_ref: &str,
) -> Result<(), PersistenceError> {
    let enabled: bool = sqlx::query_scalar(
        "select exists (select 1 from github_catalog.github_accounts
                        where owner_ref = $1 and status = 'connected')",
    )
    .bind(owner_ref)
    .fetch_one(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    for schedule in &SCHEDULES {
        let (name, message) = match registration(owner_ref, schedule, enabled) {
            Ok(registration) => registration,
            Err(error) => {
                tracing::error!(%error, "a schedule registration could not be built");
                continue;
            }
        };
        // The relay does not keep the order of two messages, so an older one that still waits
        // could undo this one.
        sqlx::query(
            "delete from github_catalog.outbox
             where subject = 'cmd.platform.schedule.registration_requested.v1'
               and payload #>> '{payload,name}' = $1
               and published_at is null and undeliverable_at is null",
        )
        .bind(name)
        .execute(&mut **transaction)
        .await
        .map_err(PersistenceError::Query)?;
        enqueue(transaction, &message).await?;
    }
    Ok(())
}

/// The name of the schedule and the message that registers it.
fn registration(
    owner_ref: &str,
    schedule: &SyncSchedule,
    enabled: bool,
) -> Result<(String, OutboxMessage), EnvelopeBuildError> {
    let owner = TenantRef::parse(owner_ref).map_err(|_| EnvelopeBuildError::Identity)?;
    let label = |value: &str| {
        ScheduleRegistrationLabel::parse(value).map_err(|_| EnvelopeBuildError::Identity)
    };
    let name = format!("{}-{}", schedule.name, owner.user_id());
    let mut payload = serde_json::Map::new();
    payload.insert("mode".to_owned(), schedule.mode.into());
    let message = schedule_registration_envelope(
        Uuid::now_v7(),
        owner,
        &PlatformScheduleRegistrationRequested {
            service_name: label(PRODUCER)?,
            name: label(&name)?,
            owner_user_id: owner.user_id(),
            cron_expression: ScheduleCronExpression::parse(schedule.cron)
                .map_err(|_| EnvelopeBuildError::Identity)?,
            command_type: GitHubSyncRequested::command_type(),
            operation_kind: OperationKind::parse(OPERATION_KIND)
                .map_err(|_| EnvelopeBuildError::Identity)?,
            payload,
            enabled,
            extensions: Extensions::default(),
        },
    )?;
    Ok((name, message))
}
