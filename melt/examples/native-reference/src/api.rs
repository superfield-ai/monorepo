//! The reference api (feature `melt-native-reference-app-grant-host-e2e`, `melt/docs/design/deploy.md`).
//!
//! `api migrate` is a job: as the admin role, through its own CCSD broker, it applies the queue schema and grants
//! the application's group role. `api serve` is the service: HTTP on `REF_HTTP_ADDR` and the Melt queue API over
//! mutual-TLS QUIC on `REF_QUIC_ADDR`, reaching Postgres through its broker. No password is read anywhere.
//!
//! The queue API also serves the app op `reference.followup`: a worker that holds a live claim asks it, over QUIC,
//! to enqueue one more task. `GET /tasks/<id>` of the first task then names the follow-up.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use melt_core::Config;
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{AppOpCall, ControllerBinding, WorkerApiHandler, WorkerApiServer};
use melt_queue::{NewTask, Queue};
use melt_quic::{Identity, Trust};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

static STOP: AtomicBool = AtomicBool::new(false);
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// The app op a worker calls on a live claim to enqueue one more task.
const FOLLOWUP_OP: &str = "reference.followup";

/// Each task whose worker asked for a follow-up, with the follow-up's id.
type FollowUps = Arc<Mutex<HashMap<String, String>>>;

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// The statements `migrate` runs after the queue schema, for the group role `group` (already quoted).
fn grant_sql(group: &str) -> Vec<String> {
    vec![
        format!("GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO {group}"),
        format!("GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO {group}"),
        format!("ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {group}"),
        format!("ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT USAGE, SELECT ON SEQUENCES TO {group}"),
    ]
}

fn options(env: &Config) -> Result<ConnectOptions, String> {
    let mut o = ConnectOptions::from_config(env)?;
    o.timeout = Some(Duration::from_secs(30));
    Ok(o)
}

fn migrate(env: &Config) -> Result<(), String> {
    let opts = options(env)?;
    let group = env
        .require("REF_APP_GROUP")
        .unwrap_or("app_rw_grp")
        .to_string();
    let quoted =
        melt_pg::escape::quote_ident(&group).map_err(|e| format!("REF_APP_GROUP: {e:?}"))?;
    let until = std::time::Instant::now() + Duration::from_secs(60);
    let mut conn: Connection = loop {
        match Connection::connect(&opts) {
            Ok(c) => break c,
            Err(e) if std::time::Instant::now() >= until => return Err(format!("connect: {e}")),
            Err(_) => std::thread::sleep(Duration::from_secs(1)),
        }
    };
    melt_queue::apply(&mut conn).map_err(|e| format!("apply: {e}"))?;
    for sql in grant_sql(&quoted) {
        conn.batch_execute(&sql)
            .map_err(|e| format!("{sql}: {e}"))?;
    }
    // The scheduler reads the queue through this type's view, so the type has one.
    let agent_type = env
        .require("REF_AGENT_TYPE")
        .unwrap_or("worker")
        .to_string();
    melt_queue::views::create_type_view(&mut conn, &agent_type, &group)
        .map_err(|e| format!("view of {agent_type}: {e}"))?;
    println!("migrate: ok");
    Ok(())
}

// ---- HTTP -----------------------------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

/// Parse one HTTP/1.1 request out of `raw`. `None` when it is not complete yet.
fn parse(raw: &[u8]) -> Option<Result<Request, &'static str>> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let head = match std::str::from_utf8(&raw[..end]) {
        Ok(h) => h,
        Err(_) => return Some(Err("head is not UTF-8")),
    };
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (Some(method), Some(path), Some(_)) = (first.next(), first.next(), first.next()) else {
        return Some(Err("bad request line"));
    };
    let mut len = 0usize;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = match v.trim().parse() {
                    Ok(n) if n <= 65536 => n,
                    _ => return Some(Err("bad content-length")),
                };
            }
        }
    }
    if raw.len() < end + len {
        return None;
    }
    Some(Ok(Request {
        method: method.into(),
        path: path.into(),
        body: raw[end..end + len].to_vec(),
    }))
}

/// The idempotency key of a `POST /tasks` body, or a fresh one.
fn task_key(body: &[u8]) -> String {
    if let Ok(v) = serde_json::from_slice::<Value>(body) {
        if let Some(k) = v["key"].as_str() {
            if !k.is_empty() && k.len() <= 256 {
                return k.to_string();
            }
        }
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "ref-{now:x}-{:x}-{}",
        COUNTER.fetch_add(1, Ordering::SeqCst),
        std::process::id()
    )
}

/// The `hold_ms` of a `POST /tasks` body: 0 when absent, at most 20000.
fn hold_ms(body: &[u8]) -> u64 {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v["hold_ms"].as_u64())
        .map_or(0, |n| n.min(20_000))
}

/// The `follow_up` of a `POST /tasks` body: false when absent.
fn wants_follow_up(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body).is_ok_and(|v| v["follow_up"] == true)
}

