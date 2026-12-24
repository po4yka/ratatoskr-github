//! The real process and its broker: the service serves while the broker is down, says so on `/ready`,
//! and becomes ready when the broker answers.

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ratatoskr_github_catalog::test_support::TestDatabase;

mod bus_support;
use bus_support::{
    BROKER, GITHUB_DURABLES, TestResult, broker_url, free_address, provision, proxy_at,
};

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
async fn wait_for_readiness(child: &mut Child, address: SocketAddr, expected: u16) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(
                format!("the process ended while {expected} was expected: {status}").into(),
            );
        }
        if http_status(address, "/ready").is_ok_and(|status| status == expected) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("/ready did not answer {expected}").into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn follow_the_broker(
    child: &mut Child,
    (admin, api, bus): (SocketAddr, SocketAddr, SocketAddr),
) -> TestResult {
    let _broker = BROKER.lock().await;
    let url = broker_url();
    let client = async_nats::connect(&url).await?;
    provision(&client, &GITHUB_DURABLES).await?;
    let target: SocketAddr = url.trim_start_matches("nats://").parse()?;

    wait_for_readiness(child, admin, 503).await?;
    assert_eq!(http_status(admin, "/live")?, 200);
    assert_eq!(
        http_status(api, "/v1/capabilities")?,
        200,
        "the domain routes answer without the broker"
    );

    let proxy = proxy_at(bus, target).await?;
    wait_for_readiness(child, admin, 200).await?;

    proxy.sever.send(true)?;
    wait_for_readiness(child, admin, 503).await?;

    let _proxy = proxy_at(bus, target).await?;
    wait_for_readiness(child, admin, 200).await?;

    let signalled = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    assert!(signalled.success());
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            return Err("the process did not stop within the shutdown bound".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(status.success(), "a requested stop is a success: {status}");
    Ok(())
}

#[tokio::test]
async fn the_process_serves_without_the_broker_and_is_ready_when_it_answers() -> TestResult {
    let database = TestDatabase::create().await?;
    let database_name: String = sqlx::query_scalar("select current_database()")
        .fetch_one(database.database.pool())
        .await?;
    let (admin, api, bus) = (free_address()?, free_address()?, free_address()?);
    let mut child = Command::new(env!("CARGO_BIN_EXE_ratatoskr-github-catalog"))
        .env("RATATOSKR__ADMIN__LISTEN_ADDRESS", admin.to_string())
        .env("RATATOSKR__API__LISTEN_ADDRESS", api.to_string())
        .env(
            "RATATOSKR__STORAGE__DATABASE_URL",
            test_database_url(&database_name)?,
        )
        .env("RATATOSKR__BUS__URL", format!("nats://{bus}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let outcome = follow_the_broker(&mut child, (admin, api, bus)).await;
    if child.try_wait()?.is_none() {
        child.kill()?;
        child.wait()?;
    }
    outcome?;
    database.cleanup().await?;
    Ok(())
}
