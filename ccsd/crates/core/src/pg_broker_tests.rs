//! Postgres static-key broker tests, against a real Postgres from melt
//! testpg (`scram-sha-256` host authentication on a random loopback port)
//! and real Unix sockets. Core is in the same process ([`InProcessCore`]),
//! with a fixture clock and fixture liveness: no lifecycle watcher, no broker
//! process of its own UID and no wire client to core. The workload of the
//! first test is a separate process, so its environment, argv, open files and
//! memory are real.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream as StdUnix;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use fallible_iterator::FallibleIterator;
use postgres_protocol::message::backend::Message;
use postgres_protocol::message::frontend;
use zeroize::Zeroizing;

use super::*;
use crate::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED};
use crate::latch::Scope;
use crate::policy::tests::{policy, rule};
use crate::policy::{Constraints, DeliveryMode, RuleKind};
use crate::runtime::{Config, Evidence, SessionIds};

const STORE: [u8; 16] = [9; 16];
const RESPONDER: u32 = 1;
const ADMIN: u32 = 2;
const BROKER: u32 = 3000;
const PROVIDER: &str = "pg-app";
const PATH: &str = "/app/db";
const ROLE: &str = "app";
const DATABASE: &str = "appdb";
/// The name of the endpoint socket only. No TCP port is opened, and never 5432.
const SOCKET_NUMBER: u16 = 6543;

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// One Postgres with role `app` and database `appdb`, shared by the tests of
/// this binary. The role's password is random and lives only in the vault
/// and this struct.
struct Pg {
    pg: melt_runtime::testpg::TestPg,
    password: String,
}

fn pg() -> &'static Pg {
    static PG: std::sync::OnceLock<Pg> = std::sync::OnceLock::new();
    PG.get_or_init(|| {
        let pg = melt_runtime::testpg::start();
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).unwrap();
        let password = format!(
            "ccsd-pg-secret-{}",
            raw.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        pg.psql(&format!(
            "set password_encryption = 'scram-sha-256'; \
             create role {ROLE} login password '{password}';"
        ))
        .expect("create the role");
        pg.psql(&format!("create database {DATABASE} owner {ROLE}"))
            .expect("create the database");
        Pg { pg, password }
    })
}

struct Env {
    dir: tempfile::TempDir,
    sock_dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
    defeat: bool,
    /// Configure the provider as an HTTP adapter's instead of Postgres.
    http_kind: bool,
    /// The destination the policy names, for the session request.
    dest: std::cell::RefCell<String>,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        sock_dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
        defeat: false,
        http_kind: false,
        dest: std::cell::RefCell::new(String::new()),
    }
}

fn http_spec() -> ccsd_protocol::request::AdapterSpec {
    ccsd_protocol::request::AdapterSpec {
        name: "fixture-http".into(),
        methods: vec!["GET".into()],
        auth_header: "authorization".into(),
        auth_prefix: "Bearer ".into(),
        extra_auth_fields: vec![],
        forbidden_headers: vec![],
        forbidden_query_params: vec![],
        max_body: 4096,
        allow_empty_segments: false,
        body_selector: None,
        operations: vec![],
    }
}

fn upstream() -> std::net::SocketAddr {
    let p = pg();
    format!("{}:{}", p.pg.host, p.pg.port).parse().unwrap()
}

