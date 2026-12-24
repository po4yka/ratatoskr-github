//! Execution of the accepted synchronization commands beside the relay and the consumers.

use std::time::Duration;

use ratatoskr_github_catalog::provider::ReqwestGithubApi;
use ratatoskr_github_catalog::rate_limit::RateLimitLedger;
use ratatoskr_github_catalog::{
    CredentialKey, Database, SyncCommandError, SyncStep, run_next_sync_command,
};
use tokio::sync::watch;

/// How often the queue is read while no command is due.
const POLL: Duration = Duration::from_secs(1);

/// The one worker of the queue; two at once would scan the same run twice.
#[derive(Debug)]
pub struct SyncWorker {
    github: ReqwestGithubApi,
    key: Option<CredentialKey>,
    ledger: RateLimitLedger,
}

impl SyncWorker {
    /// Builds the worker. Without a key no token can be read, so every command fails its operation.
    #[must_use]
    pub fn new(github: ReqwestGithubApi, key: Option<CredentialKey>) -> Self {
        Self {
            github,
            key,
            ledger: RateLimitLedger::new(),
        }
    }

    /// Runs due commands until `shutdown` is signalled.
    pub(crate) async fn run(
        self,
        database: Database,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), SyncCommandError> {
        let mut ticker = tokio::time::interval(POLL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // cancel-safe: Interval::tick and watch::Receiver::wait_for retain no partial work.
            tokio::select! {
                biased;
                _ = shutdown.wait_for(|stopping| *stopping) => return Ok(()),
                _ = ticker.tick() => {}
            }
            loop {
                // A command is a series of transactions with a checkpoint for each page, so
                // abandoning it on shutdown leaves it queued and the next start resumes it.
                let step = tokio::select! {
                    biased;
                    _ = shutdown.wait_for(|stopping| *stopping) => return Ok(()),
                    step = run_next_sync_command(
                        &database,
                        &self.github,
                        self.key.as_ref(),
                        &self.ledger,
                    ) => step?,
                };
                if step == SyncStep::Idle {
                    break;
                }
            }
        }
    }
}
