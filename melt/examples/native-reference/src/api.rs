//! The reference api (feature `melt-native-reference-app-grant-host-e2e`, `melt/docs/design/deploy.md`).
//!
//! `api migrate` is a job: as the admin role, through its own CCSD broker, it applies the queue schema and the audit
//! log, and grants the application's group role. `api serve` is the service: HTTP on `REF_HTTP_ADDR` and the Melt
//! queue API over mutual-TLS QUIC on `REF_QUIC_ADDR`, reaching Postgres through its broker. No password is read
//! anywhere.
//!
//! The service also sweeps the queue every `REF_SWEEP_SECS` seconds (default 5), so a task whose replica died goes
//! to another one once its claim expires. Each reset is audited first. `GET /healthz` asks the database on every
//! call, so it answers 503 as soon as the database is out of reach.
//!
//! The queue API also serves the app op `reference.followup`: a worker that holds a live claim asks it, over QUIC,
//! to enqueue one more task. `GET /tasks/<id>` of the first task then names the follow-up.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use melt_core::Config;
use melt_cred::kms::Kms;
use melt_data::audit::AuditLog;
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{AppOpCall, ControllerBinding, WorkerApiHandler, WorkerApiServer};
use melt_queue::{NewTask, Queue, QueueError};
use melt_quic::{Identity, Trust};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

static STOP: AtomicBool = AtomicBool::new(false);
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// The app op a worker calls on a live claim to enqueue one more task.
const FOLLOWUP_OP: &str = "reference.followup";

/// The longest `/healthz` waits for the database: for a connection, and then for each read from it.
const HEALTH_WAIT: Duration = Duration::from_secs(3);

/// Each task whose worker asked for a follow-up, with the follow-up's id.
type FollowUps = Arc<Mutex<HashMap<String, String>>>;

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// The statements `migrate` runs after the schemas, for the group role `group` (already quoted). The application may
/// only add to the audit log: it cannot read, change or remove a row.
fn grant_sql(group: &str) -> Vec<String> {
    vec![
        format!("GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO {group}"),
        format!("GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO {group}"),
        format!("ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {group}"),
        format!("ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT USAGE, SELECT ON SEQUENCES TO {group}"),
        // After the grant on all tables, which covered the audit log too.
        format!("REVOKE ALL ON audit_log FROM {group}"),
        format!("GRANT INSERT ON audit_log TO {group}"),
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
    let until = Instant::now() + Duration::from_secs(60);
    let mut conn: Connection = loop {
        match Connection::connect(&opts) {
            Ok(c) => break c,
            Err(e) if Instant::now() >= until => return Err(format!("connect: {e}")),
            Err(_) => std::thread::sleep(Duration::from_secs(1)),
        }
    };
    melt_queue::apply(&mut conn).map_err(|e| format!("apply: {e}"))?;
    melt_data::audit::apply_audit(&mut conn).map_err(|e| format!("apply the audit log: {e}"))?;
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
    health: Pool,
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
        Err(e) => (refusal_status(&e), json!({"error": e.to_string()})),
    }
}

/// The status an app op answers for a queue error. The worker asks again after a 503, the database's trouble, and
/// gives up on a 400, which the same request would get again.
fn refusal_status(e: &QueueError) -> u16 {
    match e {
        QueueError::Pg(_) => 503,
        _ => 400,
    }
}

/// Whether the database answers a query now. A pooled connection that lost its server fails the query and is
/// dropped, so the next call connects again.
fn database_answers(pool: &Pool) -> bool {
    pool.get(HEALTH_WAIT)
        .and_then(|mut c| c.query("select 1", &[]))
        .is_ok()
}