impl Env {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.responders = BTreeSet::from([RESPONDER]);
        c.admins = BTreeSet::from([ADMIN]);
        c.brokers = [(BROKER, PROVIDER.to_string())].into_iter().collect();
        if self.http_kind {
            c.adapters = [(PROVIDER.to_string(), http_spec())].into_iter().collect();
        } else {
            c.pg_providers = set(&[PROVIDER]);
        }
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c.defeat_db_authorization = self.defeat;
        c
    }

    fn now(&self) -> u64 {
        self.time.load(Ordering::SeqCst)
    }

    /// A runtime whose policy lets `owner` use `/app/**` through a broker to
    /// `destination`, with the role password stored for `owner`.
    fn stocked(&self, owner: u32, destination: &str) -> Arc<Runtime> {
        *self.dest.borrow_mut() = destination.to_string();
        let rt = Runtime::bootstrap(self.cfg()).unwrap();
        let mut r = rule(
            "app-db",
            RuleKind::Allow,
            "/app/**",
            Constraints {
                max_local_lifetime_secs: Some(60),
                scopes: Some(set(&["connect"])),
                destinations: Some(set(&[destination])),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        );
        r.selectors.uids = BTreeSet::from([owner]);
        rt.apply_policy(ADMIN, &policy(vec![r]).encode()).unwrap();
        rt.init_vault(ADMIN).unwrap();
        rt.import_secret(
            ADMIN,
            owner,
            PATH,
            1,
            PROVIDER,
            Zeroizing::new(pg().password.as_bytes().to_vec()),
        )
        .unwrap();
        Arc::new(rt)
    }

    /// A bound session of `owner`.
    fn bound(&self, rt: &Runtime, owner: u32) -> [u8; 16] {
        let ids = SessionIds {
            service_id: [1; 16],
            incarnation_id: [101; 16],
            nonce: [51; 16],
            digest: [8; 32],
            job_deadline: None,
        };
        let mut req = crate::policy::tests::request();
        req.uid = owner;
        req.path = PATH.into();
        req.assurance = 0;
        req.scopes = set(&["connect"]);
        req.destination = Some(self.dest.borrow().clone());
        req.upstream_lifetime_secs = None;
        req.local_lifetime_secs = 60;
        let id = rt.prepare_session(owner, ids, req).unwrap();
        rt.bind_session(
            owner,
            id,
            Evidence {
                incarnation_id: [101; 16],
                nonce: [51; 16],
                service_id: [1; 16],
                digest: [8; 32],
                observed_at: self.now(),
            },
        )
        .unwrap();
        id
    }

    fn broker_cfg(&self) -> PgBrokerConfig {
        PgBrokerConfig {
            socket_dir: self.sock_dir.path().to_path_buf(),
            socket_number: SOCKET_NUMBER,
            upstream: upstream(),
            path: PATH.into(),
            database: DATABASE.into(),
            role: ROLE.into(),
            scopes: set(&["connect"]),
            handshake_timeout: Duration::from_secs(30),
        }
    }

    /// Starts the broker for `session` on its own tokio runtime.
    fn broker(&self, rt: &Arc<Runtime>, session: [u8; 16]) -> Running {
        let time = Arc::clone(&self.time);
        let authority = Arc::new(InProcessCore {
            rt: Arc::clone(rt),
            broker_uid: BROKER,
            session_id: session,
            live: Arc::new(move || Liveness {
                incarnation_id: [101; 16],
                observed_at: time.load(Ordering::SeqCst),
            }),
        });
        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let broker = {
            let _g = tokio_rt.enter();
            PgBroker::bind(self.broker_cfg(), authority).unwrap()
        };
        let socket = broker.socket_path();
        tokio_rt.spawn(broker.run());
        Running {
            socket,
            _rt: tokio_rt,
        }
    }

    fn audit(&self) -> Vec<AuditRecord> {
        let mut out = Vec::new();
        crate::journal::replay_readonly(&self.dir.path().join("journal.log"), |_, a| {
            if let Some(sa) = a {
                out.push(AuditRecord::decode(&sa.bytes).unwrap());
            }
            Ok(())
        })
        .unwrap();
        out
    }
}

struct Running {
    socket: PathBuf,
    _rt: tokio::runtime::Runtime,
}

// ---- a minimal workload client, with no password anywhere ------------------

/// An open workload session through the broker.
struct Client {
    s: StdUnix,
    buf: BytesMut,
}

fn startup_params(extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut p = vec![
        ("user".to_string(), ROLE.to_string()),
        ("database".to_string(), DATABASE.to_string()),
    ];
    p.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    p
}

