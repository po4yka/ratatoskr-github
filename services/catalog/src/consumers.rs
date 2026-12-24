//! The four durables that Edge provisions for this service, and what each message changes.
//!
//! Every handler works in one transaction with the inbox row of the message, so a redelivery changes
//! nothing. A handler rejects a message before it writes anything, because a rejection commits.

use std::time::Duration;

use ratatoskr_backup_contracts::PolicyAcknowledged;
use ratatoskr_event_envelope::{EventEnvelope, EventPayload};
use ratatoskr_github_catalog::{
    BackupPolicyError, Database, PersistenceError, SyncCommandError, TerminalFactOutcome,
    WatchError, accept_sync_command, consume_repository_analysis_completed,
    consume_repository_analysis_failed, messaging, record_backup_policy_acknowledgment,
};
use ratatoskr_github_contracts::{RepositoryAnalysisCompleted, RepositoryAnalysisFailed};
use ratatoskr_service_runtime::{
    ConsumerSpec, Handler, InboxProcessor, Incoming, Outcome, Supervisor,
};
use sqlx::PgTransaction;

/// The stream of the facts that this service consumes and publishes.
const EVENTS_STREAM: &str = "ratatoskr_events";
/// The stream of the commands.
const COMMANDS_STREAM: &str = "ratatoskr_commands";
/// Producer allowed to publish repository analysis results.
const KNOWLEDGE_PRODUCER: &str = "ratatoskr-knowledge";
/// Producer allowed to publish the Vault policy acknowledgement.
const VAULT_PRODUCER: &str = "ratatoskr-vault";

const ANALYSIS_COMPLETED: &str = "ratatoskr_github_analysis_completed";
const ANALYSIS_FAILED: &str = "ratatoskr_github_analysis_failed";
const POLICY_ACKNOWLEDGED: &str = "ratatoskr_github_policy_acknowledged";
const SYNC_REQUESTS: &str = "ratatoskr_github_sync_requests";

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Settles the request that Knowledge completed.
#[derive(Debug)]
struct AnalysisCompleted;

/// Settles the request that Knowledge refused or failed.
#[derive(Debug)]
struct AnalysisFailed;

/// Records the decision of Vault about a policy version.
#[derive(Debug)]
struct BackupPolicyAcknowledged;

/// Queues a sync command. The scan runs in [`crate::sync_worker::SyncWorker`], so the
/// acknowledgement never waits for it.
#[derive(Debug)]
struct SyncRequested;

/// Starts one consumer for each durable. A durable that is missing or differs from its specification
/// keeps its own component down, and the consumer looks for it again.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the inbox cannot be named, which the tests rule out.
pub(crate) fn spawn(
    tasks: &mut Supervisor,
    client: &async_nats::Client,
    database: &Database,
) -> Result<(), PersistenceError> {
    let fact = |durable, subject| {
        ConsumerSpec::new(EVENTS_STREAM, durable, [subject], Duration::from_secs(30))
    };
    let mut consumers = Consumers {
        tasks,
        client,
        database,
    };
    consumers.spawn(
        fact(
            ANALYSIS_COMPLETED,
            "evt.knowledge.repository_analysis.completed.v1",
        ),
        AnalysisCompleted,
    )?;
    consumers.spawn(
        fact(
            ANALYSIS_FAILED,
            "evt.knowledge.repository_analysis.failed.v1",
        ),
        AnalysisFailed,
    )?;
    consumers.spawn(
        fact(
            POLICY_ACKNOWLEDGED,
            "evt.vault.backup_policy.acknowledged.v1",
        ),
        BackupPolicyAcknowledged,
    )?;
    consumers.spawn(
        ConsumerSpec::new(
            COMMANDS_STREAM,
            SYNC_REQUESTS,
            ["cmd.github.sync.requested.v1"],
            Duration::from_secs(300),
        ),
        SyncRequested,
    )
}