struct State {
    pool: Pool,
    queue: Arc<Queue>,
    agent_type: String,
    ready: AtomicBool,
    follow_ups: FollowUps,
}

/// Enqueue the one follow-up of the claimed task `call` proves. The key names the parent, so a retried call
/// enqueues nothing twice.
fn follow_up(queue: &Queue, agent_type: &str, seen: &FollowUps, call: &AppOpCall) -> (u16, Value) {
    let key = format!("follow-up-{}", call.task_id);
    let payload = json!({"n": 2});
    let task = NewTask::new(agent_type, "reference.echo", &payload, &key)
        .with_created_by(call.created_by.as_deref())
        .with_traceparent(call.traceparent.as_deref());
    match queue.enqueue(&task) {
        Ok(e) => {
            if let Ok(mut m) = seen.lock() {
                m.insert(call.task_id.clone(), e.id.clone());
            }
            (200, json!({"id": e.id}))
        }
        Err(e) => (500, json!({"error": e.to_string()})),
    }
}

fn route(s: &State, r: &Request) -> (u16, String) {
    match (r.method.as_str(), r.path.as_str()) {
        ("GET", "/healthz") => {
            if s.ready.load(Ordering::SeqCst) {
                (200, "ok\n".into())
            } else {
                (503, "not ready\n".into())
            }
        }
        ("POST", "/tasks") => {
            let key = task_key(&r.body);
            let payload =
                json!({"n": 1, "hold_ms": hold_ms(&r.body), "follow_up": wants_follow_up(&r.body)});
            match s.queue.enqueue(&NewTask::new(
                &s.agent_type,
                "reference.echo",
                &payload,
                &key,
            )) {
                Ok(e) => (200, json!({"id": e.id, "created": e.created}).to_string()),
                Err(e) => (500, json!({"error": e.to_string()}).to_string()),
            }
        }
        ("GET", p) if p.starts_with("/tasks/") => {
            let id = &p["/tasks/".len()..];
            let valid = id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
            if !valid {
                return (404, json!({"error": "not found"}).to_string());
            }
            let asked = s.pool.get(Duration::from_secs(5)).and_then(|mut c| {
                c.query(
                    "select status from task_queue where id = $1::uuid",
                    &[Some(id)],
                )
            });
            match asked {
                Ok(rows) => match rows.rows.first().and_then(|r| r[0].clone()) {
                    Some(st) => {
                        let next = s.follow_ups.lock().ok().and_then(|m| m.get(id).cloned());
                        (
                            200,
                            json!({"id": id, "status": st, "follow_up": next}).to_string(),
                        )
                    }
                    None => (404, json!({"error": "not found"}).to_string()),
                },
                Err(e) => (500, json!({"error": e.to_string()}).to_string()),
            }
        }
        _ => (404, json!({"error": "not found"}).to_string()),
    }
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

fn serve_conn(s: &State, mut c: TcpStream) {
    let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let (code, body) = loop {
        match parse(&raw) {
            Some(Ok(r)) => break route(s, &r),
            Some(Err(e)) => break (400, format!("{e}\n")),
            None => {}
        }
        match c.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
        if raw.len() > 70_000 {
            return;
        }
    };
    let _ = write!(
        c,
        "HTTP/1.1 {code} {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        reason(code),
        body.len()
    );
}

// ---- serve ----------------------------------------------------------------------------------------------

fn read(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{path}: {e}"))
}

/// The SHA-256 of the first certificate in a PEM, lowercase hex: the fingerprint melt-quic reports for a peer.
fn pem_fingerprint(pem: &[u8]) -> Result<String, String> {
    let text = std::str::from_utf8(pem).map_err(|e| e.to_string())?;
    let body = text
        .split("-----BEGIN CERTIFICATE-----")
        .nth(1)
        .and_then(|r| r.split("-----END CERTIFICATE-----").next())
        .ok_or("no certificate in the PEM")?;
    let b64: String = body.split_whitespace().collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| e.to_string())?;
    Ok(Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn serve(env: &Config) -> Result<(), String> {
    let key = read("/run/secrets/session_key")?;
    if key.iter().all(|b| b.is_ascii_whitespace()) {
        return Err("/run/secrets/session_key is empty".into());
    }
    let identity = Identity::from_pem(
        &read("/run/secrets/api_cert")?,
        &read("/run/secrets/api_key")?,
    )
    .map_err(|e| format!("api identity: {e}"))?;
    let trust =
        Trust::from_ca_pem(&read("/run/secrets/ca_cert")?).map_err(|e| format!("ca_cert: {e}"))?;
    let controller = pem_fingerprint(&read("/run/secrets/controller_cert")?)?;
    let tenant = env.require("REF_TENANT").unwrap_or("reference").to_string();
    let agent_type = env
        .require("REF_AGENT_TYPE")
        .unwrap_or("worker")
        .to_string();
    let quic: std::net::SocketAddr = env
        .require("REF_QUIC_ADDR")
        .unwrap_or("127.0.0.1:8443")
        .parse()
        .map_err(|e| format!("REF_QUIC_ADDR: {e}"))?;
    let http = env
        .require("REF_HTTP_ADDR")
        .unwrap_or("127.0.0.1:8080")
        .to_string();

    let pool = Pool::new(options(env)?, 4);
    let queue = Arc::new(Queue::new(pool.clone()));
    let handler = WorkerApiHandler::new(Arc::clone(&queue));
    handler.enroll_controller(controller, ControllerBinding { tenant });
    let follow_ups = FollowUps::default();
    let (q, agent, seen) = (
        Arc::clone(&queue),
        agent_type.clone(),
        Arc::clone(&follow_ups),
    );
    handler
        .register_app_op(
            FOLLOWUP_OP,
            &[&agent_type],
            Arc::new(move |call: &AppOpCall| follow_up(&q, &agent, &seen, call)),
        )
        .map_err(|e| format!("register {FOLLOWUP_OP}: {e:?}"))?;
    let server = WorkerApiServer::bind(quic, &identity, &trust, Arc::clone(&handler))
        .map_err(|e| format!("bind the queue API: {e}"))?;
    let state = Arc::new(State {
        pool,
        queue,
        agent_type,
        ready: AtomicBool::new(false),
        follow_ups,
    });
    let listener = TcpListener::bind(&http).map_err(|e| format!("bind {http}: {e}"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    println!(
        "api: listening http={} quic={}",
        listener.local_addr().map_err(|e| e.to_string())?,
        server.local_addr()
    );
    // Ready once one pooled connection has worked, so /healthz means the broker answers.
    let probe = Arc::clone(&state);
    std::thread::spawn(move || {
        while !STOP.load(Ordering::SeqCst) {
            if probe.pool.get(Duration::from_secs(5)).is_ok() {
                probe.ready.store(true, Ordering::SeqCst);
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    while !STOP.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((c, _)) => {
                let _ = c.set_nonblocking(false);
                let s = Arc::clone(&state);
                std::thread::spawn(move || serve_conn(&s, c));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    drop(server);
    Ok(())
}

fn main() {
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as usize);
        libc::signal(libc::SIGINT, on_signal as *const () as usize);
    }
    let env = Config::from_env();
    let result = match std::env::args().nth(1).as_deref() {
        Some("serve") => serve(&env),
        Some("migrate") => migrate(&env),
        _ => Err("usage: api serve|migrate".into()),
    };
    if let Err(e) = result {
        eprintln!("api: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_complete_request_parses_and_a_partial_one_waits() {
        assert!(parse(b"GET /healthz HTTP/1.1\r\nHost: x\r\n").is_none());
        let r = parse(b"POST /tasks HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}")
            .unwrap()
            .unwrap();
        assert_eq!(
            (r.method.as_str(), r.path.as_str(), r.body.as_slice()),
            ("POST", "/tasks", &b"{}"[..])
        );
        assert!(parse(b"POST /tasks HTTP/1.1\r\nContent-Length: 5\r\n\r\n{}").is_none());
        assert!(parse(b"BAD\r\n\r\n").unwrap().is_err());
        assert!(parse(b"POST / HTTP/1.1\r\nContent-Length: x\r\n\r\n")
            .unwrap()
            .is_err());
    }

    #[test]
    fn the_key_is_the_bodys_or_a_fresh_one() {
        assert_eq!(task_key(br#"{"key":"abc"}"#), "abc");
        let (a, b) = (task_key(b""), task_key(b"not json"));
        assert_ne!(a, b);
        assert!(a.starts_with("ref-"));
    }

    #[test]
    fn a_follow_up_is_asked_for_only_by_a_true_field() {
        assert!(wants_follow_up(br#"{"follow_up":true}"#));
        for body in [
            &b""[..],
            br#"{"follow_up":"true"}"#,
            br#"{"follow_up":false}"#,
        ] {
            assert!(!wants_follow_up(body));
        }
    }

    #[test]
    fn hold_ms_is_capped() {
        assert_eq!(hold_ms(b""), 0);
        assert_eq!(hold_ms(br#"{"hold_ms":5}"#), 5);
        assert_eq!(hold_ms(br#"{"hold_ms":99999}"#), 20_000);
    }

    #[test]
    fn migrate_grants_the_group() {
        let sql = grant_sql("\"app_rw_grp\"");
        assert_eq!(sql.len(), 4);
        assert!(sql.iter().all(|s| s.ends_with("TO \"app_rw_grp\"")));
        assert!(sql[0].starts_with("GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES"));
        assert!(sql[1].contains("ALL SEQUENCES"));
    }

    #[test]
    fn a_pem_fingerprint_is_the_sha256_of_the_der() {
        let pem = b"-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n";
        let want: String = Sha256::digest([1u8, 2, 3])
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(pem_fingerprint(pem).unwrap(), want);
        assert!(pem_fingerprint(b"nothing").is_err());
    }

    #[test]
    fn statuses_have_reasons() {
        assert_eq!(reason(200), "OK");
        assert_eq!(reason(503), "Service Unavailable");
    }
}