impl Client {
    /// Connects and completes startup. A server that asks for any password is
    /// an error: the workload has none.
    fn connect(socket: &Path, params: &[(String, String)]) -> Result<Client, String> {
        let s = StdUnix::connect(socket).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let mut c = Client {
            s,
            buf: BytesMut::new(),
        };
        let mut out = BytesMut::new();
        frontend::startup_message(
            params.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            &mut out,
        )
        .unwrap();
        c.s.write_all(&out).map_err(|e| e.to_string())?;
        loop {
            match c.next()? {
                Message::AuthenticationOk => {}
                Message::AuthenticationCleartextPassword
                | Message::AuthenticationMd5Password(_)
                | Message::AuthenticationSasl(_) => {
                    return Err("the endpoint asked the workload for a password".into())
                }
                Message::ErrorResponse(b) => return Err(error_text(&b)),
                Message::ReadyForQuery(_) => return Ok(c),
                _ => {}
            }
        }
    }

    fn next(&mut self) -> Result<Message, String> {
        loop {
            if let Some(m) = Message::parse(&mut self.buf).map_err(|e| e.to_string())? {
                return Ok(m);
            }
            let mut chunk = [0u8; 4096];
            let n = self.s.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("connection closed".into());
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// Runs one simple query and returns the first column of each row.
    fn query(&mut self, sql: &str) -> Result<Vec<String>, String> {
        let mut out = BytesMut::new();
        frontend::query(sql, &mut out).unwrap();
        self.s.write_all(&out).map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        loop {
            match self.next()? {
                Message::DataRow(r) => {
                    let ranges: Vec<_> = r.ranges().collect().unwrap();
                    let v = ranges[0]
                        .clone()
                        .map(|rg| String::from_utf8_lossy(&r.buffer()[rg]).into_owned())
                        .unwrap_or_default();
                    rows.push(v);
                }
                Message::ErrorResponse(b) => return Err(error_text(&b)),
                Message::ReadyForQuery(_) => return Ok(rows),
                _ => {}
            }
        }
    }

    /// Whether the broker closed this connection within `limit`.
    fn closed_within(&mut self, limit: Duration) -> bool {
        self.s.set_read_timeout(Some(limit)).unwrap();
        let mut chunk = [0u8; 256];
        loop {
            match self.s.read(&mut chunk) {
                Ok(0) => return true,
                Ok(_) => continue,
                Err(e) => {
                    return !matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    )
                }
            }
        }
    }
}

fn error_text(b: &postgres_protocol::message::backend::ErrorResponseBody) -> String {
    let mut fields = b.fields();
    let mut msg = String::new();
    while let Ok(Some(f)) = fields.next() {
        if f.type_() == b'M' {
            msg = String::from_utf8_lossy(f.value_bytes()).into_owned();
        }
    }
    msg
}

fn connect_and_ask(socket: &Path) -> Result<Vec<String>, String> {
    let mut c = Client::connect(socket, &startup_params(&[]))?;
    c.query("select current_user")
}

// ---- the workload as its own process ---------------------------------------

/// Not a test of its own: the workload process the first test starts. Without
/// its variable it returns at once.
#[test]
fn pg_broker_workload_helper() {
    let Ok(socket) = std::env::var("CCSD_PG_WORKLOAD_SOCKET") else {
        return;
    };
    let rows = connect_and_ask(Path::new(&socket));
    // Keep the connection's buffers alive while the parent scans this process.
    match rows {
        Ok(r) => println!("ROWS:{}", r.join(",")),
        Err(e) => println!("ERROR:{e}"),
    }
    std::io::stdout().flush().unwrap();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
}

/// Every readable mapping of `pid`'s memory.
fn memory_of(pid: u32) -> Vec<u8> {
    use std::io::{Seek, SeekFrom};
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
    let mut mem = std::fs::File::open(format!("/proc/{pid}/mem")).unwrap();
    let mut out = Vec::new();
    for line in maps.lines() {
        let mut parts = line.split_whitespace();
        let (range, perms) = (parts.next().unwrap(), parts.next().unwrap());
        if !perms.starts_with('r') || line.ends_with("[vvar]") || line.ends_with("[vsyscall]") {
            continue;
        }
        let (a, b) = range.split_once('-').unwrap();
        let (a, b) = (
            u64::from_str_radix(a, 16).unwrap(),
            u64::from_str_radix(b, 16).unwrap(),
        );
        let mut chunk = vec![0u8; (b - a) as usize];
        if mem.seek(SeekFrom::Start(a)).is_ok() && mem.read_exact(&mut chunk).is_ok() {
            out.extend_from_slice(&chunk);
        }
    }
    out
}

/// Every regular file `pid` has open, and every file under `dir`.
fn files_of(pid: u32, dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for fd in std::fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .flatten()
    {
        if let Ok(target) = std::fs::read_link(fd.path()) {
            if target.is_file() {
                if let Ok(b) = std::fs::read(&target) {
                    out.push((target, b));
                }
            }
        }
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(b) = std::fs::read(&p) {
                out.push((p, b));
            }
        }
    }
    out
}

