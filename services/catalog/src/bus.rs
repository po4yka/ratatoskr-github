//! The bus side of the service on `ratatoskr-service-runtime`: the connection, the outbox relay, the
//! consumers, and the workers that feed the outbox.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ratatoskr_github_catalog::{
    AnalysisDispatch, BackupPolicyError, Database, PersistenceError, WatchError,
    dispatch_due_repository_analysis, messaging, publish_due_backup_policy,
    register_sync_schedules,
};
use ratatoskr_service_runtime::{
    Attempt, NatsPublisher, Readiness, Relay, RelaySettings, Supervisor, connect_when_up,
};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::consumers;
use crate::observer::WatchObserver;
use crate::sync_worker::SyncWorker;

/// The only inbox namespace this identity may subscribe to (XR-021 CONTRACTS.md R3-01). Every
/// `JetStream` reply, acknowledgement and fetched message arrives on it, so no other identity's
/// deliveries are readable and the reviewed stanza allows `_INBOX_github.>` and nothing broader.
const INBOX_PREFIX: &str = "_INBOX_github";

/// How long one connect may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// How often due catalog work is moved into the outbox.
const DISPATCH_TICK: Duration = Duration::from_secs(1);
/// Analysis requests that one tick moves at most.
const DISPATCH_BATCH: u32 = 64;

/// How often the sync schedules are registered again. Platform sends no answer, so this is what
/// restores a registration that it lost or refused.
const REGISTER_SCHEDULES_EVERY: Duration = Duration::from_hours(24);

/// Where the broker is and how this service authenticates to it.
#[derive(Debug, Clone)]
pub struct BusSettings {
    /// Broker URL, `nats://` for a local broker or `tls://` with an nkey seed.
    pub url: String,
    /// Absolute path of the nkey seed file; read for each connection attempt and never logged.
    pub nkey_seed_path: Option<PathBuf>,
}

/// The work that runs beside the relay and the consumers.
#[derive(Debug, Default)]
pub struct Workers {
    /// The periodic observer of the watched repositories. `None` when it is disabled.
    pub observer: Option<WatchObserver>,
    /// The worker that runs the accepted sync commands. Without it they stay queued.
    pub sync_worker: Option<SyncWorker>,
}

/// The connection cannot be opened. The message holds no part of the seed.
#[derive(Debug, thiserror::Error)]
enum ConnectError {
    /// The seed file cannot be read.
    #[error("the bus nkey seed could not be read")]
    Seed(#[source] std::io::Error),
    /// The broker cannot be reached or refuses the identity.
    #[error("the bus connection could not be established")]
    Server(#[from] async_nats::ConnectError),
}

/// Starts every task of the bus in `tasks`, each with a component in `readiness`.
///
/// The workers start at once, because they need no broker. The relay and the consumers start with the
/// first connection, for which this waits. It also returns when `shutdown` is cancelled first.
///
/// # Errors
///
/// Returns [`PersistenceError`] when the outbox or the inbox cannot be named, which the tests rule
/// out.
pub async fn start(
    settings: &BusSettings,
    database: &Database,
    workers: Workers,
    tasks: &mut Supervisor,
    readiness: &Readiness,
    shutdown: &CancellationToken,
) -> Result<(), PersistenceError> {
    let connection = readiness.component("bus");
    spawn_workers(tasks, database, workers);
    let connected = connect_when_up(&connection, shutdown, || Box::pin(connect(settings))).await;
    let Some(client) = connected else {
        return Ok(());
    };
    // Independent order: a message that fails does not hold the later ones back.
    tasks.spawn_relay(Relay::new(
        database.pool().clone(),
        messaging::outbox()?,
        NatsPublisher::new(client.clone()),
        RelaySettings::default(),
    ));
    consumers::spawn(tasks, &client, database)
}

async fn connect(settings: &BusSettings) -> Result<async_nats::Client, ConnectError> {
    let options = match &settings.nkey_seed_path {
        Some(path) => {
            let seed = tokio::fs::read_to_string(path)
                .await
                .map_err(ConnectError::Seed)?;
            async_nats::ConnectOptions::with_nkey(seed.trim().to_owned())
        }
        None => async_nats::ConnectOptions::new(),
    };
    Ok(options
        .custom_inbox_prefix(INBOX_PREFIX)
        .connection_timeout(CONNECT_TIMEOUT)
        .connect(&settings.url)
        .await?)
}

/// A provider call may take the whole provider timeout, so each worker is a task of its own and
/// never delays the dispatch tick.
fn spawn_workers(tasks: &mut Supervisor, database: &Database, workers: Workers) {
    tasks.spawn("dispatch", {
        let database = database.clone();
        move |attempt| {
            let database = database.clone();
            async move { Ok(dispatch(&database, &attempt).await?) }
        }
    });
    if let Some(observer) = workers.observer {
        let (observer, database) = (Arc::new(observer), database.clone());
        tasks.spawn("watch_observer", move |attempt| {
            let (observer, database) = (Arc::clone(&observer), database.clone());
            async move {
                attempt.component.ready();
                Ok(observer.run(&database, &attempt.shutdown).await?)
            }
        });
    }
    if let Some(worker) = workers.sync_worker {
        let (worker, database) = (Arc::new(worker), database.clone());
        tasks.spawn("sync_worker", move |attempt| {
            let (worker, database) = (Arc::clone(&worker), database.clone());
            async move {
                attempt.component.ready();
                Ok(worker.run(&database, &attempt.shutdown).await?)
            }
        });
    }
}

/// Due catalog work could not be moved into the outbox.
#[derive(Debug, thiserror::Error)]
enum DispatchError {
    #[error("a repository analysis request could not be dispatched")]
    Analysis(#[from] WatchError),
    #[error("the backup policy could not be published")]
    BackupPolicy(#[from] BackupPolicyError),
    #[error("the sync schedules could not be registered")]
    Schedules(#[from] PersistenceError),
}

/// Moves due catalog work into the outbox: queued analysis requests, the changed backup policy, and
/// at the start and once a day the registrations of the sync schedules.
async fn dispatch(database: &Database, attempt: &Attempt) -> Result<(), DispatchError> {
    let mut ticker = tokio::time::interval(DISPATCH_TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut register_at = tokio::time::Instant::now();
    loop {
        // cancel-safe: Interval::tick and CancellationToken::cancelled retain no partial work.
        tokio::select! {
            biased;
            () = attempt.shutdown.cancelled() => return Ok(()),
            _ = ticker.tick() => {}
        }
        if tokio::time::Instant::now() >= register_at {
            register_sync_schedules(database).await?;
            register_at = tokio::time::Instant::now() + REGISTER_SCHEDULES_EVERY;
        }
        for _ in 0..DISPATCH_BATCH {
            let dispatched =
                dispatch_due_repository_analysis(database, OffsetDateTime::now_utc()).await?;
            if dispatched == AnalysisDispatch::NotDue {
                break;
            }
        }
        publish_due_backup_policy(database, OffsetDateTime::now_utc()).await?;
        attempt.component.ready();
    }
}