fn route(s: &State, r: &Request) -> (u16, String) {
    match (r.method.as_str(), r.path.as_str()) {
        ("GET", "/healthz") => {
            if database_answers(&s.health) {
                (200, "ok\n".into())
            } else {
                (503, "the database does not answer\n".into())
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

fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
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

/// The key of the audit log's sealed text, from the session key. The sweep's entries seal nothing. An app that
/// records a justification keeps a key of its own and rotates it (`melt/docs/design/data.md`).
fn audit_key(session_key: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"native-reference/audit/v1\0");
    h.update(session_key);
    h.finalize().into()
}

/// `REF_SWEEP_SECS`: how often the service returns expired claims to the queue. 5 seconds by default.
fn sweep_every(env: &Config) -> Result<Duration, String> {
    match env.require("REF_SWEEP_SECS") {
        Err(_) => Ok(Duration::from_secs(5)),
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if (1..=3600).contains(&n) => Ok(Duration::from_secs(n)),
            _ => Err("REF_SWEEP_SECS must be a whole number from 1 to 3600".into()),
        },
    }
}

/// Return expired claims to the queue every `every`, until `stop`. A sweep that fails, such as with the database out
/// of reach, resets nothing it could not audit and is tried again at the next turn.
fn sweep_loop(queue: &Queue, audit: &AuditLog, every: Duration, stop: &AtomicBool) {
    let mut last: Option<Instant> = None;
    while !stop.load(Ordering::SeqCst) {
        if last.is_none_or(|t| t.elapsed() >= every) {
            last = Some(Instant::now());
            match queue.sweep(audit) {
                Ok(r) if r.requeued + r.dead > 0 => println!(
                    "api: sweep: {} expired claim(s) requeued, {} dead",
                    r.requeued, r.dead
                ),
                Ok(_) => {}
                Err(e) => eprintln!("api: sweep: {e}"),
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A started service: the HTTP and queue API addresses it listens on. Dropping it stops its threads.
struct Running {
    http: SocketAddr,
    quic: SocketAddr,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    _server: WorkerApiServer,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Start the service with the mounted secrets in `secrets`.
fn start(env: &Config, secrets: &Path) -> Result<Running, String> {
    let secret = |name: &str| read(&secrets.join(name));
    let key = secret("session_key")?;
    if key.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(format!("{}/session_key is empty", secrets.display()));
    }
    let identity = Identity::from_pem(&secret("api_cert")?, &secret("api_key")?)
        .map_err(|e| format!("api identity: {e}"))?;
    let trust = Trust::from_ca_pem(&secret("ca_cert")?).map_err(|e| format!("ca_cert: {e}"))?;
    let controller = pem_fingerprint(&secret("controller_cert")?)?;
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

    let every = sweep_every(env)?;
    let pool = Pool::new(options(env)?, 4);
    let audit = AuditLog::new(
        Pool::new(options(env)?, 1),
        Arc::new(Kms::new(vec![(1, audit_key(&key))]).map_err(|e| format!("audit key: {e}"))?),
    );
    let mut health = options(env)?;
    health.timeout = Some(HEALTH_WAIT);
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
        queue: Arc::clone(&queue),
        agent_type,
        health: Pool::new(health, 2),
        follow_ups,
    });
    let listener = TcpListener::bind(&http).map_err(|e| format!("bind {http}: {e}"))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let sweeper = std::thread::spawn(move || sweep_loop(&queue, &audit, every, &stopped));
    let stopped = Arc::clone(&stop);
    let accept = std::thread::spawn(move || {
        while !stopped.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((c, _)) => {
                    let _ = c.set_nonblocking(false);
                    let s = Arc::clone(&state);
                    std::thread::spawn(move || serve_conn(&s, c));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    });
    Ok(Running {
        http: address,
        quic: server.local_addr(),
        stop,
        threads: vec![sweeper, accept],
        _server: server,
    })
}

fn serve(env: &Config) -> Result<(), String> {
    let api = start(env, Path::new("/run/secrets"))?;
    println!("api: listening http={} quic={}", api.http, api.quic);
    while !STOP.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(50));
    }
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
mod testkit;

#[cfg(test)]
mod tests {
    use super::testkit::{until, Db, Pki};
    use super::*;
    use melt_worker::{
        ActivityReport, Api, Lifecycle, Outcome, QuicControllerClient, QuicWorkerApi, Shutdown,
        Task, Worker, WorkerConfig, WorkerIdentity, WorkerScope,
    };
    use std::io::ErrorKind;
    use std::sync::atomic::AtomicU8;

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
        assert_eq!(sql.len(), 6);
        assert!(sql.iter().all(|s| s.ends_with(" \"app_rw_grp\"")));
        assert!(sql[0].starts_with("GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES"));
        assert!(sql[1].contains("ALL SEQUENCES"));
        assert!(sql[4].starts_with("REVOKE ALL ON audit_log"));
        assert!(sql[5].starts_with("GRANT INSERT ON audit_log"));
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

    #[test]
    fn only_the_databases_trouble_is_answered_as_temporary() {
        let gone = QueueError::Pg(melt_pg::PgError::Protocol("gone".into()));
        assert_eq!(refusal_status(&gone), 503);
        assert_eq!(refusal_status(&QueueError::Invalid("bad".into())), 400);
        assert_eq!(reason(400), "Bad Request");
    }

    // ---- the running service, on a real Postgres --------------------------------------------------------

    /// A directory of mounted secrets, removed on drop.
    struct Secrets {
        dir: std::path::PathBuf,
        /// The controller whose certificate is mounted: `(certificate PEM, key PEM)`.
        controller: (String, String),
    }

    impl Secrets {
        fn new(pki: &Pki) -> Secrets {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!("nr-api-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let (api_cert, api_key) = pki.issue("api");
            let controller = pki.issue("controller");
            for (name, text) in [
                ("session_key", "0123456789abcdef"),
                ("api_cert", &api_cert),
                ("api_key", &api_key),
                ("ca_cert", &pki.ca_pem),
                ("controller_cert", &controller.0),
            ] {
                std::fs::write(dir.join(name), text).unwrap();
            }
            Secrets { dir, controller }
        }
    }

    impl Drop for Secrets {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const APP: &str = "app_rw";

    /// A database `api migrate` has run on, with the application's login in the group it grants.
    fn migrated() -> Db {
        let db = Db::start();
        db.pg
            .psql(&format!(
                "create role app_rw_grp nologin; create role {APP} login password 'pw' in role app_rw_grp"
            ))
            .unwrap();
        migrate(&db.admin()).unwrap();
        db
    }

    /// `api serve` as the application's login, reaching the database through loopback port `port`.
    fn served(db: &Db, secrets: &Secrets, port: u16) -> Running {
        let env = db.env(
            APP,
            "pw",
            port,
            &[
                ("REF_HTTP_ADDR", "127.0.0.1:0"),
                ("REF_QUIC_ADDR", "127.0.0.1:0"),
                ("REF_SWEEP_SECS", "1"),
            ],
        );
        start(&env, &secrets.dir).unwrap()
    }

    fn http(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        write!(
            c,
            "{method} {path} HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut text = String::new();
        c.read_to_string(&mut text).unwrap();
        let status = text.split(' ').nth(1).unwrap().parse().unwrap();
        (status, text.split_once("\r\n\r\n").unwrap().1.to_owned())
    }

    /// A replica the controller enrolled, connected over mutual-TLS QUIC.
    fn replica(
        api: &Running,
        pki: &Pki,
        controller: &QuicControllerClient,
        id: &str,
    ) -> Arc<QuicWorkerApi> {
        let identity = pki.identity(id);
        let scope = WorkerScope {
            tenant: "reference".into(),
            agent_type: "worker".into(),
            worker_id: id.into(),
            incarnation: format!("{id}-1"),
        };
        controller
            .enroll_worker(&scope, &identity.fingerprint())
            .unwrap();
        Arc::new(
            QuicWorkerApi::connect(api.quic, "api.internal", &identity, &pki.trust(), scope)
                .unwrap(),
        )
    }

    #[test]
    fn an_expired_claim_is_requeued_by_the_api_and_completed_by_another_replica() {
        let db = migrated();
        let pki = Pki::new();
        let secrets = Secrets::new(&pki);
        let api = served(&db, &secrets, db.pg.port);
        let (cert, key) = &secrets.controller;
        let controller = QuicControllerClient::connect(
            api.quic,
            "api.internal",
            &Identity::from_pem(cert.as_bytes(), key.as_bytes()).unwrap(),
            &pki.trust(),
            "reference",
        )
        .unwrap();
        let (status, body) = http(api.http, "POST", "/tasks", r#"{"key":"requeue"}"#);
        assert_eq!(status, 200, "{body}");
        let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Replica a claims the task for 2 seconds and dies: no heartbeat and no report follows.
        let a = replica(&api, &pki, &controller, "replica-a");
        let incarnation = WorkerIdentity {
            worker_id: "replica-a".into(),
            incarnation: "replica-a-1".into(),
        };
        a.register("worker", &incarnation, 1).unwrap();
        a.report_activity(&ActivityReport {
            agent_type: "worker".into(),
            identity: incarnation.clone(),
            seq: 1,
            state: Lifecycle::Accepting,
            claim_ids: Vec::new(),
            free_slots: 1,
        })
        .unwrap();
        let held = a
            .claim_registered("worker", &incarnation, 2)
            .unwrap()
            .expect("replica a claims the task");
        assert_eq!((held.id.as_str(), held.attempt), (id.as_str(), 1));

        let b = replica(&api, &pki, &controller, "replica-b");
        let cfg = WorkerConfig::from_config(&Config::from_pairs([
            ("MELT_AGENT_TYPE", "worker"),
            ("MELT_WORKER_ID", "replica-b"),
            ("MELT_INCARNATION_ID", "replica-b-1"),
            ("MELT_POLL_MS", "100"),
        ]))
        .unwrap();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&ran);
        let handler = move |task: &Task| {
            seen.lock().unwrap().push((task.id.clone(), task.attempt));
            Outcome::Done(Vec::new())
        };
        let stop = Shutdown::new();
        let stopped = stop.clone();
        let worker =
            std::thread::spawn(move || Worker::new(cfg, b, Arc::new(handler)).run(&stopped));
        until("replica b to complete the task", 60, || {
            http(api.http, "GET", &format!("/tasks/{id}"), "")
                .1
                .contains(r#""status":"completed""#)
        });
        stop.trigger();
        assert_eq!(worker.join().unwrap().completed, 1);
        assert_eq!(*ran.lock().unwrap(), [(id.clone(), 2)]);
        // The dead replica's token is refused.
        assert!(a.complete(&id, &held.token).is_err());
        // The reset was audited, and the application can only add to that log.
        assert_eq!(
            db.pg
                .psql(&format!(
                    "select action from audit_log where resource_id = '{id}'"
                ))
                .unwrap(),
            "task.sweep_requeue"
        );
        let mut app =
            Connection::connect(&options(&db.env(APP, "pw", db.pg.port, &[])).unwrap()).unwrap();
        for sql in [
            "select count(*) from audit_log",
            "update audit_log set action = 'x'",
            "delete from audit_log",
        ] {
            let refused = app.batch_execute(sql).expect_err(sql).to_string();
            assert!(refused.contains("permission denied"), "{sql}: {refused}");
        }
    }

    /// A loopback TCP relay to the database, whose connection a test can cut or stall.
    struct Link {
        port: u16,
        state: Arc<AtomicU8>,
    }

    const PASS: u8 = 0;
    const CUT: u8 = 1;
    const STALL: u8 = 2;

    impl Link {
        fn to(port: u16) -> Link {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let link = Link {
                port: listener.local_addr().unwrap().port(),
                state: Arc::new(AtomicU8::new(PASS)),
            };
            let state = Arc::clone(&link.state);
            std::thread::spawn(move || {
                for client in listener.incoming().flatten() {
                    if state.load(Ordering::SeqCst) == CUT {
                        continue;
                    }
                    let server = TcpStream::connect(("127.0.0.1", port)).unwrap();
                    for (from, to) in [
                        (client.try_clone().unwrap(), server.try_clone().unwrap()),
                        (server, client),
                    ] {
                        let state = Arc::clone(&state);
                        std::thread::spawn(move || pump(from, to, &state));
                    }
                }
            });
            link
        }

        fn set(&self, state: u8) {
            self.state.store(state, Ordering::SeqCst);
            // Long enough for every pump to see it.
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn pump(mut from: TcpStream, mut to: TcpStream, state: &AtomicU8) {
        from.set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let mut buf = [0u8; 8192];
        loop {
            match state.load(Ordering::SeqCst) {
                CUT => break,
                STALL => {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                _ => {}
            }
            match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) if to.write_all(&buf[..n]).is_ok() => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                _ => break,
            }
        }
        let _ = from.shutdown(std::net::Shutdown::Both);
        let _ = to.shutdown(std::net::Shutdown::Both);
    }

    #[test]
    fn healthz_answers_503_once_the_database_connection_is_cut() {
        let db = migrated();
        let pki = Pki::new();
        let secrets = Secrets::new(&pki);
        let link = Link::to(db.pg.port);
        let api = served(&db, &secrets, link.port);
        let healthz = || http(api.http, "GET", "/healthz", "").0;
        until("/healthz to answer 200", 30, || healthz() == 200);

        link.set(CUT);
        for _ in 0..3 {
            assert_eq!(healthz(), 503, "after the connection was cut");
        }
        link.set(PASS);
        until("/healthz to recover", 30, || healthz() == 200);

        // A connection that stays open and answers nothing is no healthier.
        link.set(STALL);
        let asked = Instant::now();
        assert_eq!(healthz(), 503, "while the connection answers nothing");
        assert!(asked.elapsed() < HEALTH_WAIT * 3, "{:?}", asked.elapsed());
        link.set(PASS);
        until("/healthz to recover", 30, || healthz() == 200);
    }
}