#[test]
fn a_workload_process_queries_through_the_broker_and_never_holds_the_password() {
    let e = env();
    let rt = e.stocked(me(), &upstream().to_string());
    let session = e.bound(&rt, me());
    let b = e.broker(&rt, session);
    let work = tempfile::tempdir().unwrap();

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "pg_broker::pg_broker_tests::pg_broker_workload_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env_clear()
        .env("CCSD_PG_WORKLOAD_SOCKET", &b.socket)
        .env("HOME", work.path())
        .current_dir(work.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut seen = String::new();
    let deadline = Instant::now() + Duration::from_secs(120);
    let result = loop {
        let mut line = String::new();
        assert!(
            stdout.read_line(&mut line).unwrap() > 0,
            "workload exited: {seen}"
        );
        seen.push_str(&line);
        // libtest prints the test name on the same line first.
        if let Some(i) = line.find("ROWS:").or_else(|| line.find("ERROR:")) {
            break line[i..].trim().to_string();
        }
        assert!(Instant::now() < deadline, "no result from the workload");
    };
    assert_eq!(result, format!("ROWS:{ROLE}"), "the query ran as the role");

    // The workload is still running. Nothing it has holds the password.
    let pw = pg().password.as_bytes();
    let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
    let argv = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    assert!(!contains(&environ, pw), "password in the environment");
    assert!(!contains(&argv, pw), "password in argv");
    for (path, bytes) in files_of(pid, work.path()) {
        assert!(!contains(&bytes, pw), "password in {}", path.display());
    }
    let mem = memory_of(pid);
    assert!(mem.len() > 1 << 20, "the workload's memory was read");
    assert!(!contains(&mem, pw), "password in the workload's memory");
    assert!(
        !contains(seen.as_bytes(), pw),
        "password in the workload's output"
    );

    child.stdin.take().unwrap().write_all(b"done\n").unwrap();
    assert!(child.wait().unwrap().success());

    // Core journaled the connection before it opened the password, and no
    // store file holds the password.
    let records = e.audit();
    let connects: Vec<_> = records
        .iter()
        .filter(|r| r.action == AuditAction::DbConnect as u8 && r.outcome == OUTCOME_ALLOWED)
        .collect();
    assert_eq!(connects.len(), 1);
    assert_ne!(connects[0].detail, [0; 32], "the descriptor hash is bound");
    assert_eq!(connects[0].principal_uid, BROKER);
    assert!(rt.verify_audit().is_ok());
    for (path, bytes) in files_of(std::process::id(), e.dir.path()) {
        assert!(
            !contains(&bytes, pw),
            "password in store file {}",
            path.display()
        );
    }
}

#[test]
fn a_workload_of_another_uid_is_refused() {
    // The session and the password belong to another principal. The
    // connecting process (this one) is not that principal.
    let e = env();
    let other = me().wrapping_add(1);
    let rt = e.stocked(other, &upstream().to_string());
    let session = e.bound(&rt, other);
    let b = e.broker(&rt, session);
    let err = connect_and_ask(&b.socket).unwrap_err();
    assert!(err.contains("not authorized"), "{err}");
    let refusals = e
        .audit()
        .into_iter()
        .filter(|r| r.action == AuditAction::DbConnect as u8)
        .collect::<Vec<_>>();
    assert_eq!(refusals.len(), 1);
    assert_ne!(refusals[0].outcome, OUTCOME_ALLOWED);
}

#[test]
fn a_destination_policy_does_not_name_is_refused() {
    let e = env();
    let rt = e.stocked(me(), "127.0.0.1:1");
    let session = e.bound(&rt, me());
    let b = e.broker(&rt, session);
    let err = connect_and_ask(&b.socket).unwrap_err();
    assert!(err.contains("not authorized"), "{err}");
}

#[test]
fn after_revoke_a_new_connection_is_refused_and_an_open_one_is_cut() {
    let e = env();
    let rt = e.stocked(me(), &upstream().to_string());
    let session = e.bound(&rt, me());
    let b = e.broker(&rt, session);
    let mut open = Client::connect(&b.socket, &startup_params(&[])).unwrap();
    assert_eq!(open.query("select current_user").unwrap(), vec![ROLE]);

    rt.deny(RESPONDER, Scope::Session(session)).unwrap();

    let err = connect_and_ask(&b.socket).unwrap_err();
    assert!(err.contains("not authorized"), "{err}");
    assert!(
        open.closed_within(Duration::from_secs(STREAM_REAUTH_SECS * 3)),
        "the open connection outlived the revoke"
    );
}

#[test]
fn defeat_run_without_per_connection_authorization_a_revoked_session_still_connects() {
    // The revoke test's refusal comes from the per-connection check. With it
    // turned off the same steps connect after the revoke.
    let mut e = env();
    e.defeat = true;
    let rt = e.stocked(me(), &upstream().to_string());
    let session = e.bound(&rt, me());
    let b = e.broker(&rt, session);
    rt.deny(RESPONDER, Scope::Session(session)).unwrap();
    assert_eq!(connect_and_ask(&b.socket).unwrap(), vec![ROLE]);
}

#[test]
fn an_expired_session_connects_no_more() {
    let e = env();
    let rt = e.stocked(me(), &upstream().to_string());
    let session = e.bound(&rt, me());
    let b = e.broker(&rt, session);
    assert_eq!(connect_and_ask(&b.socket).unwrap(), vec![ROLE]);
    e.time.fetch_add(61, Ordering::SeqCst);
    let err = connect_and_ask(&b.socket).unwrap_err();
    assert!(err.contains("not authorized"), "{err}");
}

#[test]
fn another_role_database_or_a_replication_connection_is_refused_before_core() {
    let e = env();
    let rt = e.stocked(me(), &upstream().to_string());
    let session = e.bound(&rt, me());
    let b = e.broker(&rt, session);
    let cases: Vec<(Vec<(String, String)>, &str)> = vec![
        (
            vec![
                ("user".into(), "postgres".into()),
                ("database".into(), DATABASE.into()),
            ],
            "another role",
        ),
        (
            vec![
                ("user".into(), ROLE.into()),
                ("database".into(), "postgres".into()),
            ],
            "another database",
        ),
        (
            startup_params(&[("replication", "database")]),
            "replication",
        ),
        (
            startup_params(&[("options", "-c role=postgres")]),
            "\"options\"",
        ),
    ];
    for (params, want) in cases {
        let err = Client::connect(&b.socket, &params).err().expect("refused");
        assert!(err.contains(want), "{want}: {err}");
    }
    assert!(
        !e.audit()
            .iter()
            .any(|r| r.action == AuditAction::DbConnect as u8),
        "core was never asked"
    );
    // An allowed parameter passes through.
    let mut c = Client::connect(
        &b.socket,
        &startup_params(&[("application_name", "ccsd-test")]),
    )
    .unwrap();
    assert_eq!(
        c.query("select current_setting('application_name')")
            .unwrap(),
        vec!["ccsd-test"]
    );
}

/// A fake upstream that answers the startup with `reply` and records what
/// the broker sends it.
fn fake_upstream(reply: Vec<u8>) -> (std::net::SocketAddr, std::thread::JoinHandle<Vec<u8>>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let h = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut got = vec![0u8; 4096];
        let n = s.read(&mut got).unwrap_or(0);
        got.truncate(n);
        let _ = s.write_all(&reply);
        let mut more = Vec::new();
        let _ = s.read_to_end(&mut more);
        got.extend(more);
        got
    });
    (addr, h)
}

