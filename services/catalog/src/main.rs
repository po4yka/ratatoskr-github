#![forbid(unsafe_code)]
#![deny(missing_docs)]

//! Ratatoskr GitHub Catalog service process.

use std::io::Read as _;
use std::io::Write as _;
use std::time::Duration;

use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::{
    Config, CredentialError, Database, TokenPermission, VerifiedGithubAccount, connect_pat,
    ensure_no_account, init_telemetry, register_pat,
};
use ratatoskr_github_catalog_service::bus::{self, BusSettings, Workers};
use ratatoskr_github_catalog_service::observer::WatchObserver;
use ratatoskr_github_catalog_service::sync_worker::SyncWorker;
use ratatoskr_github_catalog_service::{
    Lifecycle, OperatorCommand, OperatorCommandError, OperatorState, RepositoryApiState,
    admin_router, domain_router, parse_operator_command,
};
use ratatoskr_service_runtime::{DrainError, Readiness, Supervisor};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// A startup or runtime failure of the service process.
#[derive(Debug, thiserror::Error)]
enum ProcessError {
    /// Configuration was refused.
    #[error("configuration is invalid: {0}")]
    Config(#[from] ratatoskr_github_catalog::ConfigError),
    /// Telemetry bootstrap failed.
    #[error("telemetry failed: {0}")]
    Telemetry(#[from] ratatoskr_github_catalog::TelemetryError),
    /// The database was unreachable or refused the schema.
    #[error("database failed: {0}")]
    Database(#[from] ratatoskr_github_catalog::PersistenceError),
    /// A command was refused before performing work.
    #[error("operator command is invalid: {0}")]
    Command(#[from] OperatorCommandError),
    /// The account or user identifier was malformed.
    #[error("operator account or user identifier is invalid")]
    AccountIdentifier,
    /// Standard input could not provide a PAT.
    #[error("PAT input was unavailable")]
    PatInput(#[source] std::io::Error),
    /// Standard input did not contain a PAT.
    #[error("PAT input was empty")]
    EmptyPatInput,
    /// Provider credential verification failed without exposing provider details.
    #[error("provider credential verification failed")]
    Provider(#[source] ratatoskr_github_catalog::provider::ProviderError),
    /// Credential registration could not complete.
    #[error("credential registration failed: {0}")]
    Credential(#[from] CredentialError),
    /// Operator output could not be written atomically.
    #[error("operator output could not be written")]
    Output(#[source] std::io::Error),
    /// A configured service listener could not be bound.
    #[error("a configured service listener could not be bound")]
    Bind(#[source] std::io::Error),
    /// A service listener failed while serving.
    #[error("a service listener failed")]
    Serve(#[source] std::io::Error),
    /// A bus task did not end within the shutdown bound.
    #[error("the bus tasks did not stop: {0}")]
    Drain(#[from] DrainError),
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("ratatoskr-github-catalog: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), ProcessError> {
    let command = parse_operator_command(std::env::args())?;
    let config = Config::load()?;
    match command {
        OperatorCommand::CheckConfig => Ok(()),
        OperatorCommand::ConnectPat { user_id } => connect_account(&config, &user_id).await,
        OperatorCommand::ReconnectPat { account_id } => {
            register_replacement_pat(&config, &account_id).await
        }
        OperatorCommand::Serve => Box::pin(serve(config)).await,
    }
}

fn write_operator_output(body: &str) -> Result<(), ProcessError> {
    let mut stdout = std::io::stdout().lock();
    let output = format!("{body}\n");
    stdout
        .write_all(output.as_bytes())
        .map_err(ProcessError::Output)
}

async fn serve(config: Config) -> Result<(), ProcessError> {
    init_telemetry()?;
    let database = connect_database(&config).await?;
    let admin_listener = tokio::net::TcpListener::bind(config.admin.listen_address)
        .await
        .map_err(ProcessError::Bind)?;
    let api_listener = tokio::net::TcpListener::bind(config.api.listen_address)
        .await
        .map_err(ProcessError::Bind)?;
    let provider = provider_gateway(&config)?;
    let key = config.credentials.encryption_key().ok();
    let workers = Workers {
        observer: WatchObserver::new(&config.watch, provider.clone()),
        sync_worker: Some(SyncWorker::new(provider.clone(), key.clone())),
    };
    let mut repository_api = RepositoryApiState::new(database.clone(), provider, key);
    if let Some(secret) = config.internal.reader_service_secret() {
        repository_api = repository_api.with_reader_service_secret(secret.clone());
    }

    let lifecycle = Lifecycle::starting();
    let readiness = Readiness::new();
    let mut operator = OperatorState::new(lifecycle.clone(), database.clone());
    let bus = bus_settings(&config);
    if bus.is_some() {
        operator = operator.with_bus(readiness.clone());
    }
    let stop = CancellationToken::new();
    let mut tasks = Supervisor::new(readiness.clone(), stop.clone());
    let servers = async {
        tokio::try_join!(
            serve_listener(admin_listener, admin_router(operator), &stop),
            serve_listener(api_listener, domain_router(repository_api.clone()), &stop),
        )
    };
    let work = async {
        if let Some(settings) = &bus {
            bus::start(settings, &database, workers, &mut tasks, &readiness, &stop).await?;
        } else {
            tracing::warn!("no fleet bus is configured; outbox rows are queued but not relayed");
        }
        lifecycle.mark_ready();
        stop.cancelled().await;
        Ok::<_, ProcessError>(())
    };
    tokio::pin!(servers);

    let mut serving = true;
    let outcome = tokio::select! {
        served = &mut servers => {
            serving = false;
            served.map(|_| ()).map_err(ProcessError::Serve)
        }
        worked = work => worked,
        signal = shutdown_signal() => signal.map_err(ProcessError::Serve),
    };
    lifecycle.begin_drain();
    stop.cancel();
    // The requests and the bus tasks end side by side, so that one limit bounds the stop.
    let limit = Duration::from_millis(config.limits.shutdown_timeout_ms);
    let requests = async {
        let stopped = async {
            if serving {
                servers.await?;
            }
            repository_api.finish_actions().await;
            Ok(())
        };
        tokio::time::timeout(limit, stopped)
            .await
            .unwrap_or_else(|_elapsed| {
                Err(std::io::Error::other(
                    "the requests and actions did not end within the shutdown bound",
                ))
            })
            .map_err(ProcessError::Serve)
    };
    let (served, drained) = tokio::join!(requests, tasks.drain(limit));
    database.close().await;
    outcome.and(served)?;
    Ok(drained?)
}

/// Where the fleet bus is, when one is configured.
fn bus_settings(config: &Config) -> Option<BusSettings> {
    Some(BusSettings {
        url: config.bus.url.clone()?,
        nkey_seed_path: config
            .bus
            .nkey_seed_path()
            .map(std::path::Path::to_path_buf),
    })
}

/// Serves `router`, which can read the address of its peer, until `stop`, and then until the requests in flight have ended.
async fn serve_listener(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    stop: &CancellationToken,
) -> Result<(), std::io::Error> {
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(stop.clone().cancelled_owned())
    .await
}

/// Creates the account of a Ratatoskr user from a PAT on standard input.
async fn connect_account(config: &Config, user_id: &str) -> Result<(), ProcessError> {
    let user_id = Uuid::parse_str(user_id).map_err(|_| ProcessError::AccountIdentifier)?;
    let key = config.credentials.encryption_key()?;
    let pat = read_pat()?;
    let database = connect_database(config).await?;
    let result = async {
        ensure_no_account(&database, user_id).await?;
        let verified = provider_gateway(config)?
            .verify_pat(pat.expose_secret())
            .await
            .map_err(ProcessError::Provider)?;
        let account_id = connect_pat(&database, user_id, pat, &key, &verified).await?;
        Ok::<_, ProcessError>((account_id, verified))
    }
    .await;
    database.close().await;
    let (account_id, verified) = result?;
    write_account_report(account_id, &verified)
}

async fn register_replacement_pat(config: &Config, account_id: &str) -> Result<(), ProcessError> {
    let account_id = Uuid::parse_str(account_id).map_err(|_| ProcessError::AccountIdentifier)?;
    let key = config.credentials.encryption_key()?;
    let pat = read_pat()?;
    let database = connect_database(config).await?;
    let result = async {
        let verified = provider_gateway(config)?
            .verify_pat(pat.expose_secret())
            .await
            .map_err(ProcessError::Provider)?;
        register_pat(&database, account_id, pat, &key, &verified).await?;
        Ok::<_, ProcessError>(verified)
    }
    .await;
    database.close().await;
    write_account_report(account_id, &result?)
}

/// Prints whose token was stored and what it allows, without the token, and says that the
/// synchronization still depends on Platform.
fn write_account_report(
    account_id: Uuid,
    verified: &VerifiedGithubAccount,
) -> Result<(), ProcessError> {
    let names = |permissions: &[TokenPermission]| {
        permissions
            .iter()
            .map(|permission| permission.as_str())
            .collect::<Vec<_>>()
    };
    write_operator_output(
        &serde_json::json!({
            "account_id": account_id,
            "github_user_id": verified.provider_user_id,
            "github_login": verified.login,
            "granted": names(&verified.permissions.granted),
            "missing": names(&verified.permissions.missing),
            "unverified": names(&verified.permissions.unverified),
            "sync_schedules": "requested",
        })
        .to_string(),
    )?;
    eprintln!(
        "ratatoskr-github-catalog: Platform has not confirmed the sync schedules, and it sends no \
         answer. It refuses them when it has no active user with the id of this account, and then \
         nothing is synchronized. Check the view operations.schedule_status in a minute."
    );
    Ok(())
}

/// The provider gateway every command and the server share: the configured provider origin
/// (`RATATOSKR__PROVIDER__BASE_URL`), bounded by the configured whole-exchange timeout.
fn provider_gateway(config: &Config) -> Result<ReqwestGithubApi, ProcessError> {
    ReqwestGithubApi::for_base_url(&config.provider.base_url)
        .and_then(|gateway| gateway.with_timeout(Duration::from_millis(config.provider.timeout_ms)))
        .map_err(ProcessError::Provider)
}

async fn connect_database(config: &Config) -> Result<Database, ProcessError> {
    let database = Database::connect(
        &config.storage.database_url,
        config.limits.database_connections,
        Duration::from_millis(config.limits.database_acquire_timeout_ms),
    )
    .await?;
    if let Err(error) = database.apply_schema().await {
        database.close().await;
        return Err(ProcessError::Database(error));
    }
    Ok(database)
}

fn read_pat() -> Result<SecretString, ProcessError> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(ProcessError::PatInput)?;
    let value = input.trim_end_matches(['\r', '\n']).to_owned();
    if value.is_empty() {
        return Err(ProcessError::EmptyPatInput);
    }
    Ok(SecretString::from(value))
}

#[cfg(unix)]
async fn shutdown_signal() -> Result<(), std::io::Error> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = terminate.recv() => Ok(()),
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() -> Result<(), std::io::Error> {
    tokio::signal::ctrl_c().await
}
