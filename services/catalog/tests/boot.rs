//! Real process startup test.

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

mod reserved_port;
mod service_process;
use reserved_port::reserve_address;
use service_process::{ServiceProcess, service_command};

#[tokio::test]
async fn configured_process_serves_distinct_operator_and_domain_listeners_and_stops_on_sigterm()
-> Result<(), Box<dyn std::error::Error>> {
    let database = ratatoskr_github_catalog::test_support::TestDatabase::create().await?;
    let database_name: String = sqlx::query_scalar("select current_database()")
        .fetch_one(database.database.pool())
        .await?;
    let database_url = test_database_url(&database_name)?;
    let (admin, api) = (reserve_address()?, reserve_address()?);
    let check = service_command(&admin, &api, &database_url)
        .arg("check-config")
        .status()?;
    assert!(check.success());

    let command = service_command(&admin, &api, &database_url);
    let mut service = ServiceProcess::start(command, admin, api)?;
    let result = exercise_process(&mut service);
    let stopped = service.stop(Duration::from_secs(2));

    database.cleanup().await?;
    result?;
    stopped
}

/// The error of a test names the reason that the process wrote before it ended.
#[tokio::test]
async fn a_process_that_cannot_listen_reports_the_reason() -> Result<(), Box<dyn std::error::Error>>
{
    let database = ratatoskr_github_catalog::test_support::TestDatabase::create().await?;
    let database_name: String = sqlx::query_scalar("select current_database()")
        .fetch_one(database.database.pool())
        .await?;
    let (admin, api) = (reserve_address()?, reserve_address()?);
    let _occupied = TcpListener::bind(admin.address)?;
    let command = service_command(&admin, &api, &test_database_url(&database_name)?);
    let mut service = ServiceProcess::start(command, admin, api)?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let error = loop {
        if let Err(error) = service.check_running() {
            break error.to_string();
        }
        if Instant::now() >= deadline {
            return Err("the process runs without its listener".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    assert!(
        error.contains("exit status: 1") && error.contains("listener could not be bound"),
        "{error}"
    );
    database.cleanup().await?;
    Ok(())
}

fn exercise_process(service: &mut ServiceProcess) -> Result<(), Box<dyn std::error::Error>> {
    let (admin_address, api_address) = (service.admin, service.api);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        service.check_running()?;
        if http_status(admin_address, "/ready").is_ok_and(|status| status == 200) {
            break;
        }
        if Instant::now() >= deadline {
            return Err("readiness did not arrive".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(http_status(admin_address, "/live")?, 200);
    assert_eq!(http_status(admin_address, "/metrics")?, 200);
    assert_eq!(http_status(admin_address, "/version")?, 200);
    assert_eq!(http_status(admin_address, "/unrelated")?, 404);
    assert_eq!(
        http_status(api_address, "/unrelated")?,
        404,
        "the separately configured domain listener must accept HTTP"
    );
    Ok(())
}

fn http_status(address: SocketAddr, path: &str) -> Result<u16, Box<dyn std::error::Error>> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(100))?;
    stream.set_read_timeout(Some(Duration::from_millis(200)))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let status = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .ok_or("missing HTTP status")?
        .parse()?;
    Ok(status)
}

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