#[test]
fn an_upstream_that_asks_for_a_weaker_method_or_skips_scram_gets_no_password() {
    let cleartext = b"R\0\0\0\x08\0\0\0\x03".to_vec();
    let md5 = b"R\0\0\0\x0c\0\0\0\x05salt".to_vec();
    let skip = AUTHENTICATION_OK.to_vec();
    for (reply, name) in [(cleartext, "cleartext"), (md5, "md5"), (skip, "no scram")] {
        let (addr, h) = fake_upstream(reply);
        let e = env();
        let rt = e.stocked(me(), &addr.to_string());
        let session = e.bound(&rt, me());
        let time = Arc::clone(&e.time);
        let authority = Arc::new(InProcessCore {
            rt: Arc::clone(&rt),
            broker_uid: BROKER,
            session_id: session,
            live: Arc::new(move || Liveness {
                incarnation_id: [101; 16],
                observed_at: time.load(Ordering::SeqCst),
            }),
        });
        let tokio_rt = tokio::runtime::Runtime::new().unwrap();
        let mut cfg = e.broker_cfg();
        cfg.upstream = addr;
        let broker = {
            let _g = tokio_rt.enter();
            PgBroker::bind(cfg, authority).unwrap()
        };
        let socket = broker.socket_path();
        tokio_rt.spawn(broker.run());
        let err = connect_and_ask(&socket).unwrap_err();
        assert!(
            err.contains("upstream authentication failed"),
            "{name}: {err}"
        );
        let sent = h.join().unwrap();
        assert!(
            !contains(&sent, pg().password.as_bytes()),
            "{name}: password sent"
        );
    }
}

