//! The real service process on two reserved addresses.

use std::io::Read as _;
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::reserved_port::ReservedAddress;

/// A command of the service that listens on the two addresses.
pub(crate) fn service_command(
    admin: &ReservedAddress,
    api: &ReservedAddress,
    database_url: &str,
) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ratatoskr-github-catalog"));
    command
        .env(
            "RATATOSKR__ADMIN__LISTEN_ADDRESS",
            admin.address.to_string(),
        )
        .env("RATATOSKR__API__LISTEN_ADDRESS", api.address.to_string())
        .env("RATATOSKR__STORAGE__DATABASE_URL", database_url);
    command
}

/// A running service. It is killed when the test drops it without a stop.
pub(crate) struct ServiceProcess {
    child: Child,
    pub(crate) admin: SocketAddr,
    pub(crate) api: SocketAddr,
    _reserved: [ReservedAddress; 2],
}

impl ServiceProcess {
    /// Starts `command`, which [`service_command`] made for the same addresses.
    pub(crate) fn start(
        mut command: Command,
        admin: ReservedAddress,
        api: ReservedAddress,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self {
            // The log goes to standard output. Standard error gets the reason of a failed run only,
            // so it never fills the pipe.
            child: command
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()?,
            admin: admin.address,
            api: api.address,
            _reserved: [admin, api],
        })
    }

    /// Fails with the standard error of the process when it has ended.
    pub(crate) fn check_running(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let Some(status) = self.child.try_wait()? else {
            return Ok(());
        };
        let mut stderr = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            pipe.read_to_string(&mut stderr)?;
        }
        Err(format!("the process ended: {status}: {}", stderr.trim()).into())
    }

    /// Asks the process to stop, and fails when it does not stop within `limit` or stops with an
    /// error.
    pub(crate) fn stop(&mut self, limit: Duration) -> Result<(), Box<dyn std::error::Error>> {
        self.check_running()?;
        let signal = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()?;
        if !signal.success() {
            return Err("could not signal process".into());
        }
        let deadline = Instant::now() + limit;
        while self.child.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                return Err("process did not stop within the shutdown bound".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if self.child.wait()?.success() {
            return Ok(());
        }
        self.check_running()
    }
}

impl Drop for ServiceProcess {
    fn drop(&mut self) {
        let _killed = self.child.kill();
        let _reaped = self.child.wait();
    }
}
