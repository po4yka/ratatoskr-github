//! The real process and its broker: the service serves while the broker is down, says so on `/ready`,
//! and becomes ready when the broker answers.

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use ratatoskr_github_catalog::test_support::TestDatabase;

mod bus_support;
mod reserved_port;
mod service_process;
use bus_support::{BROKER, GITHUB_DURABLES, TestResult, broker_url, provision, proxy_at};
use reserved_port::reserve_address;
use service_process::{ServiceProcess, service_command};

#[expect(
    clippy::disallowed_methods,
    reason = "test-only database location is not process configuration"
)]
fn test_database_url(database_name: &str) -> Result<String, Box<dyn std::error::Error>> {
    let admin_url = std::env::var("GITHUB_CATALOG_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://github:github@127.0.0.1:5435/github".to_owned());
    let (server, _) = admin_url
        .rsplit_once('/')
        .ok_or("invalid test database URL")?;
    Ok(format!("{server}/{database_name}"))
}

fn http_status(address: SocketAddr, path: &str) -> Result<u16, Box<dyn std::error::Error>> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(100))?;
    stream.set_read_timeout(Some(Duration::from_millis(300)))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    Ok(response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .ok_or("missing HTTP status")?
        .parse()?)
}

/// Waits until `/ready` answers `expected`. The process must keep running.
async fn wait_for_readiness(service: &mut ServiceProcess, expected: u16) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        service.check_running()?;
        if http_status(service.admin, "/ready").is_ok_and(|status| status == expected) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("/ready did not answer {expected}").into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn follow_the_broker(service: &mut ServiceProcess, bus: SocketAddr) -> TestResult {
    let _broker = BROKER.lock().await;
    let url = broker_url();
    let client = async_nats::connect(&url).await?;
    provision(&client, &GITHUB_DURABLES).await?;
    let target: SocketAddr = url.trim_start_matches("nats://").parse()?;

    wait_for_readiness(service, 503).await?;
    assert_eq!(http_status(service.admin, "/live")?, 200);
    assert_eq!(
        http_status(service.api, "/v1/capabilities")?,
        200,
        "the domain routes answer without the broker"
    );

    let proxy = proxy_at(bus, target).await?;
    wait_for_readiness(service, 200).await?;

    proxy.sever.send(true)?;
    wait_for_readiness(service, 503).await?;

    let _proxy = proxy_at(bus, target).await?;
    wait_for_readiness(service, 200).await?;

    service.stop(Duration::from_secs(10))
}

#[tokio::test]
async fn the_process_serves_without_the_broker_and_is_ready_when_it_answers() -> TestResult {
    let database = TestDatabase::create().await?;
    let database_name: String = sqlx::query_scalar("select current_database()")
        .fetch_one(database.database.pool())
        .await?;
    let (admin, api, bus) = (reserve_address()?, reserve_address()?, reserve_address()?);
    let mut command = service_command(&admin, &api, &test_database_url(&database_name)?);
    command.env("RATATOSKR__BUS__URL", format!("nats://{}", bus.address));
    let mut service = ServiceProcess::start(command, admin, api)?;
    let outcome = follow_the_broker(&mut service, bus.address).await;
    drop(service);
    outcome?;
    database.cleanup().await?;
    Ok(())
}
