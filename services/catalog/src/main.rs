#![forbid(unsafe_code)]
#![deny(missing_docs)]

//! Ratatoskr GitHub Catalog service process.

use std::future::IntoFuture as _;
use std::io::Read as _;
use std::io::Write as _;
use std::time::Duration;

use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::rate_limit::{RateLimitLedger, TokenRef};
use ratatoskr_github_catalog::{
    Config, CredentialError, Database, LegacyImportError, LegacyImportRequest, LegacyOwnerMap,
    LegacyShadowError, LegacySource, LegacySourceError, TokenPermission, VerifiedGithubAccount,
    connect_pat, ensure_no_account, generate_legacy_shadow_report, import_legacy_snapshot,
    init_telemetry, legacy_cutover_readiness, legacy_shadow_account_ids, load_active_pat,
    register_pat, run_full_snapshot, run_star_list_snapshot,
};
use ratatoskr_github_catalog_service::bus::{Bus, BusError, BusSettings};
use ratatoskr_github_catalog_service::observer::WatchObserver;
use ratatoskr_github_catalog_service::{
    Lifecycle, OperatorCommand, OperatorCommandError, RepositoryApiState, admin_router,
    domain_router, parse_operator_command,
};
use secrecy::{ExposeSecret as _, SecretString};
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
    /// The owner-map file could not be read.
    #[error("legacy owner map could not be read")]
    OwnerMapRead(#[source] std::io::Error),
    /// The owner-map document was invalid.
    #[error("legacy owner map was refused")]
    OwnerMap(#[source] ratatoskr_github_catalog::LegacyOwnerMapError),
    /// The isolated legacy source could not be used.
    #[error("legacy source operation failed")]
    LegacySource(#[source] LegacySourceError),
    /// The catalog import could not complete.
    #[error("legacy import failed")]
    LegacyImport(#[source] LegacyImportError),
    /// The shadow report could not complete.
    #[error("legacy shadow report failed")]
    LegacyShadow(#[source] LegacyShadowError),
    /// A full star snapshot could not run for a reauthorized account.
    #[error("legacy shadow star snapshot failed")]
    ShadowStarSnapshot(#[source] ratatoskr_github_catalog::SnapshotError),
    /// A native-list snapshot could not run for a reauthorized account.
    #[error("legacy shadow list snapshot failed")]
    ShadowListSnapshot(#[source] ratatoskr_github_catalog::StarListsError),
    /// Operator output could not be written atomically.
    #[error("operator output could not be written")]
    Output(#[source] std::io::Error),
    /// A configured service listener could not be bound.
    #[error("a configured service listener could not be bound")]
    Bind(#[source] std::io::Error),
    /// A service listener failed while serving.
    #[error("a service listener failed")]
    Serve(#[source] std::io::Error),
    /// The fleet bus could not start or stopped before an orderly shutdown.
    #[error("the fleet bus failed: {0}")]
    Bus(#[from] BusError),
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
        OperatorCommand::ImportLegacy {
            source_id,
            owner_map_path,
        } => import_legacy(&config, &source_id, &owner_map_path).await,
        OperatorCommand::ShadowLegacy { source_id } => shadow_legacy(&config, &source_id).await,
        OperatorCommand::CutoverReadiness { source_id } => {
            cutover_readiness(&config, &source_id).await
        }
        OperatorCommand::Serve => Box::pin(serve(config)).await,
    }
}

async fn cutover_readiness(config: &Config, source_id: &str) -> Result<(), ProcessError> {
    let database = connect_database(config).await?;
    let readiness = legacy_cutover_readiness(&database, source_id)
        .await
        .map_err(ProcessError::LegacyShadow);
    database.close().await;
    let readiness = readiness?;
    write_operator_output(&format!(
        "{{\"report_id\":\"{}\",\"report_digest\":\"{}\",\"cutover_reviewable\":true}}",
        readiness.report_id, readiness.report_digest,
    ))
}

async fn import_legacy(
    config: &Config,
    source_id: &str,
    owner_map_path: &str,
) -> Result<(), ProcessError> {
    let map_document =
        std::fs::read_to_string(owner_map_path).map_err(ProcessError::OwnerMapRead)?;
    let owner_map = LegacyOwnerMap::from_json(&map_document).map_err(ProcessError::OwnerMap)?;
    let source = LegacySource::connect(
        config.legacy.source_database_url()?,
        config.limits.database_connections,
        Duration::from_millis(config.limits.database_acquire_timeout_ms),
    )
    .await
    .map_err(ProcessError::LegacySource)?;
    let snapshot = source
        .read_snapshot()
        .await
        .map_err(ProcessError::LegacySource);
    source.close().await;
    let snapshot = snapshot?;
    let database = connect_database(config).await?;
    let result = import_legacy_snapshot(
        &database,
        LegacyImportRequest {
            source_id: source_id.to_owned(),
            owner_map,
            snapshot,
        },
    )
    .await
    .map_err(ProcessError::LegacyImport);
    database.close().await;
    let result = result?;
    write_operator_output(&format!(
        "{{\"import_run_id\":\"{}\",\"accounts_imported\":{},\"repositories_imported\":{},\"star_claims_imported\":{},\"list_claims_imported\":{}}}",
        result.import_run_id,
        result.accounts_imported,
        result.repositories_imported,
        result.star_claims_imported,
        result.list_claims_imported,
    ))
}

async fn shadow_legacy(config: &Config, source_id: &str) -> Result<(), ProcessError> {
    let database = connect_database(config).await?;
    let accounts = legacy_shadow_account_ids(&database, source_id)
        .await
        .map_err(ProcessError::LegacyShadow)?;
    if !accounts.is_empty() {
        let key = config.credentials.encryption_key()?;
        let ledger = RateLimitLedger::new();
        for account_id in accounts {
            let credential = load_active_pat(&database, account_id, &key)
                .await
                .map_err(ProcessError::Credential)?;
            let gateway = provider_gateway(config)?.authenticated(credential);
            let token = TokenRef::from_label(account_id.to_string());
            let _full = run_full_snapshot(&database, &gateway, &ledger, &token, account_id)
                .await
                .map_err(ProcessError::ShadowStarSnapshot)?;
            let _lists = run_star_list_snapshot(&database, &gateway, &ledger, &token, account_id)
                .await
                .map_err(ProcessError::ShadowListSnapshot)?;
        }
    }
    let report = generate_legacy_shadow_report(&database, source_id)
        .await
        .map_err(ProcessError::LegacyShadow);
    database.close().await;
    let report = report?;
    let body = report
        .canonical_json()
        .map_err(ProcessError::LegacyShadow)?;
    write_operator_output(&body)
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

    let lifecycle = Lifecycle::starting();
    let admin_listener = tokio::net::TcpListener::bind(config.admin.listen_address)
        .await
        .map_err(ProcessError::Bind)?;
    let api_listener = tokio::net::TcpListener::bind(config.api.listen_address)
        .await
        .map_err(ProcessError::Bind)?;
    let provider = provider_gateway(&config)?;
    let observer = WatchObserver::new(&config.watch, provider.clone());
    let mut repository_api = RepositoryApiState::new(
        database.clone(),
        provider,
        config.credentials.encryption_key().ok(),
    );
    if let Some(secret) = config.internal.reader_service_secret() {
        repository_api = repository_api.with_reader_service_secret(secret.clone());
    }
    let bus = connect_bus(&config)
        .await?
        .map(|bus| bus.with_observer(observer));
    lifecycle.mark_ready();
    serve_listeners(
        admin_listener,
        api_listener,
        repository_api,
        bus,
        lifecycle,
        database,
        Duration::from_millis(config.limits.shutdown_timeout_ms),
    )
    .await
}

/// Connects the fleet bus when one is configured. A configured bus that cannot be reached, or
/// whose durables are missing, refuses to start: the service never reports ready while it cannot
/// relay or consume.
async fn connect_bus(config: &Config) -> Result<Option<Bus>, ProcessError> {
    let Some(url) = &config.bus.url else {
        tracing::warn!("no fleet bus is configured; outbox rows are queued but not relayed");
        return Ok(None);
    };
    let bus = Bus::connect(&BusSettings {
        url: url.clone(),
        nkey_seed_path: config
            .bus
            .nkey_seed_path()
            .map(std::path::Path::to_path_buf),
    })
    .await?;
    Ok(Some(bus))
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

/// Prints whose token was stored and what it allows, without the token.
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
        })
        .to_string(),
    )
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

async fn serve_listeners(
    admin_listener: tokio::net::TcpListener,
    api_listener: tokio::net::TcpListener,
    repository_api: RepositoryApiState,
    bus: Option<Bus>,
    lifecycle: Lifecycle,
    database: Database,
    shutdown_timeout: Duration,
) -> Result<(), ProcessError> {
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let admin_shutdown = shutdown_rx.clone();
    let api_shutdown = shutdown_rx.clone();
    let admin_server = axum::serve(admin_listener, admin_router(lifecycle.clone()))
        .with_graceful_shutdown(wait_for_shutdown(admin_shutdown))
        .into_future();
    let api_server = axum::serve(api_listener, domain_router(repository_api))
        .with_graceful_shutdown(wait_for_shutdown(api_shutdown))
        .into_future();
    let bus_task = supervise_bus(bus, database.clone(), lifecycle.clone(), shutdown_rx);
    tokio::pin!(admin_server);
    tokio::pin!(api_server);
    tokio::pin!(bus_task);
    let outcome = tokio::select! {
        result = &mut admin_server => {
            let _ignored = shutdown_tx.send(true);
            let (peer, bus_result) = tokio::join!(&mut api_server, &mut bus_task);
            result.map_err(ProcessError::Serve)
                .and(peer.map_err(ProcessError::Serve))
                .and(bus_result)
        }
        result = &mut api_server => {
            let _ignored = shutdown_tx.send(true);
            let (peer, bus_result) = tokio::join!(&mut admin_server, &mut bus_task);
            result.map_err(ProcessError::Serve)
                .and(peer.map_err(ProcessError::Serve))
                .and(bus_result)
        }
        bus_result = &mut bus_task => {
            // The bus stopped before an orderly shutdown: readiness is already false, so drain
            // the listeners and end the process with the bus error.
            let _ignored = shutdown_tx.send(true);
            let _drained = tokio::time::timeout(shutdown_timeout, async {
                tokio::join!(&mut admin_server, &mut api_server)
            })
            .await;
            bus_result
        }
        result = shutdown_signal() => {
            result.map_err(ProcessError::Serve)?;
            lifecycle.begin_drain();
            let _ignored = shutdown_tx.send(true);
            tokio::time::timeout(shutdown_timeout, async {
                let (admin, api, bus_result) =
                    tokio::join!(&mut admin_server, &mut api_server, &mut bus_task);
                admin.map_err(ProcessError::Serve)
                    .and(api.map_err(ProcessError::Serve))
                    .and(bus_result)
            })
            .await
            .map_err(|_| ProcessError::Serve(std::io::Error::other(
                "service listeners did not stop within the shutdown bound",
            )))?
        }
    };
    database.close().await;
    outcome
}

/// Runs the bus until shutdown; without a bus this never completes.
async fn supervise_bus(
    bus: Option<Bus>,
    database: Database,
    lifecycle: Lifecycle,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<(), ProcessError> {
    if let Some(bus) = bus {
        bus.supervise(database, lifecycle, shutdown)
            .await
            .map_err(ProcessError::Bus)
    } else {
        let mut shutdown = shutdown;
        let _stopped = shutdown.wait_for(|stopping| *stopping).await;
        Ok(())
    }
}

async fn wait_for_shutdown(mut receiver: tokio::sync::watch::Receiver<bool>) {
    while !*receiver.borrow_and_update() {
        if receiver.changed().await.is_err() {
            break;
        }
    }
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
