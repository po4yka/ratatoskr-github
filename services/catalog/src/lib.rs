#![forbid(unsafe_code)]
#![deny(missing_docs)]

//! Process boundary for Ratatoskr GitHub Catalog.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use ratatoskr_github_catalog::{Database, PersistenceError, messaging};
use ratatoskr_service_runtime::{ComponentState, Readiness};

mod action_runs;
pub mod bus;
mod caller;
mod consumers;
mod library;
pub mod observer;
mod preview_answer;
mod readme_blobs;
mod reads;
mod repository_action_attempts;
mod repository_api;
mod star_actions;
pub mod sync_worker;
mod undo_actions;

pub use repository_api::{RepositoryApiState, domain_router};

const STARTING: u8 = 0;
const READY: u8 = 1;
const DRAINING: u8 = 2;

/// A bounded, non-secret operator command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorCommand {
    /// Start the loopback operator server.
    Serve,
    /// Validate process configuration and exit.
    CheckConfig,
    /// Read one PAT from standard input and create the account of a Ratatoskr user.
    ConnectPat {
        /// UUID of the Ratatoskr user.
        user_id: String,
    },
    /// Read one replacement PAT from standard input for an account UUID.
    ReconnectPat {
        /// Catalog account that takes the new token.
        account_id: String,
    },
}

/// An invalid operator command with no supplied argument values.
#[derive(Debug, thiserror::Error)]
pub enum OperatorCommandError {
    /// An unknown command was requested.
    #[error("operator command is not recognized")]
    UnknownCommand,
    /// A command had an unsupported number of arguments.
    #[error("operator command arguments are invalid")]
    InvalidArguments,
    /// A secret-bearing command-line argument was refused.
    #[error("credential and connection values must not be command-line arguments")]
    SecretBearingArgument,
}

/// Parses bounded operator commands without retaining program arguments.
///
/// # Errors
///
/// Returns [`OperatorCommandError`] for unsupported arguments or commands.
pub fn parse_operator_command<I>(arguments: I) -> Result<OperatorCommand, OperatorCommandError>
where
    I: IntoIterator<Item = String>,
{
    let mut arguments = arguments.into_iter();
    let _program_name = arguments.next();
    let command = arguments.next();
    let remaining = arguments.collect::<Vec<_>>();
    if remaining
        .iter()
        .any(|argument| matches!(argument.as_str(), "--pat" | "--token" | "--database-url"))
    {
        return Err(OperatorCommandError::SecretBearingArgument);
    }
    match command.as_deref() {
        None => Ok(OperatorCommand::Serve),
        Some("check-config") if remaining.is_empty() => Ok(OperatorCommand::CheckConfig),
        Some("connect-pat") if remaining.len() == 1 => Ok(OperatorCommand::ConnectPat {
            user_id: remaining
                .into_iter()
                .next()
                .ok_or(OperatorCommandError::InvalidArguments)?,
        }),
        Some("reconnect-pat") if remaining.len() == 1 => Ok(OperatorCommand::ReconnectPat {
            account_id: remaining
                .into_iter()
                .next()
                .ok_or(OperatorCommandError::InvalidArguments)?,
        }),
        Some("check-config" | "connect-pat" | "reconnect-pat") => {
            Err(OperatorCommandError::InvalidArguments)
        }
        Some(_) => Err(OperatorCommandError::UnknownCommand),
    }
}

/// Shared process lifecycle used by readiness checks.
#[derive(Debug, Clone)]
pub struct Lifecycle {
    state: Arc<AtomicU8>,
}

impl Lifecycle {
    /// Creates a starting lifecycle.
    #[must_use]
    pub fn starting() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(STARTING)),
        }
    }

    /// Marks the startup complete.
    pub fn mark_ready(&self) {
        self.state.store(READY, Ordering::Release);
    }

    /// Starts drain and makes readiness fail.
    pub fn begin_drain(&self) {
        self.state.store(DRAINING, Ordering::Release);
    }

    /// Reports whether startup has completed and drain has not begun.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.state.load(Ordering::Acquire) == READY
    }
}

/// What the operator routes report.
#[derive(Debug, Clone)]
pub struct OperatorState {
    lifecycle: Lifecycle,
    database: Database,
    bus: Option<Readiness>,
}

impl OperatorState {
    /// The state of a service without a bus.
    #[must_use]
    pub const fn new(lifecycle: Lifecycle, database: Database) -> Self {
        Self {
            lifecycle,
            database,
            bus: None,
        }
    }

    /// Requires every component of `bus` for readiness.
    #[must_use]
    pub fn with_bus(mut self, bus: Readiness) -> Self {
        self.bus = Some(bus);
        self
    }
}

/// Builds the loopback operator router.
pub fn admin_router(state: OperatorState) -> Router {
    Router::new()
        .route("/live", get(live))
        .route("/ready", get(ready))
        .route("/metrics", get(metrics))
        .route("/version", get(version))
        .with_state(state)
        .layer(middleware::from_fn(no_store))
}

async fn live() -> StatusCode {
    StatusCode::OK
}

/// The readiness answer: the status, and each component of the bus that is down with its fixed
/// reason, so an operator sees what fails instead of a bare 503.
async fn ready(State(state): State<OperatorState>) -> (StatusCode, Json<serde_json::Value>) {
    let bus_ready = state.bus.as_ref().is_none_or(Readiness::is_ready);
    let failing: Vec<String> = state
        .bus
        .as_ref()
        .map_or_default(Readiness::components)
        .into_iter()
        .filter_map(|(name, state)| match state {
            ComponentState::Down(reason) => Some(format!("{name}: {reason}")),
            _ => None,
        })
        .collect();
    let status = if state.lifecycle.is_ready() && bus_ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(serde_json::json!({ "ready": status == StatusCode::OK, "failing": failing })),
    )
}

async fn metrics(State(state): State<OperatorState>) -> String {
    let mut output =
        "# TYPE github_catalog_process_info gauge\ngithub_catalog_process_info 1\n".to_owned();
    match undeliverable(&state.database).await {
        Ok(count) => {
            output.push_str("# TYPE github_catalog_outbox_undeliverable gauge\n");
            output.push_str("github_catalog_outbox_undeliverable ");
            output.push_str(&count.to_string());
            output.push('\n');
        }
        // No line is better than a wrong number.
        Err(error) => tracing::warn!(%error, "the outbox could not be counted"),
    }
    output
}

/// How many messages will never be published, because the broker cannot take them.
async fn undeliverable(database: &Database) -> Result<i64, PersistenceError> {
    let mut connection = database
        .pool()
        .acquire()
        .await
        .map_err(PersistenceError::Query)?;
    let stats = messaging::outbox()?
        .stats(&mut connection)
        .await
        .map_err(PersistenceError::Query)?;
    Ok(stats.undeliverable)
}

async fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

async fn no_store(request: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
