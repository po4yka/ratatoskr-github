//! Ports for the servers that a test starts and that cannot tell which port they took.

use std::fs::File;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicU16, Ordering};

/// The kernel gives a port of its ephemeral range to a listener on port 0 and to an outgoing
/// connection at any moment. That range starts at 32768 on Linux and higher elsewhere, so it never
/// gives one of these.
const FIRST_PORT: u16 = 21_000;
const PORTS: u16 = 8_000;

static NEXT: AtomicU16 = AtomicU16::new(0);

/// A loopback address that belongs to one test until this value is dropped. Keep it for as long as
/// the server runs.
#[derive(Debug)]
pub(crate) struct ReservedAddress {
    pub(crate) address: SocketAddr,
    /// Every test process on the machine asks for this lock before it uses the port.
    _lock: File,
}

/// Reserves an address on which nothing listens.
pub(crate) fn reserve_address() -> Result<ReservedAddress, Box<dyn std::error::Error>> {
    let directory = std::env::temp_dir().join("ratatoskr-github-test-ports");
    std::fs::create_dir_all(&directory)?;
    // Processes start at different ports, so that they rarely ask for the same lock.
    let start = u16::try_from(std::process::id() % u32::from(PORTS))?;
    for _ in 0..PORTS {
        let offset = (start + NEXT.fetch_add(1, Ordering::Relaxed) % PORTS) % PORTS;
        let port = FIRST_PORT + offset;
        let lock = File::create(directory.join(port.to_string()))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => continue,
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        // A program that is not a test can hold the port.
        if TcpListener::bind(address).is_ok() {
            return Ok(ReservedAddress {
                address,
                _lock: lock,
            });
        }
    }
    Err("every port for the tests is taken".into())
}
