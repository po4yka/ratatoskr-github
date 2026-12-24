//! What happens when GitHub refuses the stored token of an account.

use ratatoskr_event_envelope::EventPayload as _;
use ratatoskr_identifiers::{EntityRef, Extensions, NotificationId, SafeMessage, TenantRef};
use ratatoskr_notification_contracts::{
    NOTIFICATION_CLASS_REGISTRY_VERSION, NotificationClass, NotificationRaised,
};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::database::{Database, PersistenceError};
use crate::envelopes::{EnvelopeBuildError, owner_event_envelope};
use crate::provider::ProviderError;
use crate::snapshot::TOKEN_REFUSED;

/// Class-prefixed outbox subject of a notification for the owner.
const NOTIFICATION_RAISED_SUBJECT: &str = "evt.platform.notification.raised.v1";

/// Marks the account as `reauthorization_required` when `error` says that GitHub refused its token,
/// and tells the owner. Any other error changes nothing.
///
/// `used_since` is a time at which the refused token was the stored one. A token that was stored
/// later is another one, and its account stays connected.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the state could not be stored.
pub async fn note_refused_token(
    database: &Database,
    account_id: Uuid,
    used_since: OffsetDateTime,
    error: &ProviderError,
) -> Result<(), PersistenceError> {
    if !matches!(error, ProviderError::TokenRefused) {
        return Ok(());
    }
    let mut transaction = database
        .pool()
        .begin()
        .await
        .map_err(PersistenceError::Query)?;
    require_reauthorization_in_tx(&mut transaction, account_id, used_since).await?;
    transaction.commit().await.map_err(PersistenceError::Query)
}

/// Marks a connected account as `reauthorization_required` and queues the notification in the same
/// transaction. An account in another state is left alone, so a repeated refusal says nothing.
async fn require_reauthorization_in_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    account_id: Uuid,
    used_since: OffsetDateTime,
) -> Result<(), PersistenceError> {
    // The lock comes first, so that the check below sees a reconnect that has just committed.
    let connected: Option<(String, Option<String>)> = sqlx::query_as(
        "select owner_ref, provider_login from github_catalog.github_accounts
         where account_id = $1 and status = 'connected' for update",
    )
    .bind(account_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    let Some((owner_ref, login)) = connected else {
        return Ok(());
    };
    let marked = sqlx::query(
        "update github_catalog.github_accounts set status = 'reauthorization_required'
         where account_id = $1 and not exists (
             select 1 from github_catalog.github_account_credentials credential
             where credential.account_id = $1 and credential.updated_at > $2)",
    )
    .bind(account_id)
    .bind(used_since)
    .execute(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?
    .rows_affected();
    if marked == 0 {
        return Ok(());
    }
    let event_id = Uuid::now_v7();
    let envelope = match notification(event_id, &owner_ref, login.as_deref(), account_id) {
        Ok(envelope) => envelope,
        Err(error) => {
            tracing::error!(%error, "a notification could not be built");
            return Ok(());
        }
    };
    sqlx::query(
        "insert into github_catalog.outbox_events (message_id, subject, payload)
         values ($1, $2, $3)",
    )
    .bind(event_id)
    .bind(NOTIFICATION_RAISED_SUBJECT)
    .bind(envelope)
    .execute(&mut **transaction)
    .await
    .map_err(PersistenceError::Query)?;
    Ok(())
}

/// Does the same for a run that ended because GitHub refused the token. Returns whether the
/// account waits for a new token now.
pub(crate) async fn note_failed_run(
    database: &Database,
    account_id: Uuid,
    used_since: OffsetDateTime,
    run_id: Uuid,
) -> Result<bool, PersistenceError> {
    let failure_code: Option<String> = sqlx::query_scalar(
        "select failure_code from github_catalog.sync_runs where sync_run_id = $1",
    )
    .bind(run_id)
    .fetch_optional(database.pool())
    .await
    .map_err(PersistenceError::Query)?
    .flatten();
    if failure_code.as_deref() == Some(TOKEN_REFUSED) {
        note_refused_token(
            database,
            account_id,
            used_since,
            &ProviderError::TokenRefused,
        )
        .await?;
    }
    needs_new_token(database, account_id).await
}

/// Whether the account waits for a new token.
pub(crate) async fn needs_new_token(
    database: &Database,
    account_id: Uuid,
) -> Result<bool, PersistenceError> {
    sqlx::query_scalar(
        "select exists (select 1 from github_catalog.github_accounts
                        where account_id = $1 and status = 'reauthorization_required')",
    )
    .bind(account_id)
    .fetch_one(database.pool())
    .await
    .map_err(PersistenceError::Query)
}

fn notification(
    event_id: Uuid,
    owner_ref: &str,
    login: Option<&str>,
    account_id: Uuid,
) -> Result<serde_json::Value, EnvelopeBuildError> {
    let id = Uuid::now_v7();
    let account = login.map_or_else(String::new, |login| format!(" of {login}"));
    let message = format!(
        "GitHub no longer accepts the token{account}, so stars and star lists are not synchronized. \
         Create a new token and run `reconnect-pat {account_id}` on the server."
    );
    let payload = NotificationRaised {
        notification_id: NotificationId(id),
        class_registry_version: NOTIFICATION_CLASS_REGISTRY_VERSION,
        class: NotificationClass::OperationFailed,
        recipient: TenantRef::parse(owner_ref).map_err(|_| EnvelopeBuildError::Identity)?,
        title: SafeMessage::parse("GitHub needs a new token")
            .map_err(|_| EnvelopeBuildError::Identity)?,
        message: Some(SafeMessage::parse(&message).map_err(|_| EnvelopeBuildError::Identity)?),
        operation_ref: None,
        analysis_ref: None,
        priority_hint: None,
        quiet_hours: None,
        extensions: Extensions::new(),
    };
    let reference =
        |value: String| EntityRef::parse(&value).map_err(|_| EnvelopeBuildError::Identity);
    owner_event_envelope(
        event_id,
        NotificationRaised::event_type(),
        reference(format!("notification:{id}"))?,
        reference(format!("event:{event_id}"))?,
        payload.recipient,
        &payload,
    )
}
