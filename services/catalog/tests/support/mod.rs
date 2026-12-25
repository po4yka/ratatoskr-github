use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::reserved_port::reserve_address;
use crate::service_process::{ServiceProcess, service_command};

pub(crate) const KEY_HEX: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) body: String,
}

/// Starts the service with a credential key and waits until it is ready.
pub(crate) fn start_service(
    database_url: &str,
    provider_base_url: &str,
) -> Result<ServiceProcess, Box<dyn std::error::Error>> {
    let (admin, api) = (reserve_address()?, reserve_address()?);
    let mut command = service_command(&admin, &api, database_url);
    command
        .env("RATATOSKR__PROVIDER__BASE_URL", provider_base_url)
        .env("RATATOSKR__CREDENTIALS__ENCRYPTION_KEY_HEX", KEY_HEX)
        .env("RATATOSKR__CREDENTIALS__KEY_VERSION", "test-key");
    let mut service = ServiceProcess::start(command, admin, api)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        service.check_running()?;
        if http_status(service.admin, "/ready").is_ok_and(|status| status == 200) {
            return Ok(service);
        }
        if Instant::now() >= deadline {
            return Err("readiness did not arrive".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(crate) fn http_json(
    address: SocketAddr,
    route: &str,
    user_id: &str,
    body: &serde_json::Value,
) -> Result<HttpResponse, Box<dyn std::error::Error>> {
    let body = body.to_string();
    send_request(
        address,
        &format!(
            "POST {route} HTTP/1.1\r\nHost: localhost\r\nx-ratatoskr-user-id: {user_id}\r\nx-ratatoskr-session-kind: telegram_mini_app\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
}

#[allow(
    dead_code,
    reason = "this shared module is compiled separately by tests that do not all issue GETs"
)]
pub(crate) fn http_get_json(
    address: SocketAddr,
    route: &str,
    user_id: &str,
) -> Result<HttpResponse, Box<dyn std::error::Error>> {
    send_request(
        address,
        &format!(
            "GET {route} HTTP/1.1\r\nHost: localhost\r\nx-ratatoskr-user-id: {user_id}\r\nConnection: close\r\n\r\n"
        ),
    )
}

fn send_request(
    address: SocketAddr,
    request: &str,
) -> Result<HttpResponse, Box<dyn std::error::Error>> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(200))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(request.as_bytes())?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or("missing HTTP response body")?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .ok_or("missing HTTP status")?
        .parse()?;
    Ok(HttpResponse {
        status,
        body: body.to_owned(),
    })
}

fn http_status(address: SocketAddr, route: &str) -> Result<u16, Box<dyn std::error::Error>> {
    let response = send_request(
        address,
        &format!("GET {route} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
    )?;
    Ok(response.status)
}

pub(crate) fn stop_service(service: &mut ServiceProcess) -> Result<(), Box<dyn std::error::Error>> {
    service.stop(Duration::from_secs(2))
}

#[expect(
    clippy::disallowed_methods,
    reason = "test-only database location is not process configuration"
)]
pub(crate) fn test_database_url(database_name: &str) -> Result<String, Box<dyn std::error::Error>> {
    let admin_url = std::env::var("GITHUB_CATALOG_TEST_DATABASE_URL")
        .unwrap_or_else(|_| "postgres://github:github@127.0.0.1:5435/github".to_owned());
    let (server, _) = admin_url
        .rsplit_once('/')
        .ok_or("invalid test database URL")?;
    Ok(format!("{server}/{database_name}"))
}
