//! Boot contract tests: the acceptance that the service runs locally.
//!
//! Spawns the built binary as a child process with a minimal environment and
//! asserts the observable startup contract end to end.

// Test bodies fail through `panic!` by design; assertions are the contract.
#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "test failures report through panics"
)]

#[path = "common/database.rs"]
mod database;
#[path = "common/service.rs"]
#[allow(
    dead_code,
    reason = "the shared service helper offers more than this test uses"
)]
mod service;

use database::DisposableDatabase;
use service::ServiceProcess;

/// Minimal HTTP probing without a client dependency: hand-rolled requests.
mod reqwestless {
    use std::io::{Read as _, Write as _};
    use std::time::Duration;

    pub(crate) struct Status {
        pub code: u16,
        pub body: String,
    }

    fn request(port: u16, target: &str) -> Result<Status, String> {
        let head = format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        raw(port, &head, &[])
    }

    pub(crate) async fn probe_live(port: u16) -> Result<Status, String> {
        tokio::task::spawn_blocking(move || request(port, "/health/live"))
            .await
            .map_err(|error| format!("the blocking probe task failed: {error}"))?
    }

    /// The readiness once it is 200, or the last answer after 20 seconds: the service listens
    /// before the first probe of every task ended.
    pub(crate) async fn await_ready(port: u16) -> Result<Status, String> {
        tokio::task::spawn_blocking(move || {
            let start = std::time::Instant::now();
            loop {
                let answer = request(port, "/health/ready")?;
                if answer.code == 200 || start.elapsed() > Duration::from_secs(20) {
                    return Ok(answer);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        })
        .await
        .map_err(|error| format!("the blocking probe task failed: {error}"))?
    }

    /// One raw request with an arbitrary method, target and body; `GET /` style probing for any
    /// plane. Returns the status line code and the body text.
    pub(crate) async fn exchange(
        port: u16,
        method: &'static str,
        target: &'static str,
    ) -> Result<Status, String> {
        tokio::task::spawn_blocking(move || {
            let head = format!(
                "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            raw(port, &head, &[])
        })
        .await
        .map_err(|error| format!("the blocking request task failed: {error}"))?
    }

    fn raw(port: u16, head: &str, body: &[u8]) -> Result<Status, String> {
        use std::net::TcpStream;

        let mut stream =
            TcpStream::connect(("127.0.0.1", port)).map_err(|error| format!("connect: {error}"))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|error| format!("read timeout: {error}"))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(|error| format!("write timeout: {error}"))?;
        stream
            .write_all(head.as_bytes())
            .map_err(|error| format!("write: {error}"))?;
        stream
            .write_all(body)
            .map_err(|error| format!("write body: {error}"))?;
        let mut buffer = Vec::new();
        stream
            .read_to_end(&mut buffer)
            .map_err(|error| format!("read: {error}"))?;
        if buffer.is_empty() {
            return Err("empty response".to_owned());
        }
        let text = String::from_utf8_lossy(&buffer);
        let code: u16 = text
            .split_whitespace()
            .nth(1)
            .ok_or_else(|| format!("no status line in {text:?}"))?
            .parse()
            .map_err(|error| format!("status parse: {error} from {text:?}"))?;
        let response_body = text
            .split_once("\r\n\r\n")
            .map_or_default(|(_, body)| body.to_owned());
        Ok(Status {
            code,
            body: response_body,
        })
    }

    /// A raw `POST /exports` with the receipt's required headers.
    pub(crate) async fn post_export(
        port: u16,
        token: &str,
        body: &'static [u8],
    ) -> Result<Status, String> {
        let head = format!(
            "POST /exports HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nX-Ratatoskr-Acquisition: consumer_export\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        tokio::task::spawn_blocking(move || raw(port, &head, body))
            .await
            .map_err(|error| format!("the blocking post task failed: {error}"))?
    }
}

/// The full local acceptance: live answers, ready answers without a database,
/// and stdout carries structured JSON lines with a level field.
#[tokio::test(flavor = "multi_thread")]
async fn boot_serves_health_and_logs_structured_lines() -> Result<(), Box<dyn std::error::Error>> {
    let blob_root = tempfile::tempdir()?;
    let mut service = ServiceProcess::start(blob_root.path(), &[])?;

    let live = reqwestless::probe_live(service.admin_port).await?;
    assert_eq!(live.code, 200, "liveness must be 200");
    let json = serde_json::from_str::<serde_json::Value>(&live.body)?;
    assert_eq!(json.get("state").and_then(|s| s.as_str()), Some("live"));

    let ready = reqwestless::await_ready(service.admin_port).await?;
    assert_eq!(ready.code, 200, "no database configured means ready");
    let json =
        serde_json::from_str::<serde_json::Value>(&ready.body).expect("ready body must be JSON");
    assert_eq!(json.get("state").and_then(|s| s.as_str()), Some("ready"));

    let checks: Vec<_> = json["checks"]
        .as_array()
        .ok_or("no checks")?
        .iter()
        .filter_map(|check| check["name"].as_str())
        .collect();
    assert_eq!(
        checks,
        ["blob_store", "drain", "startup"],
        "a part that is not configured has no check"
    );

    // Structured output: every stdout line so far parses as JSON with a level.
    let mut seen_startup_line = false;
    for line in service.output() {
        let record = serde_json::from_str::<serde_json::Value>(line).unwrap_or_else(|error| {
            panic!("every stdout line must be JSON, got {line:?}: {error}")
        });
        assert!(
            record.get("level").is_some(),
            "every stdout line must carry a level field: {line}"
        );
        // tracing-subscriber nests the event message under `fields`.
        let message = record.get("message").and_then(|m| m.as_str()).or_else(|| {
            record
                .get("fields")
                .and_then(|fields| fields.get("message"))
                .and_then(|m| m.as_str())
        });
        if message == Some("starting") {
            seen_startup_line = true;
        }
    }
    assert!(
        seen_startup_line,
        "the process must log one structured startup record"
    );
    Ok(())
}

/// A synthetic archive body: opaque bytes at the receipt stage.
const BODY: &[u8] = b"PK\x03\x04 ratatoskr synthetic export fixture";

/// The full receipt acceptance: with staging, tenant tokens, blob root and a
/// database configured, `POST /exports` stores fresh content once and then
/// answers duplicate for the identical re-upload. Skips without the database
/// URL exactly like the schema integration tests.
#[tokio::test(flavor = "multi_thread")]
async fn receipt_route_serves_end_to_end_when_configured() -> Result<(), Box<dyn std::error::Error>>
{
    if database::server_url().is_none() {
        eprintln!("skipping: CHATGPT_TEST_DATABASE_URL is not set");
        return Ok(());
    }
    let database = DisposableDatabase::create().await;

    let blob_root = tempfile::tempdir()?;
    let staging_root = tempfile::tempdir()?;
    let service = ServiceProcess::start(
        blob_root.path(),
        &[
            (
                "RATATOSKR__STORAGE__RECEIPT_STAGING_ROOT",
                staging_root.path().display().to_string(),
            ),
            (
                "RATATOSKR__RECEIPT__TENANT_TOKENS",
                "e2e-token=acc-e2e".to_owned(),
            ),
            ("RATATOSKR__STORAGE__DATABASE_URL", database.url.clone()),
        ],
    )?;
    let receipt_port = service.receipt_port.ok_or("no receipt listener")?;

    let first = reqwestless::post_export(receipt_port, "e2e-token", BODY).await?;
    assert_eq!(
        first.code, 201,
        "fresh content answers stored: {}",
        first.body
    );
    let json = serde_json::from_str::<serde_json::Value>(&first.body)?;
    assert_eq!(json.get("outcome").and_then(|v| v.as_str()), Some("stored"));

    let second = reqwestless::post_export(receipt_port, "e2e-token", BODY).await?;
    assert_eq!(second.code, 200, "identical content answers duplicate");
    let json = serde_json::from_str::<serde_json::Value>(&second.body)?;
    assert_eq!(
        json.get("outcome").and_then(|v| v.as_str()),
        Some("duplicate")
    );
    drop(service);
    database.remove().await;
    Ok(())
}

fn status_of(
    result: Result<reqwestless::Status, String>,
) -> Result<reqwestless::Status, Box<dyn std::error::Error>> {
    result.map_err(Into::into)
}

/// XR-021 CONTRACTS.md R2-01: Edge probes 127.0.0.1:8096 for the receipt and the operator plane
/// stays host-only. With a database and a staging root the receipt and capability routes answer on
/// the receipt listener only, and the operator routes answer on the operator listener only.
#[tokio::test(flavor = "multi_thread")]
async fn receipt_and_operator_planes_are_separate_listeners()
-> Result<(), Box<dyn std::error::Error>> {
    let database = DisposableDatabase::create().await;
    let blob_root = tempfile::tempdir()?;
    let staging_root = tempfile::tempdir()?;
    let service = ServiceProcess::start(
        blob_root.path(),
        &[
            (
                "RATATOSKR__STORAGE__RECEIPT_STAGING_ROOT",
                staging_root.path().display().to_string(),
            ),
            ("RATATOSKR__STORAGE__DATABASE_URL", database.url.clone()),
        ],
    )?;
    let admin_port = service.admin_port;
    let receipt_port = service.receipt_port.ok_or("no receipt listener")?;

    let capabilities =
        status_of(reqwestless::exchange(receipt_port, "GET", "/v1/capabilities").await)?;
    assert_eq!(
        capabilities.code, 200,
        "the receipt listener serves the capability document"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&capabilities.body)?,
        ratatoskr_ai_archive_contracts::platform_receipt::receipt_capability_document("chatgpt")
    );

    let receipt =
        status_of(reqwestless::exchange(receipt_port, "POST", "/v1/ai-archives/receipt").await)?;
    assert_eq!(
        receipt.code, 401,
        "a receipt with no claims is unauthenticated"
    );
    let envelope: ratatoskr_error_contracts::ErrorEnvelope = serde_json::from_str(&receipt.body)?;
    assert_eq!(envelope.code.as_str(), "chatgpt.auth.unauthenticated");

    let read =
        status_of(reqwestless::exchange(receipt_port, "GET", "/v1/chatgpt/conversations").await)?;
    assert_eq!(read.code, 401, "a read without a user is unauthenticated");
    let envelope: ratatoskr_error_contracts::ErrorEnvelope = serde_json::from_str(&read.body)?;
    assert_eq!(envelope.code.as_str(), "chatgpt.auth.unauthenticated");

    // The refusal of an empty body, not the bare 404 of a peer that is not on this host.
    let restatement = status_of(
        reqwestless::exchange(receipt_port, "POST", "/internal/library/restatements").await,
    )?;
    assert_eq!(restatement.code, 400, "Knowledge is on this host");
    let envelope: ratatoskr_error_contracts::ErrorEnvelope =
        serde_json::from_str(&restatement.body)?;
    assert_eq!(envelope.code.as_str(), "chatgpt.library.invalid_request");

    for operator_route in ["/metrics", "/health/ready", "/health/live", "/version"] {
        let on_receipt =
            status_of(reqwestless::exchange(receipt_port, "GET", operator_route).await)?;
        assert_eq!(
            on_receipt.code, 404,
            "{operator_route} is never served on the receipt listener"
        );
    }
    let ready = status_of(reqwestless::await_ready(admin_port).await)?;
    assert_eq!(ready.code, 200, "the operator listener serves readiness");

    let capability_on_operator =
        status_of(reqwestless::exchange(admin_port, "GET", "/v1/capabilities").await)?;
    assert_eq!(
        capability_on_operator.code, 404,
        "the capability route is never served on the operator listener"
    );
    let receipt_on_operator =
        status_of(reqwestless::exchange(admin_port, "POST", "/v1/ai-archives/receipt").await)?;
    assert_eq!(
        receipt_on_operator.code, 404,
        "the receipt route is never served on the operator listener"
    );
    let read_on_operator =
        status_of(reqwestless::exchange(admin_port, "GET", "/v1/chatgpt/conversations").await)?;
    assert_eq!(
        read_on_operator.code, 404,
        "the read routes are never served on the operator listener"
    );
    drop(service);
    database.remove().await;
    Ok(())
}

/// Without a database and a staging root the receipt route is not mounted: no receipt listener is
/// bound and the capability route is absent everywhere.
#[tokio::test(flavor = "multi_thread")]
async fn no_receipt_listener_is_bound_without_a_database_and_a_staging_root()
-> Result<(), Box<dyn std::error::Error>> {
    let blob_root = tempfile::tempdir()?;
    // The test holds the configured address for its whole run. A service that tried to bind it
    // would exit with a bind error and never listen.
    let held = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let service = ServiceProcess::start(
        blob_root.path(),
        &[(
            "RATATOSKR__RECEIPT__LISTEN_ADDRESS",
            held.local_addr()?.to_string(),
        )],
    )?;
    let live = status_of(reqwestless::probe_live(service.admin_port).await)?;
    assert_eq!(live.code, 200, "liveness must be 200");
    assert_eq!(
        service.receipt_port, None,
        "no receipt listener is bound when the receipt route is not mounted"
    );
    let capability_on_operator =
        status_of(reqwestless::exchange(service.admin_port, "GET", "/v1/capabilities").await)?;
    assert_eq!(capability_on_operator.code, 404);
    Ok(())
}

/// A service that cannot start ends the wait at once, with its exit status, although something else
/// accepts connections on its address.
#[test]
fn a_service_that_exits_before_it_listens_is_reported() -> Result<(), Box<dyn std::error::Error>> {
    let blob_root = tempfile::tempdir()?;
    let held = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let outcome = ServiceProcess::start(
        blob_root.path(),
        &[(
            "RATATOSKR__ADMIN__LISTEN_ADDRESS",
            held.local_addr()?.to_string(),
        )],
    );
    let error = outcome
        .err()
        .ok_or("the address is taken, so the service cannot listen")?;
    // Status 1 is the failed bind; an invalid configuration would exit with 78.
    assert_eq!(
        error,
        "the service exited before it listened: exit status: 1"
    );
    Ok(())
}

/// XR-021 CONTRACTS.md R2-10: the shipped operator example loads through the service's own
/// configuration loader, so a renamed key, or a flow that silently stops being enabled, fails the
/// gate instead of rotting in a file nobody loads.
#[test]
fn the_shipped_example_loads() -> Result<(), Box<dyn std::error::Error>> {
    use secrecy::ExposeSecret as _;

    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../deploy/systemd/chatgpt.conf.example"
    );
    let text = std::fs::read_to_string(path)?;
    let entries: Vec<(String, String)> = text
        .lines()
        .filter(|line| !line.trim_start().starts_with('#') && !line.trim().is_empty())
        .map(|line| {
            let (key, value) = line
                .split_once('=')
                .unwrap_or_else(|| panic!("every setting is KEY=value, got {line:?}"));
            (key.to_owned(), value.to_owned())
        })
        .collect();

    let config = ratatoskr_chatgpt_archive::config::Config::from_environment(entries.clone())
        .map_err(|error| format!("the example does not load: {error}"))?;

    assert_eq!(config.admin.listen_address.to_string(), "127.0.0.1:9085");
    assert_eq!(config.receipt.listen_address.to_string(), "127.0.0.1:8096");
    assert!(
        config.storage.database_url.is_some(),
        "the receipt flow needs a database"
    );
    assert!(
        config
            .storage
            .blob_root
            .is_some_and(|root| root.is_absolute()),
        "the blob root is an absolute path"
    );
    assert!(
        config
            .storage
            .receipt_staging_root
            .is_some_and(|root| root.is_absolute()),
        "the receipt route mounts only with a staging root"
    );
    assert_eq!(
        config.receipt.platform_accounts.len(),
        1,
        "without an account mapping the receipt knows no tenant and emits no fact"
    );
    assert_eq!(
        config
            .receipt
            .event_bus_url
            .as_ref()
            .map(|url| url.expose_secret().to_owned())
            .as_deref(),
        Some("nats://127.0.0.1:4222")
    );
    assert_eq!(
        config.receipt.event_bus_nkey_seed_path,
        Some(std::path::PathBuf::from("/etc/ratatoskr/chatgpt.nkey"))
    );
    assert_eq!(config.receipt.max_event_bytes, 8_000_000);
    for secret in entries
        .iter()
        .filter(|(_, value)| value.contains("CHANGE-ME"))
    {
        assert!(
            secret.0 == "RATATOSKR__STORAGE__DATABASE_URL",
            "only the database password is a placeholder, got {}",
            secret.0
        );
    }
    assert!(
        text.contains("emits no `ai_archive.*` fact")
            && text.contains("refused with `403 chatgpt.account.unmapped`"),
        "the mapping comment says what an unmapped account does"
    );
    Ok(())
}
