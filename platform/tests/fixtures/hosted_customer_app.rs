//! A customer app for the hosted app-hosting test (`tests/hosted_app_hosting.rs`). It is a real process in a
//! digest-pinned OCI image that `melt deploy` runs, not a thread of the test. It does what a small customer app
//! does: serves a health route and exports its own OpenTelemetry to the Platform that enrolled it.
//!
//! Settings, all from the deploy spec:
//!
//! - `PORT`: where it serves, on `127.0.0.1`.
//! - `APP_VERSION`: the release it is, in its answers and in every span it exports (`app.version`).
//! - `APP_HEALTHY`: `0` makes `/healthz` answer 503, which is how a broken release is made.
//! - `OTEL_EXPORTER_OTLP_ENDPOINT`: the collector base, such as `https://<host>:<port>/v1/telemetry`.
//! - `OTEL_EXPORTER_OTLP_CONNECT`: optional `<address>:<port>` to connect to instead of resolving the endpoint's host.
//!   TLS still verifies the endpoint's host name. A workload on the unprivileged tier reaches only the ports its spec
//!   names, so it has no DNS server to ask (the `local-acme-separate-host` run of `hosted_app_hosting.rs`).
//! - `OTEL_TOKEN_FILE`: the ingest token, a mounted secret file, never an environment variable.
//! - `OTEL_CA_FILE`: the one authority the collector's certificate must chain to. The app trusts nothing else.
//! - `APP_TRACE_ID`: 32 hex digits, the trace every span of this app joins.
//!
//! It exports one span at start (retrying until the collector accepts it) and one more every few seconds, so a
//! restarted app is seen as a new span of the same trace. It never prints the token.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[path = "../../src/trust.rs"]
mod trust;

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// One POST of `body` to `<endpoint>/v1/traces`, over TLS to the authority in `ca`. Returns the HTTP status, and
/// prints the answer's body when it is not a 200, so a refusal is named in the container log.
fn post(
    endpoint: &str,
    tls: &Arc<rustls::ClientConfig>,
    token: &str,
    body: &str,
) -> Result<u16, String> {
    let rest = endpoint
        .strip_prefix("https://")
        .ok_or("the collector must be an https URL")?;
    let (authority, base) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| format!("{host}: {e}"))?;
    let connect =
        std::env::var("OTEL_EXPORTER_OTLP_CONNECT").unwrap_or_else(|_| authority.to_string());
    let tcp = TcpStream::connect(&connect)
        .map_err(|e| format!("connect {connect} ({authority}): {e}"))?;
    tcp.set_read_timeout(Some(Duration::from_secs(10))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let conn = rustls::ClientConnection::new(tls.clone(), name).map_err(|e| e.to_string())?;
    let mut stream = rustls::StreamOwned::new(conn, tcp);
    let request = format!(
        "POST /{}/v1/traces HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        base.trim_matches('/'),
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    let mut reply = Vec::new();
    // A close without a close_notify still carries a whole answer.
    let _ = stream.read_to_end(&mut reply);
    let text = String::from_utf8_lossy(&reply);
    let status: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("no HTTP status in the answer: {text:?}"))?;
    if status != 200 {
        eprintln!("collector answer: {}", text.replace("\r\n", " | "));
    }
    Ok(status)
}

fn span(trace: &str, version: &str, seq: u64) -> String {
    let start = now_ns();
    let id = format!(
        "{:016x}",
        (start as u64) ^ (seq.wrapping_mul(0x9E37_79B9) | 1)
    );
    serde_json::json!({ "resourceSpans": [{
        "resource": { "attributes": [
            { "key": "service.name", "value": { "stringValue": "customer-app" } },
        ]},
        "scopeSpans": [{ "scope": { "name": "customer-app" }, "spans": [{
            "traceId": trace, "spanId": id, "name": "customer.app.alive", "kind": 1,
            "startTimeUnixNano": start.to_string(), "endTimeUnixNano": (start + 1000).to_string(),
            "attributes": [
                { "key": "app.version", "value": { "stringValue": version } },
                { "key": "app.pid", "value": { "intValue": std::process::id().to_string() } },
            ],
        }]}]
    }]})
    .to_string()
}

fn export_loop() {
    let (endpoint, trace, version) = (
        var("OTEL_EXPORTER_OTLP_ENDPOINT"),
        var("APP_TRACE_ID"),
        var("APP_VERSION"),
    );
    // The unprivileged tier has no mount namespace, so a mounted secret is found through `MELT_MOUNT_<TARGET>`.
    let mounted = |name: &str| melt_core::mount::host_path_env(std::path::Path::new(&var(name)));
    let tls = trust::client_config(&mounted("OTEL_CA_FILE")).unwrap_or_else(|e| panic!("{e}"));
    let token = std::fs::read_to_string(mounted("OTEL_TOKEN_FILE"))
        .expect("the token file")
        .trim()
        .to_string();
    let mut seq = 0u64;
    loop {
        seq += 1;
        match post(&endpoint, &tls, &token, &span(&trace, &version, seq)) {
            Ok(200) => std::thread::sleep(Duration::from_secs(3)),
            Ok(status) => {
                eprintln!("collector answered {status}");
                std::thread::sleep(Duration::from_millis(500));
            }
            Err(e) => {
                eprintln!("export failed: {e}");
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

fn main() {
    let port = var("PORT");
    let version = var("APP_VERSION");
    let healthy = std::env::var("APP_HEALTHY").map_or(true, |v| v != "0");
    let listener = TcpListener::bind(format!("127.0.0.1:{port}")).expect("bind");
    std::thread::spawn(export_loop);
    for stream in listener.incoming().flatten() {
        let mut stream = stream;
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut buf = [0u8; 1024];
        let n = stream.read(&mut buf).unwrap_or(0);
        let head = String::from_utf8_lossy(&buf[..n]);
        let path = head.split_whitespace().nth(1).unwrap_or("/");
        let (status, body) = match path {
            "/healthz" if healthy => ("200 OK", "ok".to_string()),
            "/healthz" => ("503 Service Unavailable", "unhealthy".to_string()),
            "/version" => ("200 OK", version.clone()),
            _ => ("404 Not Found", "not found".to_string()),
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
}