#[test]
fn a_non_loopback_upstream_is_refused_at_bind() {
    let e = env();
    let rt = e.stocked(me(), "192.0.2.1:6000");
    let session = e.bound(&rt, me());
    let mut cfg = e.broker_cfg();
    cfg.upstream = "192.0.2.1:6000".parse().unwrap();
    let authority = Arc::new(InProcessCore {
        rt,
        broker_uid: BROKER,
        session_id: session,
        live: Arc::new(|| Liveness {
            incarnation_id: [101; 16],
            observed_at: 0,
        }),
    });
    let tokio_rt = tokio::runtime::Runtime::new().unwrap();
    let _g = tokio_rt.enter();
    let err = PgBroker::bind(cfg, authority).err().expect("refused");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn a_provider_without_the_postgres_kind_authorizes_nothing() {
    // The same broker UID, session and policy, with the provider not
    // configured as a Postgres provider: core refuses before it opens
    // anything, and an HTTP adapter for it would not help.
    let mut e = env();
    e.http_kind = true;
    let rt = e.stocked(me(), &upstream().to_string());
    let session = e.bound(&rt, me());
    let b = e.broker(&rt, session);
    let err = connect_and_ask(&b.socket).unwrap_err();
    assert!(err.contains("not authorized"), "{err}");
}

#[test]
fn startup_checks_name_the_parameter_never_its_value() {
    let e = env();
    let cfg = PgBrokerConfig {
        socket_dir: e.sock_dir.path().to_path_buf(),
        socket_number: SOCKET_NUMBER,
        upstream: "127.0.0.1:1".parse().unwrap(),
        path: PATH.into(),
        database: DATABASE.into(),
        role: ROLE.into(),
        scopes: set(&["connect"]),
        handshake_timeout: Duration::from_secs(1),
    };
    let body = b"user\0app\0database\0appdb\0options\0SECRET-VALUE\0\0";
    let err = check_startup(body, &cfg).unwrap_err();
    assert!(err.message.contains("options"));
    assert!(!err.message.contains("SECRET-VALUE"));
    let dup = b"user\0app\0USER\0app\0\0";
    assert_eq!(check_startup(dup, &cfg).unwrap_err().sqlstate, "08P01");
    let ok = check_startup(b"user\0app\0database\0appdb\0TimeZone\0UTC\0\0", &cfg).unwrap();
    assert_eq!(ok.passthrough, vec![("TimeZone".into(), "UTC".into())]);
    // A missing database defaults to the role's name, which is not appdb.
    assert!(check_startup(b"user\0app\0\0", &cfg).is_err());
}