struct Consumers<'a> {
    tasks: &'a mut Supervisor,
    client: &'a async_nats::Client,
    database: &'a Database,
}

impl Consumers<'_> {
    fn spawn(&mut self, spec: ConsumerSpec, handler: impl Handler) -> Result<(), PersistenceError> {
        let processor = InboxProcessor::new(
            self.database.pool().clone(),
            messaging::inbox()?,
            spec.durable(),
            handler,
        );
        self.tasks
            .spawn_consumer(self.client.clone(), spec, processor);
        Ok(())
    }
}

/// The envelope and its payload, when the type and the producer are the expected ones.
fn fact<P: EventPayload>(message: &Incoming, producer: &str) -> Option<(EventEnvelope, P)> {
    let envelope = EventEnvelope::from_json(&message.payload).ok()?;
    if envelope.event_type != P::event_type() || envelope.producer.as_str() != producer {
        return None;
    }
    let payload = envelope.payload_as().ok()?;
    Some((envelope, payload))
}

impl Handler for AnalysisCompleted {
    async fn handle(
        &self,
        transaction: &mut PgTransaction<'_>,
        message: &Incoming,
    ) -> Result<Outcome, BoxError> {
        match fact::<RepositoryAnalysisCompleted>(message, KNOWLEDGE_PRODUCER) {
            Some((envelope, completed)) if envelope.tenant_id == Some(completed.owner) => {
                settled(consume_repository_analysis_completed(transaction, &completed).await)
            }
            _ => Ok(Outcome::Rejected),
        }
    }
}

impl Handler for AnalysisFailed {
    async fn handle(
        &self,
        transaction: &mut PgTransaction<'_>,
        message: &Incoming,
    ) -> Result<Outcome, BoxError> {
        match fact::<RepositoryAnalysisFailed>(message, KNOWLEDGE_PRODUCER) {
            Some((envelope, failed)) if envelope.tenant_id == Some(failed.owner) => {
                settled(consume_repository_analysis_failed(transaction, &failed).await)
            }
            _ => Ok(Outcome::Rejected),
        }
    }
}

/// Only a persistence failure is transient. The catalog reports any other error before it writes.
fn settled(result: Result<TerminalFactOutcome, WatchError>) -> Result<Outcome, BoxError> {
    match result {
        Ok(TerminalFactOutcome::Resolved) => Ok(Outcome::Applied),
        Ok(TerminalFactOutcome::Ignored) => Ok(Outcome::Skipped),
        Err(WatchError::Persistence(error)) => Err(error.into()),
        Err(_) => Ok(Outcome::Rejected),
    }
}

impl Handler for BackupPolicyAcknowledged {
    async fn handle(
        &self,
        transaction: &mut PgTransaction<'_>,
        message: &Incoming,
    ) -> Result<Outcome, BoxError> {
        let Some((envelope, acknowledged)) = fact::<PolicyAcknowledged>(message, VAULT_PRODUCER)
        else {
            return Ok(Outcome::Rejected);
        };
        let message_id = envelope.event_id.0;
        match record_backup_policy_acknowledgment(transaction, message_id, &acknowledged).await {
            Ok(()) => Ok(Outcome::Applied),
            Err(BackupPolicyError::Persistence(error)) => Err(error.into()),
            Err(_) => Ok(Outcome::Rejected),
        }
    }
}

impl Handler for SyncRequested {
    async fn handle(
        &self,
        transaction: &mut PgTransaction<'_>,
        message: &Incoming,
    ) -> Result<Outcome, BoxError> {
        match accept_sync_command(transaction, &message.payload).await {
            Ok(_) => Ok(Outcome::Applied),
            Err(SyncCommandError::Invalid(reason)) => {
                tracing::warn!(reason, "a sync command is invalid");
                Ok(Outcome::Rejected)
            }
            // An error after a write must roll back.
            Err(error) => Err(error.into()),
        }
    }
}
