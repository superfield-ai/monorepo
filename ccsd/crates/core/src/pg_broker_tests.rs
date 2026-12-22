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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
use crate::runtime::{Config, Evidence, SessionIds, STREAM_REAUTH_SECS};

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
    /// The broker's upstream TLS. `None` is plaintext loopback.
    upstream_tls: std::cell::RefCell<Option<UpstreamTls>>,
    /// The seconds a database grant lasts (core's `db_window_secs`). The
    /// tests that predate the push keep the old 5 s window.
    window_secs: std::cell::Cell<u64>,
    /// Hide the push channel from the broker, as a broken one.
    no_push: std::cell::Cell<bool>,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        sock_dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
        defeat: false,
        http_kind: false,
        dest: std::cell::RefCell::new(String::new()),
        upstream_tls: std::cell::RefCell::new(None),
        window_secs: std::cell::Cell::new(STREAM_REAUTH_SECS),
        no_push: std::cell::Cell::new(false),
    }
}

/// An authority whose push channel is broken: every call goes to the inner
/// one, and the broker is given no channel.
struct NoPush(Arc<dyn Authority>);

impl Authority for NoPush {
    fn connect(&self, c: DbConnect<'_>) -> Result<DbGrant, Declined> {
        self.0.connect(c)
    }
    fn reauthorize(&self, h: [u8; 32]) -> Result<ProxyAuthorization, Declined> {
        self.0.reauthorize(h)
    }
    fn end(&self, h: [u8; 32]) {
        self.0.end(h)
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
        c.db_window_secs = self.window_secs.get();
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
            upstream_tls: self.upstream_tls.borrow().clone(),
            path: PATH.into(),
            database: DATABASE.into(),
            role: ROLE.into(),
            scopes: set(&["connect"]),
            handshake_timeout: Duration::from_secs(30),
            login_from_secret: false,
        }
    }

    /// Starts the broker for `session` on its own tokio runtime.
    fn broker(&self, rt: &Arc<Runtime>, session: [u8; 16]) -> Running {
        self.broker_with(rt, session, |b| b)
    }

    /// Starts the broker for `session`, changed by `f` before it runs.
    fn broker_with(
        &self,
        rt: &Arc<Runtime>,
        session: [u8; 16],
        f: impl FnOnce(PgBroker) -> PgBroker,
    ) -> Running {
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
        let authority: Arc<dyn Authority> = if self.no_push.get() {
            Arc::new(NoPush(authority))
        } else {
            authority
        };
        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let broker = {
            let _g = tokio_rt.enter();
            f(PgBroker::bind(self.broker_cfg(), authority).unwrap())
        };
        let socket = broker.socket_path();
        let keys = broker.cancel_keys();
        tokio_rt.spawn(broker.run());
        Running {
            socket,
            keys,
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
    keys: Arc<CancelKeys>,
    _rt: tokio::runtime::Runtime,
}

// ---- a minimal workload client, with no password anywhere ------------------

/// An open workload session through the broker.
struct Client {
    s: StdUnix,
    buf: BytesMut,
    /// The `BackendKeyData` this client was given.
    key: Option<(i32, i32)>,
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
            key: None,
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
                Message::BackendKeyData(k) => c.key = Some((k.process_id(), k.secret_key())),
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

/// The grant's window and so the backstop poll, far longer than the push
/// bound the tests assert.
const LONG_BACKSTOP_SECS: u64 = 60;
/// A cut inside this time was made by the push: the backstop poll, the only
/// other thing that can make it, is first asked half the grant's window after
/// the connection opened. ADR 0013 step 5's "about a second" is not asserted,
/// since a busy host delays both paths by seconds.
const PUSHED_WITHIN: Duration = Duration::from_secs(LONG_BACKSTOP_SECS / 4);

/// Opens a connection, then returns it with the broker and runtime.
fn held_connection(e: &Env) -> (Running, Arc<Runtime>, [u8; 16], Client) {
    let rt = e.stocked(me(), &upstream().to_string());
    let session = e.bound(&rt, me());
    let b = e.broker(&rt, session);
    let mut open = Client::connect(&b.socket, &startup_params(&[])).unwrap();
    assert_eq!(open.query("select current_user").unwrap(), vec![ROLE]);
    (b, rt, session, open)
}

/// The production path: core behind its daemon socket pushes the revoke to the
/// broker process side ([`WireCore`]), with the backstop poll at 30 s.
#[test]
fn over_the_wire_a_revoke_is_pushed_and_cuts_long_before_the_backstop_poll() {
    let h = hold(Load {
        held: Duration::from_secs(1),
        window_secs: LONG_BACKSTOP_SECS,
        ..Load::default()
    });
    assert_eq!(h.dropped_at, None, "the held connection dropped on its own");
    let cut = h.cut_after.expect("the revoke did not cut the connection");
    println!("cut {cut:?} after the revoke over the wire");
    assert!(cut < PUSHED_WITHIN, "cut {cut:?} after the revoke");
}

/// Defeat run, over the wire: with no push channel the connection survives
/// the same revoke until the backstop poll.
#[test]
fn defeat_run_over_the_wire_without_the_push_the_backstop_cuts_it_much_later() {
    let h = hold(Load {
        held: Duration::from_secs(1),
        window_secs: LONG_BACKSTOP_SECS,
        no_push: true,
        ..Load::default()
    });
    let cut = h
        .cut_after
        .expect("the backstop did not cut the connection");
    println!("cut {cut:?} after the revoke, backstop window {LONG_BACKSTOP_SECS} s");
    assert!(
        cut > PUSHED_WITHIN,
        "cut {cut:?} after the revoke, with no push"
    );
}

#[test]
fn a_revoke_cuts_an_open_connection_by_push_long_before_the_backstop_poll() {
    let e = env();
    e.window_secs.set(LONG_BACKSTOP_SECS);
    let (_b, rt, session, mut open) = held_connection(&e);
    // The backstop poll is 30 s away, twice the asserted bound.
    assert!(LONG_BACKSTOP_SECS / 2 >= PUSHED_WITHIN.as_secs() * 2);
    let revoked = Instant::now();
    rt.deny(RESPONDER, Scope::Session(session)).unwrap();
    assert!(
        open.closed_within(PUSHED_WITHIN),
        "the open connection outlived the revoke by more than {PUSHED_WITHIN:?}"
    );
    println!("closed {:?} after the revoke", revoked.elapsed());
    assert!(revoked.elapsed() < PUSHED_WITHIN);
}

#[test]
fn the_workload_is_told_why_a_pushed_cut_closed_it() {
    let e = env();
    e.window_secs.set(LONG_BACKSTOP_SECS);
    let (_b, rt, session, mut open) = held_connection(&e);
    rt.deny(RESPONDER, Scope::Session(session)).unwrap();
    let begun = Instant::now();
    let err = loop {
        std::thread::sleep(Duration::from_millis(50));
        if let Err(err) = open.query("select 1") {
            break err;
        }
        assert!(
            begun.elapsed() < PUSHED_WITHIN,
            "the connection stayed open"
        );
    };
    assert!(err.contains("core revoked the connection"), "{err:?}");
    // The end of the connection leaves the refusal record a failed
    // reauthorization would have (ADR 0010).
    let denied = crate::runtime::refusal_code(&crate::runtime::Refusal::Denied);
    let begun = Instant::now();
    loop {
        let recorded = e
            .audit()
            .iter()
            .any(|a| a.action == AuditAction::ProxyReauth as u8 && a.outcome == denied);
        if recorded {
            break;
        }
        assert!(
            begun.elapsed() < Duration::from_secs(60),
            "no refusal record for the pushed cut"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Defeat run: without the push channel the same revoke is not seen until
/// the backstop poll, which is thirty seconds away.
#[test]
fn defeat_run_without_the_push_the_connection_survives_until_the_backstop() {
    let e = env();
    e.window_secs.set(LONG_BACKSTOP_SECS);
    e.no_push.set(true);
    let (_b, rt, session, mut open) = held_connection(&e);
    rt.deny(RESPONDER, Scope::Session(session)).unwrap();
    assert!(
        !open.closed_within(PUSHED_WITHIN),
        "the connection closed with no push, before the backstop poll"
    );
    assert_eq!(open.query("select current_user").unwrap(), vec![ROLE]);
}

/// With the channel broken the backstop still cuts the connection, inside its
/// own interval (the grant's window).
#[test]
fn with_the_push_channel_broken_the_backstop_cuts_within_its_interval() {
    let e = env();
    let backstop = 6;
    e.window_secs.set(backstop);
    e.no_push.set(true);
    let (_b, rt, session, mut open) = held_connection(&e);
    let revoked = Instant::now();
    rt.deny(RESPONDER, Scope::Session(session)).unwrap();
    assert!(
        open.closed_within(Duration::from_secs(backstop * 10)),
        "the backstop poll did not cut the connection"
    );
    let after = revoked.elapsed();
    println!("closed {after:?} after the revoke, backstop {backstop} s");
}

#[test]
fn a_session_that_ends_at_its_expiry_is_cut_by_push_too() {
    let e = env();
    e.window_secs.set(LONG_BACKSTOP_SECS);
    let (_b, _rt, _session, mut open) = held_connection(&e);
    e.time.fetch_add(61, Ordering::SeqCst);
    assert!(
        open.closed_within(PUSHED_WITHIN),
        "an expired session's connection stayed open"
    );
}

#[test]
fn only_a_postgres_broker_may_ask_for_its_connections_to_cut() {
    let e = env();
    let rt = e.stocked(me(), &upstream().to_string());
    let session = e.bound(&rt, me());
    assert!(matches!(
        rt.db_revoke_subscribe(BROKER + 1, session),
        Err(crate::runtime::Refusal::Unauthorized)
    ));
    assert_eq!(
        rt.db_connections_to_cut(BROKER + 1, session),
        Err(crate::runtime::Refusal::Unauthorized)
    );
    // One broker UID and session holds a few channels, then is refused.
    let held: Vec<_> = (0..crate::runtime::MAX_PUSH_CHANNELS)
        .map(|_| rt.db_revoke_subscribe(BROKER, session).expect("a channel"))
        .collect();
    assert!(matches!(
        rt.db_revoke_subscribe(BROKER, session),
        Err(crate::runtime::Refusal::Unavailable)
    ));
    drop(held);
    assert!(rt.db_revoke_subscribe(BROKER, session).is_ok());
    assert_eq!(rt.db_connections_to_cut(BROKER, session), Ok(vec![]));
}

#[test]
fn defeat_run_without_per_connection_authorization_a_revoked_session_still_connects() {
    // The revoke test's refusal comes from the per-connection check. With it
    // turned off the same steps connect after the revoke.
    //
    // Only that check is turned off. The push channel and the backstop poll
    // cut an open connection of a revoked session, which is a different
    // property, and left on they race this test's one query: on a loaded host
    // the push cut (refusal 13) landed before the answer. The push is hidden
    // and the backstop is a minute away, so neither can end the connection
    // while the query runs.
    let mut e = env();
    e.defeat = true;
    e.no_push.set(true);
    e.window_secs.set(LONG_BACKSTOP_SECS);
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
        upstream_tls: None,
        path: PATH.into(),
        database: DATABASE.into(),
        role: ROLE.into(),
        scopes: set(&["connect"]),
        handshake_timeout: Duration::from_secs(1),
        login_from_secret: false,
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

// ---- query cancel -------------------------------------------------------

/// The text of the long query the cancel tests run.
const LONG_QUERY: &str = "select pg_sleep(120)";

impl Client {
    /// Sends one simple query and does not wait for its result.
    fn start(&mut self, sql: &str) {
        let mut out = BytesMut::new();
        frontend::query(sql, &mut out).unwrap();
        self.s.write_all(&out).unwrap();
    }

    /// The first `ErrorResponse` of the running query, if one arrives
    /// within `limit`. `None` means the query is still running.
    fn error_within(&mut self, limit: Duration) -> Option<String> {
        self.s.set_read_timeout(Some(limit)).unwrap();
        let end = Instant::now() + limit;
        loop {
            match Message::parse(&mut self.buf).unwrap() {
                Some(Message::ErrorResponse(b)) => return Some(error_text(&b)),
                Some(_) => continue,
                None => {}
            }
            if Instant::now() >= end {
                return None;
            }
            let mut chunk = [0u8; 4096];
            match self.s.read(&mut chunk) {
                Ok(0) => return Some("connection closed".into()),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return None
                }
                Err(e) => return Some(e.to_string()),
            }
        }
    }
}

/// A protocol 3.0 `CancelRequest` for `key`.
fn cancel_bytes(key: (i32, i32)) -> Vec<u8> {
    let mut out = BytesMut::new();
    frontend::cancel_request(key.0, key.1, &mut out);
    out.to_vec()
}

/// Sends a `CancelRequest` on a new connection to the broker's endpoint, and
/// waits until the broker closes it.
fn cancel_through(socket: &Path, key: (i32, i32)) {
    let mut s = StdUnix::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(&cancel_bytes(key)).unwrap();
    let mut rest = Vec::new();
    let _ = s.read_to_end(&mut rest);
    assert!(rest.is_empty(), "a cancel gets no reply");
}

/// Waits until the server runs `LONG_QUERY` for process `pid`.
fn wait_running(pid: i32) {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let n = pg()
            .pg
            .psql(&format!(
                "select count(*) from pg_stat_activity \
                 where pid = {pid} and state = 'active' and query = '{LONG_QUERY}'"
            ))
            .unwrap();
        if n.trim() == "1" {
            return;
        }
        assert!(Instant::now() < end, "the long query never started");
        std::thread::sleep(Duration::from_millis(50));
    }
}

const CANCELLED: &str = "canceling statement due to user request";

#[test]
fn a_long_query_is_cancelled_through_the_broker() {
    let e = env();
    let rt = e.stocked(me(), &upstream().to_string());
    let session = e.bound(&rt, me());
    let b = e.broker(&rt, session);
    let mut c = Client::connect(&b.socket, &startup_params(&[])).unwrap();
    let key = c.key.expect("the broker passes a cancel key");
    assert_eq!(b.keys.len(), 1);
    c.start(LONG_QUERY);
    wait_running(key.0);

    // The key the workload holds is not the server's: sent to Postgres
    // directly it cancels nothing.
    let mut direct = std::net::TcpStream::connect(upstream()).unwrap();
    direct.write_all(&cancel_bytes(key)).unwrap();
    let _ = direct.read_to_end(&mut Vec::new());
    assert_eq!(c.error_within(Duration::from_secs(2)), None);

    // Through the broker, from the workload that opened the connection, it
    // cancels the query and the connection stays usable.
    let started = Instant::now();
    cancel_through(&b.socket, key);
    let err = c.error_within(Duration::from_secs(30)).expect("cancelled");
    assert!(err.contains(CANCELLED), "{err}");
    assert!(started.elapsed() < Duration::from_secs(30));
    loop {
        match c.next().unwrap() {
            Message::ReadyForQuery(_) => break,
            _ => continue,
        }
    }
    assert_eq!(c.query("select current_user").unwrap(), vec![ROLE]);

    // The key ends with its connection.
    drop(c);
    let end = Instant::now() + Duration::from_secs(10);
    while !b.keys.is_empty() {
        assert!(Instant::now() < end, "the key outlived its connection");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Two workloads, A and B, each with its own broker instance and session,
/// sharing one cancel-key table. A runs a long query. B presents A's key,
/// and A presents forged keys. Returns whether any of those cancelled A's
/// query, after checking that A's own key still does.
fn foreign_or_forged_cancel_lands(defeat: bool) -> bool {
    let keys = CancelKeys::new();
    let ea = env();
    let rta = ea.stocked(me(), &upstream().to_string());
    let sa = ea.bound(&rta, me());
    let ka = Arc::clone(&keys);
    let a = ea.broker_with(&rta, sa, move |b| b.with_cancel_keys(ka));
    let eb = env();
    let rtb = eb.stocked(me(), &upstream().to_string());
    let sb = eb.bound(&rtb, me());
    let kb = Arc::clone(&keys);
    let b = eb.broker_with(&rtb, sb, move |b| {
        let b = b.with_cancel_keys(kb);
        if defeat {
            b.defeat_cancel_owner()
        } else {
            b
        }
    });

    let mut victim = Client::connect(&a.socket, &startup_params(&[])).unwrap();
    let key = victim.key.unwrap();
    let mut other = Client::connect(&b.socket, &startup_params(&[])).unwrap();
    assert_ne!(other.key.unwrap(), key);
    assert_eq!(keys.len(), 2);
    victim.start(LONG_QUERY);
    wait_running(key.0);

    // B's workload, through its own endpoint, presents A's key.
    cancel_through(&b.socket, key);
    // Forged keys at A's own endpoint: A's process ID with another secret,
    // and B's process ID with A's secret.
    cancel_through(&a.socket, (key.0, key.1.wrapping_add(1)));
    cancel_through(&a.socket, (other.key.unwrap().0, key.1));
    // The defeat run needs the foreign cancel to arrive, which a busy host
    // delays. The real run can only watch for a while that it does not.
    let watch = Duration::from_secs(if defeat { 60 } else { 3 });
    let landed = victim.error_within(watch);
    if let Some(err) = &landed {
        assert!(err.contains(CANCELLED), "{err}");
        return true;
    }

    // A's own key, from A, still cancels.
    cancel_through(&a.socket, key);
    let err = victim
        .error_within(Duration::from_secs(30))
        .expect("the owner's cancel lands");
    assert!(err.contains(CANCELLED), "{err}");
    assert_eq!(other.query("select 1").unwrap(), vec!["1"]);
    false
}

#[test]
fn a_cancel_for_another_workloads_connection_or_a_forged_key_is_refused() {
    assert!(
        !foreign_or_forged_cancel_lands(false),
        "another workload, or a forged key, cancelled the query"
    );
}

#[test]
fn defeat_run_forwarding_any_key_lets_another_workload_cancel() {
    // The refusal above comes from the owner check. With it turned off the
    // same steps cancel the victim's query.
    assert!(foreign_or_forged_cancel_lands(true));
}

#[test]
fn a_cancel_key_belongs_to_one_instance_and_one_workload_uid() {
    let keys = CancelKeys::default();
    let owner = Owner {
        instance: [1; 16],
        uid: 1000,
    };
    let upstream: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
    let minted = keys
        .register(
            77,
            CancelTarget {
                owner,
                upstream,
                tls: None,
                secret: 4242,
            },
        )
        .unwrap();
    assert_eq!(
        keys.target_for((77, minted), owner, false)
            .map(|(t, pid)| (t.upstream, pid, t.secret)),
        Some((upstream, 77, 4242))
    );
    let other_uid = Owner { uid: 1001, ..owner };
    let other_instance = Owner {
        instance: [2; 16],
        ..owner
    };
    assert!(keys.target_for((77, minted), other_uid, false).is_none());
    assert!(keys
        .target_for((77, minted), other_instance, false)
        .is_none());
    assert!(keys.target_for((77, 4242), owner, false).is_none());
    assert!(keys.target_for((78, minted), owner, false).is_none());
    keys.remove((77, minted));
    assert!(keys.target_for((77, minted), owner, false).is_none());
}

// ---- upstream TLS ---------------------------------------------------------

/// The roots that trust the shared testpg's server certificate. TLS is
/// turned on in that Postgres once: a private authority signs a certificate
/// for `127.0.0.1` and `localhost`. Plaintext connections still work, so the
/// other tests are unchanged.
fn testpg_roots() -> rustls::RootCertStore {
    static CA: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let pem = CA.get_or_init(|| pg().pg.enable_tls().expect("turn TLS on in testpg"));
    roots_of(pem.as_bytes())
}

fn roots_of(pem: &[u8]) -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls_pemfile::certs(&mut &pem[..]) {
        roots.add(c.unwrap()).unwrap();
    }
    assert!(!roots.is_empty());
    roots
}

/// The name testpg's certificate is valid for, and one it is not.
const PG_NAME: &str = "localhost";
const WRONG_NAME: &str = "wrong.example";

/// A broker over `tls` to the shared testpg, and one workload query.
fn query_over(tls: UpstreamTls, sql: &str) -> Result<Vec<String>, String> {
    let e = env();
    *e.upstream_tls.borrow_mut() = Some(tls);
    let rt = e.stocked(me(), &upstream().to_string());
    let session = e.bound(&rt, me());
    let b = e.broker(&rt, session);
    let mut c = Client::connect(&b.socket, &startup_params(&[]))?;
    c.query(sql)
}

/// Whether the server reports this connection as TLS.
const SSL_IN_USE: &str = "select ssl from pg_stat_ssl where pid = pg_backend_pid()";

#[test]
fn over_verified_tls_a_workload_queries_and_the_upstream_session_is_encrypted() {
    // Require: the server must offer SCRAM-SHA-256-PLUS, so the exchange
    // that succeeds here is bound to the server's certificate.
    let tls = UpstreamTls::new(testpg_roots(), PG_NAME, ChannelBindingMode::Require).unwrap();
    assert_eq!(query_over(tls, SSL_IN_USE).unwrap(), vec!["t"]);
    // The certificate is also valid for the IP address it is reached on.
    let tls = UpstreamTls::new(testpg_roots(), "127.0.0.1", ChannelBindingMode::Prefer).unwrap();
    assert_eq!(query_over(tls, SSL_IN_USE).unwrap(), vec!["t"]);
}

#[test]
fn a_certificate_for_another_name_is_refused() {
    let tls = UpstreamTls::new(testpg_roots(), WRONG_NAME, ChannelBindingMode::Prefer).unwrap();
    let err = query_over(tls, "select 1").unwrap_err();
    assert!(err.contains("upstream TLS failed"), "{err}");
    assert!(err.to_lowercase().contains("name"), "{err}");
}

#[test]
fn defeat_run_without_the_name_check_a_certificate_for_another_name_connects() {
    // The same roots and the same wrong name, with only the name check
    // skipped: the connection that the test above refuses goes through, so
    // the name check is what refuses it.
    let tls =
        UpstreamTls::defeat_name_check(testpg_roots(), WRONG_NAME, ChannelBindingMode::Prefer)
            .unwrap();
    assert_eq!(query_over(tls, SSL_IN_USE).unwrap(), vec!["t"]);
}

#[test]
fn a_certificate_from_an_untrusted_authority_is_refused() {
    let other = crate::proxy::PerRunCa::generate().unwrap();
    let tls = UpstreamTls::new(
        roots_of(other.cert_pem().as_bytes()),
        PG_NAME,
        ChannelBindingMode::Prefer,
    )
    .unwrap();
    let err = query_over(tls, "select 1").unwrap_err();
    assert!(err.contains("upstream TLS failed"), "{err}");
}

#[test]
fn the_server_checks_the_channel_binding() {
    // A wrong `tls-server-end-point` hash, as a relay with another
    // certificate would present: the server refuses the SCRAM exchange.
    let tls = UpstreamTls::new(testpg_roots(), PG_NAME, ChannelBindingMode::Require)
        .unwrap()
        .corrupt_binding();
    let err = query_over(tls, "select 1").unwrap_err();
    assert!(err.contains("upstream authentication failed"), "{err}");
}

/// The 8-byte `SSLRequest`.
fn ssl_request() -> Vec<u8> {
    let mut out = BytesMut::new();
    frontend::ssl_request(&mut out);
    out.to_vec()
}

/// A broker over TLS to `addr`, and one workload connection's error.
fn tls_error_from(addr: std::net::SocketAddr, tls: UpstreamTls) -> String {
    let e = env();
    *e.upstream_tls.borrow_mut() = Some(tls);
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
    connect_and_ask(&socket).unwrap_err()
}

#[test]
fn an_upstream_that_refuses_tls_or_answers_in_plaintext_gets_no_startup() {
    // `N` is a refusal of TLS: the broker never falls back to plaintext, so
    // the upstream sees the TLS request and nothing else. `S` followed by
    // plaintext Postgres bytes fails the handshake: those bytes are never
    // read as a server message.
    for (reply, name) in [
        (b"N".to_vec(), "refused"),
        (
            [b"S".as_slice(), AUTHENTICATION_OK].concat(),
            "plaintext after S",
        ),
        (b"E".to_vec(), "error"),
    ] {
        let (addr, h) = fake_upstream(reply);
        let tls = UpstreamTls::new(testpg_roots(), PG_NAME, ChannelBindingMode::Prefer).unwrap();
        let err = tls_error_from(addr, tls);
        assert!(err.contains("upstream TLS failed"), "{name}: {err}");
        let sent = h.join().unwrap();
        assert!(sent.starts_with(&ssl_request()), "{name}: no TLS request");
        if name == "refused" {
            assert_eq!(sent, ssl_request(), "{name}: sent more than the request");
        }
        assert!(
            !contains(&sent, format!("user\0{ROLE}\0").as_bytes()),
            "{name}: startup sent"
        );
        assert!(
            !contains(&sent, pg().password.as_bytes()),
            "{name}: password sent"
        );
    }
}

/// A TLS Postgres impostor with a certificate the broker trusts, offering
/// only SCRAM-SHA-256 (no PLUS). It records what the broker sends after its
/// startup message.
fn tls_upstream_without_plus(
    ca: &crate::proxy::PerRunCa,
) -> (std::net::SocketAddr, std::thread::JoinHandle<Vec<u8>>) {
    let (cert, key) = ca.issue_server_cert(PG_NAME).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let h = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut req = [0u8; 8];
        s.read_exact(&mut req).unwrap();
        s.write_all(b"S").unwrap();
        let mut conn = rustls::ServerConnection::new(Arc::new(config)).unwrap();
        let mut tls = rustls::Stream::new(&mut conn, &mut s);
        let mut len = [0u8; 4];
        tls.read_exact(&mut len).unwrap();
        let mut startup = vec![0u8; u32::from_be_bytes(len) as usize - 4];
        tls.read_exact(&mut startup).unwrap();
        let mut sasl = BytesMut::new();
        sasl.extend_from_slice(b"R");
        let body = b"\0\0\0\x0aSCRAM-SHA-256\0\0";
        sasl.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        sasl.extend_from_slice(body);
        tls.write_all(&sasl).unwrap();
        tls.flush().unwrap();
        let mut got = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match tls.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    got.extend_from_slice(&chunk[..n]);
                    // The initial response arrived: answer nothing more.
                    if got.len() > 5 {
                        break;
                    }
                }
            }
        }
        got
    });
    (addr, h)
}

#[test]
fn require_refuses_a_server_without_channel_binding_and_prefer_tells_it_the_client_binds() {
    let ca = crate::proxy::PerRunCa::generate().unwrap();
    let roots = || roots_of(ca.cert_pem().as_bytes());

    // Require: refused before any SASL message is sent.
    let (addr, h) = tls_upstream_without_plus(&ca);
    let tls = UpstreamTls::new(roots(), PG_NAME, ChannelBindingMode::Require).unwrap();
    let err = tls_error_from(addr, tls);
    assert!(err.contains("offered no channel binding"), "{err}");
    assert!(h.join().unwrap().is_empty(), "a SASL message was sent");

    // Prefer: SCRAM-SHA-256 with the `y` flag, so a real server that offered
    // PLUS and had it stripped would refuse the exchange.
    let (addr, h) = tls_upstream_without_plus(&ca);
    let tls = UpstreamTls::new(roots(), PG_NAME, ChannelBindingMode::Prefer).unwrap();
    let _ = tls_error_from(addr, tls);
    let sent = h.join().unwrap();
    assert_eq!(sent.first(), Some(&b'p'), "no SASL initial response");
    assert!(contains(&sent, b"SCRAM-SHA-256\0"), "mechanism");
    assert!(
        contains(&sent, b"y,,n="),
        "client-first message without the y flag"
    );
    assert!(!contains(&sent, pg().password.as_bytes()));
}

#[test]
fn a_non_loopback_upstream_binds_only_with_verified_tls() {
    let e = env();
    let rt = e.stocked(me(), "192.0.2.1:6000");
    let session = e.bound(&rt, me());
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
    let ca = crate::proxy::PerRunCa::generate().unwrap();
    let mut cfg = e.broker_cfg();
    cfg.upstream = "192.0.2.1:6000".parse().unwrap();
    let plain = PgBroker::bind(cfg.clone(), authority.clone()).err();
    assert_eq!(
        plain.expect("plaintext refused").kind(),
        std::io::ErrorKind::InvalidInput
    );
    cfg.upstream_tls = Some(
        UpstreamTls::new(
            roots_of(ca.cert_pem().as_bytes()),
            "db.example",
            ChannelBindingMode::Require,
        )
        .unwrap(),
    );
    assert!(PgBroker::bind(cfg, authority).is_ok());
}

#[test]
fn upstream_tls_needs_a_trusted_root_and_a_valid_name() {
    let empty = UpstreamTls::new(
        rustls::RootCertStore::empty(),
        PG_NAME,
        ChannelBindingMode::Prefer,
    );
    assert_eq!(empty.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
    let ca = crate::proxy::PerRunCa::generate().unwrap();
    let bad = UpstreamTls::new(
        roots_of(ca.cert_pem().as_bytes()),
        "not a name",
        ChannelBindingMode::Prefer,
    );
    assert_eq!(bad.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn the_end_point_hash_follows_the_certificate_signature_hash() {
    use sha2::Digest;
    for (alg, len) in [
        (&rcgen::PKCS_ECDSA_P256_SHA256, 32),
        (&rcgen::PKCS_ECDSA_P384_SHA384, 48),
    ] {
        let key = rcgen::KeyPair::generate_for(alg).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["x.example".to_string()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let der = cert.der().to_vec();
        let h = tls_server_end_point(&der).unwrap();
        assert_eq!(h.len(), len);
        let want = if len == 32 {
            sha2::Sha256::digest(&der).to_vec()
        } else {
            sha2::Sha384::digest(&der).to_vec()
        };
        assert_eq!(h, want);
    }
    // Ed25519 names no hash: no binding, as in Postgres.
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let cert = rcgen::CertificateParams::new(vec!["x.example".to_string()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    assert_eq!(tls_server_end_point(cert.der()), None);
}

#[test]
fn a_long_query_over_tls_is_cancelled_over_tls() {
    let e = env();
    *e.upstream_tls.borrow_mut() =
        Some(UpstreamTls::new(testpg_roots(), PG_NAME, ChannelBindingMode::Require).unwrap());
    let rt = e.stocked(me(), &upstream().to_string());
    let session = e.bound(&rt, me());
    let b = e.broker(&rt, session);
    let mut c = Client::connect(&b.socket, &startup_params(&[])).unwrap();
    let key = c.key.expect("the broker passes a cancel key");
    c.start(LONG_QUERY);
    wait_running(key.0);
    cancel_through(&b.socket, key);
    let err = c.error_within(Duration::from_secs(30)).expect("cancelled");
    assert!(err.contains(CANCELLED), "{err}");
}

// ---- a slow end call never stalls the broker's runtime ---------------------

/// Core as a fake: every connection is granted at once, and every end call
/// takes `end_delay`, as a core that answers at its call timeout would.
struct SlowEndCore {
    end_delay: Duration,
    granted: std::sync::Mutex<Vec<[u8; 32]>>,
    ends_started: AtomicU64,
    ended: std::sync::Mutex<Vec<[u8; 32]>>,
}

impl Authority for SlowEndCore {
    fn connect(&self, c: DbConnect<'_>) -> Result<DbGrant, Declined> {
        let hash = db_connect_hash(&c);
        self.granted.lock().unwrap().push(hash);
        Ok(DbGrant {
            auth: ProxyAuthorization {
                session_id: [7; 16],
                request_hash: hash,
                authorized_at: 1_000,
                expires_at: 1_060,
                policy_epoch: 1,
            },
            secret: BrokerSecret::new(
                [7; 16],
                PATH.into(),
                1,
                1_060,
                Zeroizing::new(b"not-a-real-password".to_vec()),
            ),
        })
    }

    fn reauthorize(&self, _: [u8; 32]) -> Result<ProxyAuthorization, Declined> {
        Err(Declined::Unavailable(CallPhase::Reply))
    }

    fn end(&self, connection_hash: [u8; 32]) {
        self.ends_started.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.end_delay);
        self.ended.lock().unwrap().push(connection_hash);
    }
}

/// An upstream that closes every connection at once, so each granted
/// workload connection ends right after its authorization.
fn closing_upstream() -> std::net::SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        for s in l.incoming() {
            drop(s);
        }
    });
    addr
}

/// Sends one startup packet and reads the broker's reply up to its close.
fn startup_reply(socket: &Path) -> Vec<u8> {
    let mut s = StdUnix::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut out = BytesMut::new();
    let params = startup_params(&[]);
    frontend::startup_message(
        params.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        &mut out,
    )
    .unwrap();
    s.write_all(&out).unwrap();
    let mut reply = Vec::new();
    let _ = s.read_to_end(&mut reply);
    reply
}

/// Ends `ENDING` connections at once on a 2-worker runtime while every end
/// call is slow, then makes a new connection. Returns how many end calls had
/// returned when its reply came, after checking each granted connection was
/// ended exactly once.
fn ends_a_new_connection_waited_for(defeat: bool) -> usize {
    const ENDING: usize = 4;
    // Also how long a busy host may take to answer the new connection.
    let end_delay = Duration::from_secs(10);
    let sock_dir = tempfile::tempdir().unwrap();
    let cfg = PgBrokerConfig {
        socket_dir: sock_dir.path().to_path_buf(),
        socket_number: SOCKET_NUMBER,
        upstream: closing_upstream(),
        upstream_tls: None,
        path: PATH.into(),
        database: DATABASE.into(),
        role: ROLE.into(),
        scopes: set(&["connect"]),
        handshake_timeout: Duration::from_secs(30),
        login_from_secret: false,
    };
    let core = Arc::new(SlowEndCore {
        end_delay,
        granted: std::sync::Mutex::new(Vec::new()),
        ends_started: AtomicU64::new(0),
        ended: std::sync::Mutex::new(Vec::new()),
    });
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let broker = {
        let _g = tokio_rt.enter();
        let b = PgBroker::bind(cfg, Arc::clone(&core) as Arc<dyn Authority>).unwrap();
        if defeat {
            b.defeat_end_off_worker()
        } else {
            b
        }
    };
    let socket = broker.socket_path();
    tokio_rt.spawn(broker.run());

    let clients: Vec<_> = (0..ENDING)
        .map(|_| {
            let socket = socket.clone();
            std::thread::spawn(move || startup_reply(&socket))
        })
        .collect();
    // At least both workers' worth of end calls are under way.
    let begun = Instant::now();
    while core.ends_started.load(Ordering::SeqCst) < 2 {
        assert!(
            begun.elapsed() < Duration::from_secs(60),
            "no end call began"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let reply = startup_reply(&socket);
    let waited_for = core.ended.lock().unwrap().len();
    assert!(
        !contains(&reply, b"not authorized"),
        "the new connection was refused"
    );
    assert_eq!(
        core.granted.lock().unwrap().len(),
        ENDING + 1,
        "core was asked once per connection"
    );

    for c in clients {
        let reply = c.join().unwrap();
        assert!(!contains(&reply, b"not authorized"));
    }
    // Every granted connection is ended, exactly once.
    let begun = Instant::now();
    while core.ended.lock().unwrap().len() < ENDING + 1 {
        assert!(
            begun.elapsed() < Duration::from_secs(120),
            "an end was lost"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(tokio_rt);
    let mut granted = core.granted.lock().unwrap().clone();
    let mut ended = core.ended.lock().unwrap().clone();
    granted.sort();
    ended.sort();
    assert_eq!(ended, granted, "each connection ended exactly once");
    assert_eq!(core.ends_started.load(Ordering::SeqCst), ENDING as u64 + 1);
    waited_for
}

#[test]
fn slow_end_calls_never_delay_a_new_connections_authorization() {
    let waited_for = ends_a_new_connection_waited_for(false);
    assert_eq!(waited_for, 0, "a new connection waited behind end calls");
}

#[test]
fn defeat_run_an_end_call_on_the_async_worker_delays_a_new_connection() {
    let waited_for = ends_a_new_connection_waited_for(true);
    assert!(waited_for > 0, "the defeat run did not stall the runtime");
}

// ---- a connection held past the session window, alone and under load -------

/// How long each held connection is held, polled every [`POLL`].
const HELD: Duration = Duration::from_secs(150);
const POLL: Duration = Duration::from_secs(5);
/// The slow disk of the loaded runs: every journal append waits this long.
const SLOW_APPEND_MS: u64 = 1_000;
/// Clients that connect, ask and disconnect in a loop in the loaded runs.
const LOAD_CLIENTS: usize = 6;

/// What one held-connection run saw.
struct Held {
    /// When the held connection first failed a poll, if it did.
    dropped_at: Option<Duration>,
    /// The new connections opened beside the held one that failed, with when.
    new_failed: Vec<String>,
    /// The new connections opened beside the held one that worked.
    new_opened: usize,
    /// Connections the load clients completed.
    load_done: u64,
    /// Whether the broker closed the held connection within three windows of
    /// a revoke. `None` when it had dropped before the revoke.
    closed_after_revoke: Option<bool>,
    /// How long after the revoke the broker closed the held connection.
    cut_after: Option<Duration>,
    /// Reauthorizations core refused as `StaleLiveness` before the revoke.
    stale_reauths: usize,
}

/// The load of one held-connection run.
#[derive(Default)]
struct Load {
    /// How long the connection is held, polled every [`POLL`].
    held: Duration,
    /// Clients that connect, ask and disconnect in a loop.
    clients: usize,
    /// How long each journal write waits under the state lock.
    append_delay_ms: u64,
    /// How long each journal fsync waits before it runs.
    sync_delay_ms: u64,
    /// Open one more connection after each poll, and record whether it works.
    new_every_poll: bool,
    /// Turn off the keep-alive priority, and run broker calls on the daemon's
    /// async workers.
    defeat_keep_alive: bool,
    /// Hold the state lock through each broker call's fsync, one per call.
    defeat_group_commit: bool,
    /// The grant's window in seconds, and so the backstop poll. 0 keeps the
    /// 5 s window of the runs that predate the push.
    window_secs: u64,
    /// The broker is given no push channel.
    no_push: bool,
}

/// The production path end to end: core on the system clock behind the real
/// daemon socket on a 2-worker runtime, the broker on a runtime of its own
/// asking core over the wire ([`WireCore`]), and the session renewed from a
/// thread 21 s after each renewal, as `melt_test::ccsd` does. One workload
/// connection is held for [`HELD`] and polled every [`POLL`] while
/// `load` clients connect in a loop on a disk whose appends take
/// `append_delay_ms`. Then the session is revoked. `defeat` turns off the
/// keep-alive priority, so reauthorizations queue behind new connections
/// again and the daemon runs broker calls on its async workers.
fn hold_a_connection(load: usize, append_delay_ms: u64, defeat: bool) -> Held {
    hold(Load {
        held: HELD,
        clients: load,
        append_delay_ms,
        defeat_keep_alive: defeat,
        ..Load::default()
    })
}

/// [`hold_a_connection`] under any [`Load`].
fn hold(l: Load) -> Held {
    let (load, append_delay_ms, defeat) = (l.clients, l.append_delay_ms, l.defeat_keep_alive);
    use crate::daemon::{Config as DaemonConfig, Daemon};
    let e = env();
    let destination = upstream().to_string();
    *e.dest.borrow_mut() = destination.clone();
    let mut cfg = e.cfg();
    cfg.clock = crate::runtime::system_clock();
    // The daemon takes the broker from the kernel peer UID: this process.
    cfg.brokers = [(me(), PROVIDER.to_string())].into_iter().collect();
    cfg.defeat_keep_alive_priority = defeat;
    cfg.defeat_group_commit = l.defeat_group_commit;
    // The load test keeps the poll that predates the push.
    cfg.db_window_secs = if l.window_secs == 0 {
        STREAM_REAUTH_SECS
    } else {
        l.window_secs
    };
    let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
    let mut r = rule(
        "app-db",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(60),
            scopes: Some(set(&["connect"])),
            destinations: Some(set(&[&destination])),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    );
    r.selectors.uids = BTreeSet::from([me()]);
    rt.apply_policy(ADMIN, &policy(vec![r]).encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    rt.import_secret(
        ADMIN,
        me(),
        PATH,
        1,
        PROVIDER,
        Zeroizing::new(pg().password.as_bytes().to_vec()),
    )
    .unwrap();
    let wall = || crate::runtime::system_clock()();
    let incarnation = [101; 16];
    let ids = SessionIds {
        service_id: [1; 16],
        incarnation_id: incarnation,
        nonce: [51; 16],
        digest: [8; 32],
        job_deadline: None,
    };
    let mut req = crate::policy::tests::request();
    req.uid = me();
    req.path = PATH.into();
    req.assurance = 0;
    req.scopes = set(&["connect"]);
    req.destination = Some(destination.clone());
    req.upstream_lifetime_secs = None;
    req.local_lifetime_secs = 60;
    let session = rt.prepare_session(me(), ids, req).unwrap();
    rt.bind_session(
        me(),
        session,
        Evidence {
            incarnation_id: incarnation,
            nonce: [51; 16],
            service_id: [1; 16],
            digest: [8; 32],
            observed_at: wall(),
        },
    )
    .unwrap();

    let socket = e.sock_dir.path().join("core.sock");
    let daemon_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    {
        let _g = daemon_rt.enter();
        let daemon = Daemon::bind(DaemonConfig {
            socket_path: socket.clone(),
            allowed_uids: BTreeSet::from([me()]),
            frame_deadline: Duration::from_secs(5),
        })
        .unwrap()
        .with_runtime(Arc::clone(&rt))
        .with_log_sink(Arc::new(|_| {}));
        daemon_rt.spawn(daemon.run());
    }
    let endpoint = tempfile::tempdir().unwrap();
    let broker_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let endpoint_socket = {
        let _g = broker_rt.enter();
        let mut bc = e.broker_cfg();
        bc.socket_dir = endpoint.path().to_path_buf();
        let wire: Arc<dyn Authority> = Arc::new(WireCore {
            socket,
            session_id: session,
            incarnation_id: incarnation,
            timeout: Duration::from_secs(10),
        });
        let wire = if l.no_push {
            Arc::new(NoPush(wire))
        } else {
            wire
        };
        let broker = PgBroker::bind(bc, wire).unwrap();
        let s = broker.socket_path();
        broker_rt.spawn(broker.run());
        s
    };

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let renewer = {
        let (rt, stop) = (Arc::clone(&rt), Arc::clone(&stop));
        std::thread::spawn(move || {
            let (mut last, mut tried) = (Instant::now(), Instant::now());
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(250));
                if last.elapsed() < Duration::from_secs(21)
                    || tried.elapsed() < Duration::from_secs(1)
                {
                    continue;
                }
                tried = Instant::now();
                let seen = crate::runtime::Presence {
                    incarnation_id: incarnation,
                    service_id: [1; 16],
                    digest: [8; 32],
                    observed_at: wall(),
                };
                if rt.renew_session(me(), session, seen).is_ok() {
                    last = Instant::now();
                }
            }
        })
    };

    let mut held = Client::connect(&endpoint_socket, &startup_params(&[])).unwrap();
    assert_eq!(held.query("select current_user").unwrap(), vec![ROLE]);
    rt.journal_append_delay()
        .store(append_delay_ms, Ordering::SeqCst);
    rt.journal_sync_delay()
        .store(l.sync_delay_ms, Ordering::SeqCst);
    let load_done = Arc::new(AtomicU64::new(0));
    let clients: Vec<_> = (0..load)
        .map(|_| {
            let (stop, done, s) = (
                Arc::clone(&stop),
                Arc::clone(&load_done),
                endpoint_socket.clone(),
            );
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    if connect_and_ask(&s).is_ok() {
                        done.fetch_add(1, Ordering::SeqCst);
                    }
                }
            })
        })
        .collect();

    let begun = Instant::now();
    let mut dropped_at = None;
    let (mut new_failed, mut new_opened) = (Vec::new(), 0);
    while begun.elapsed() < l.held {
        std::thread::sleep(POLL);
        if held.query("select 1").is_err() {
            dropped_at = Some(begun.elapsed());
            break;
        }
        if l.new_every_poll {
            match connect_and_ask(&endpoint_socket) {
                Ok(_) => new_opened += 1,
                Err(err) => new_failed.push(format!("at {:?}: {err}", begun.elapsed())),
            }
        }
    }
    let stale = crate::runtime::refusal_code(&crate::runtime::Refusal::StaleLiveness);
    let stale_reauths = e
        .audit()
        .iter()
        .filter(|a| a.action == AuditAction::ProxyReauth as u8 && a.outcome == stale)
        .count();
    let revoked_at = Instant::now();
    let closed_after_revoke = if dropped_at.is_none() {
        rt.deny(RESPONDER, Scope::Session(session)).unwrap();
        let wait = (l.window_secs + 3).max(STREAM_REAUTH_SECS * 3);
        Some(held.closed_within(Duration::from_secs(wait)))
    } else {
        None
    };
    let cut_after = closed_after_revoke
        .filter(|closed| *closed)
        .map(|_| revoked_at.elapsed());

    stop.store(true, Ordering::SeqCst);
    rt.journal_append_delay().store(0, Ordering::SeqCst);
    rt.journal_sync_delay().store(0, Ordering::SeqCst);
    for c in clients {
        c.join().unwrap();
    }
    renewer.join().unwrap();
    drop(broker_rt);
    drop(daemon_rt);
    Held {
        dropped_at,
        new_failed,
        new_opened,
        load_done: load_done.load(Ordering::SeqCst),
        closed_after_revoke,
        cut_after,
        stale_reauths,
    }
}

#[test]
fn a_connection_held_past_the_session_window_alone_keeps_working_and_closes_on_revoke() {
    let h = hold_a_connection(0, 0, false);
    assert_eq!(h.dropped_at, None, "the held connection dropped");
    assert_eq!(
        h.closed_after_revoke,
        Some(true),
        "the held connection outlived the revoke"
    );
}

#[test]
fn a_connection_held_while_others_connect_on_a_slow_disk_keeps_working_and_closes_on_revoke() {
    let h = hold_a_connection(LOAD_CLIENTS, SLOW_APPEND_MS, false);
    assert_eq!(h.dropped_at, None, "the held connection dropped under load");
    assert_eq!(h.stale_reauths, 0, "a reauthorization was decided late");
    assert!(h.load_done > 0, "no load client connected");
    assert_eq!(
        h.closed_after_revoke,
        Some(true),
        "the held connection outlived the revoke"
    );
}

/// Defeat run: with reauthorizations queued behind new connections and broker
/// calls on the daemon's async workers, the same load cuts the held
/// connection. Core refuses the late reauthorization as `StaleLiveness`, or
/// the broker's call times out first (refusal 0); both were seen by hand on
/// 7 November 2026, so only the drop is asserted.
#[test]
fn defeat_run_without_keep_alive_priority_a_held_connection_drops_under_load() {
    let h = hold_a_connection(LOAD_CLIENTS, SLOW_APPEND_MS, true);
    assert!(
        h.dropped_at.is_some(),
        "the held connection survived the defeat run"
    );
}

// ---- broker calls under host disk load: group commit ------------------------

/// Clients beside the held connection in the group-commit runs. One fsync per
/// call makes their queue about 24 s long, far past `NEW_ACCESS_WAIT_SECS`, so
/// the defeat run is refused even when a busy host slows the clients down.
/// With 8 the queue sat at the bound, and a loaded host drained it.
const GROUP_LOAD_CLIENTS: usize = 24;
/// The slow fsync of the group-commit runs.
const SLOW_SYNC_MS: u64 = 1_000;

/// The load of the group-commit runs: a connection held 90 s and polled every
/// 5 s, a new connection after each poll, eight clients in a loop, and every
/// fsync 1 s slower than the disk's. The real direct-IO writer is in
/// melt-test's `brokered_pg`, so it never loads the disk under this binary's
/// other held-connection tests.
fn group_commit_load(defeat: bool) -> Load {
    Load {
        held: Duration::from_secs(90),
        clients: GROUP_LOAD_CLIENTS,
        sync_delay_ms: SLOW_SYNC_MS,
        new_every_poll: true,
        defeat_group_commit: defeat,
        ..Load::default()
    }
}

/// Every broker call held core's state lock through its journal fsync, so on
/// a loaded disk the calls ran one fsync at a time: a new connection waited
/// past `NEW_ACCESS_WAIT_SECS` and was refused as `Unavailable` (refusal 99),
/// and a held connection was cut (feature
/// `ccsd-broker-connections-still-drop-under-host-load`). With group commit
/// a call writes its record under the lock and waits for a shared fsync
/// after it, so neither happens. Revocation still closes the held connection
/// within three windows.
#[test]
fn group_commit_keeps_a_held_and_every_new_connection_under_disk_load() {
    let h = hold(group_commit_load(false));
    assert_eq!(h.dropped_at, None, "the held connection dropped under load");
    assert_eq!(
        h.new_failed,
        Vec::<String>::new(),
        "a new connection failed"
    );
    assert!(h.new_opened > 0, "no new connection was made");
    assert!(h.load_done > 0, "no load client connected");
    assert_eq!(h.stale_reauths, 0, "a reauthorization was decided late");
    assert_eq!(
        h.closed_after_revoke,
        Some(true),
        "the held connection outlived the revoke"
    );
}

/// Defeat run: the same load with the state lock held through each broker
/// call's fsync. The calls queue one fsync at a time, so a new connection is
/// refused or the held connection drops.
#[test]
fn defeat_run_fsync_under_the_lock_new_connections_are_refused_under_load() {
    let h = hold(group_commit_load(true));
    assert!(
        h.dropped_at.is_some() || !h.new_failed.is_empty(),
        "the defeat run kept every connection: {} new ones opened",
        h.new_opened
    );
}

/// A runtime with one bound session of this UID and a role password, for a
/// direct call to [`Runtime::authorize_db_connection`]. No Postgres.
fn granting(e: &Env, defeat_durable_ack: bool) -> (Runtime, [u8; 16]) {
    granting_with(e, |cfg| cfg.defeat_durable_ack = defeat_durable_ack)
}

fn granting_with(e: &Env, tweak: impl FnOnce(&mut crate::runtime::Config)) -> (Runtime, [u8; 16]) {
    const DEST: &str = "127.0.0.1:6549";
    *e.dest.borrow_mut() = DEST.to_string();
    let mut cfg = e.cfg();
    tweak(&mut cfg);
    let rt = Runtime::bootstrap(cfg).unwrap();
    let mut r = rule(
        "app-db",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(60),
            scopes: Some(set(&["connect"])),
            destinations: Some(set(&[DEST])),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    );
    r.selectors.uids = BTreeSet::from([me()]);
    rt.apply_policy(ADMIN, &policy(vec![r]).encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    rt.import_secret(
        ADMIN,
        me(),
        PATH,
        1,
        PROVIDER,
        Zeroizing::new(b"crash-consistency-password".to_vec()),
    )
    .unwrap();
    let session = e.bound(&rt, me());
    (rt, session)
}

/// Grants one connection, then crashes the way a power loss may: every
/// journal byte that was not fsynced is lost. Returns whether the restarted
/// runtime's journal holds the grant.
fn grant_then_lose_power(defeat_durable_ack: bool) -> bool {
    let e = env();
    let (rt, session) = granting(&e, defeat_durable_ack);
    let c = DbConnect {
        path: PATH,
        destination: "127.0.0.1:6549",
        database: DATABASE,
        role: ROLE,
        scopes: set(&["connect"]),
        client_uid: me(),
        connection_id: [77; 16],
    };
    let hash = db_connect_hash(&c);
    let live = Liveness {
        incarnation_id: [101; 16],
        observed_at: e.now(),
    };
    // A slow fsync, so an answer sent before it would beat it.
    rt.journal_sync_delay().store(300, Ordering::SeqCst);
    rt.authorize_db_connection(BROKER, session, c, live)
        .expect("the grant");
    rt.crash_losing_unsynced();
    let (_rt, report) = Runtime::open(e.cfg()).expect("restart");
    assert!(report.unclean_shutdown, "the crash was not seen");
    e.audit().iter().any(|a| {
        a.action == AuditAction::DbConnect as u8 && a.outcome == OUTCOME_ALLOWED && a.detail == hash
    })
}

/// A broker that asks for a connection whose kernel UID is not the session
/// owner's is refused `Unauthorized`. Core audits that refusal under the
/// refused workload's UID, on the owner's session, so an operator sees who
/// tried. ADR 0013 step 3. Decided from canon, 14 December 2026, feature
/// melt-fastenv-separate-accounts. The defeat run is to audit it under the
/// broker's UID in `authorize_db_connection`: this test then fails.
#[test]
fn a_connection_of_another_uid_is_refused_and_audited_under_that_uid() {
    let e = env();
    let (rt, session) = granting(&e, false);
    let other = me() + 1;
    let before = e.audit().len();
    let got = rt.authorize_db_connection(
        BROKER,
        session,
        DbConnect {
            path: PATH,
            destination: "127.0.0.1:6549",
            database: DATABASE,
            role: ROLE,
            scopes: set(&["connect"]),
            client_uid: other,
            connection_id: [78; 16],
        },
        Liveness {
            incarnation_id: [101; 16],
            observed_at: e.now(),
        },
    );
    assert_eq!(got.err(), Some(crate::runtime::Refusal::Unauthorized));
    let seen: Vec<(u32, [u8; 16], u16)> = e.audit()[before..]
        .iter()
        .filter(|a| a.action == AuditAction::DbConnect as u8)
        .map(|a| (a.principal_uid, a.session_id, a.outcome))
        .collect();
    assert_eq!(
        seen,
        vec![(
            other,
            session,
            crate::runtime::refusal_code(&crate::runtime::Refusal::Unauthorized)
        )],
        "the refusal is audited under the refused workload's UID on the owner's session"
    );
}

/// Crash consistency: a grant core answered is in the journal after a crash
/// that loses every byte not fsynced, so group commit never answers before
/// the record is durable.
#[test]
fn an_acknowledged_grant_survives_a_crash_that_loses_unsynced_bytes() {
    assert!(
        grant_then_lose_power(false),
        "the acknowledged grant was lost"
    );
}

/// Defeat run: a broker call that answers before its fsync loses an
/// acknowledged grant in the same crash.
#[test]
fn defeat_run_answering_before_the_fsync_loses_the_grant_in_a_crash() {
    assert!(
        !grant_then_lose_power(true),
        "the grant survived although it was answered before its fsync"
    );
}

/// A failed fsync after a broker call wrote its record stops the runtime:
/// the call is `Unavailable`, the record it wrote is never answered, and
/// nothing more is granted, as the state may hold records that are not
/// durable.
#[test]
fn a_failed_group_fsync_refuses_the_grant_and_stops_the_runtime() {
    let e = env();
    let (rt, session) = granting(&e, false);
    let connect = |id: u8| DbConnect {
        path: PATH,
        destination: "127.0.0.1:6549",
        database: DATABASE,
        role: ROLE,
        scopes: set(&["connect"]),
        client_uid: me(),
        connection_id: [id; 16],
    };
    let live = || Liveness {
        incarnation_id: [101; 16],
        observed_at: e.now(),
    };
    rt.journal_fail_syncs().store(true, Ordering::SeqCst);
    assert_eq!(
        rt.authorize_db_connection(BROKER, session, connect(1), live())
            .err(),
        Some(crate::runtime::Refusal::JournalFault)
    );
    assert_eq!(rt.state().unwrap(), crate::runtime::State::Stopped);
    rt.journal_fail_syncs().store(false, Ordering::SeqCst);
    assert!(
        rt.authorize_db_connection(BROKER, session, connect(2), live())
            .is_err(),
        "a grant after a failed fsync"
    );
}

// ---- one transient reauthorization miss never cuts a valid connection -------

/// What one scripted reauthorization does.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// Asks core.
    Pass,
    /// Answers this, without asking core.
    Miss(Declined),
    /// Waits until the test releases it, at most this long, then asks core.
    Held(Duration),
}

/// Core in the same process, with its reauthorizations scripted: each call
/// takes the next step, and every call past the script asks core.
struct Scripted {
    core: InProcessCore,
    steps: std::sync::Mutex<std::collections::VecDeque<Step>>,
    /// The first grant's window is stretched to this many seconds, so a slow
    /// first reauthorization does not reach the window's end.
    first_window_secs: Option<u64>,
    /// How long the first grant takes, as a slow connection setup does. The
    /// window is counted from before it.
    connect_takes: Duration,
    reauths: AtomicU64,
    /// Set by the test to end a [`Step::Held`] call.
    release: AtomicBool,
    /// Set once a [`Step::Held`] call stopped waiting.
    held_returned: AtomicBool,
}

impl Authority for Scripted {
    fn connect(&self, c: DbConnect<'_>) -> Result<DbGrant, Declined> {
        std::thread::sleep(self.connect_takes);
        let mut g = self.core.connect(c)?;
        if let Some(secs) = self.first_window_secs {
            g.auth.expires_at = g.auth.authorized_at + secs;
        }
        Ok(g)
    }

    fn reauthorize(&self, connection_hash: [u8; 32]) -> Result<ProxyAuthorization, Declined> {
        self.reauths.fetch_add(1, Ordering::SeqCst);
        let step = self.steps.lock().unwrap().pop_front().unwrap_or(Step::Pass);
        match step {
            Step::Pass => self.core.reauthorize(connection_hash),
            Step::Miss(d) => Err(d),
            Step::Held(limit) => {
                let begun = Instant::now();
                while !self.release.load(Ordering::SeqCst) && begun.elapsed() < limit {
                    std::thread::sleep(Duration::from_millis(20));
                }
                self.held_returned.store(true, Ordering::SeqCst);
                self.core.reauthorize(connection_hash)
            }
        }
    }

    fn end(&self, connection_hash: [u8; 32]) {
        self.core.end(connection_hash)
    }
}

/// [`scripted_broker_after`] with a first grant that answers at once.
fn scripted_broker(
    e: &Env,
    steps: &[Step],
    first_window_secs: Option<u64>,
    f: impl FnOnce(PgBroker) -> PgBroker,
) -> (Running, Arc<Scripted>) {
    scripted_broker_after(e, Duration::ZERO, steps, first_window_secs, f)
}

/// A broker in front of the shared Postgres whose reauthorizations follow
/// `steps`, changed by `f` before it runs. Returns the broker and its
/// authority, for the reauthorization count.
fn scripted_broker_after(
    e: &Env,
    connect_takes: Duration,
    steps: &[Step],
    first_window_secs: Option<u64>,
    f: impl FnOnce(PgBroker) -> PgBroker,
) -> (Running, Arc<Scripted>) {
    let rt = e.stocked(me(), &upstream().to_string());
    let session = e.bound(&rt, me());
    let time = Arc::clone(&e.time);
    let authority = Arc::new(Scripted {
        core: InProcessCore {
            rt,
            broker_uid: BROKER,
            session_id: session,
            live: Arc::new(move || Liveness {
                incarnation_id: [101; 16],
                observed_at: time.load(Ordering::SeqCst),
            }),
        },
        steps: std::sync::Mutex::new(steps.iter().copied().collect()),
        first_window_secs,
        connect_takes,
        reauths: AtomicU64::new(0),
        release: AtomicBool::new(false),
        held_returned: AtomicBool::new(false),
    });
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let broker = {
        let _g = tokio_rt.enter();
        let a: Arc<dyn Authority> = authority.clone();
        f(PgBroker::bind(e.broker_cfg(), a).unwrap())
    };
    let socket = broker.socket_path();
    let keys = broker.cancel_keys();
    tokio_rt.spawn(broker.run());
    (
        Running {
            socket,
            keys,
            _rt: tokio_rt,
        },
        authority,
    )
}

/// Holds one connection for `secs` seconds, asking once a second. Returns
/// the first failure, with when it came.
fn hold_for(c: &mut Client, secs: u64) -> Option<(Duration, String)> {
    let begun = Instant::now();
    while begun.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_secs(1));
        if let Err(err) = c.query("select current_user") {
            return Some((begun.elapsed(), err));
        }
    }
    None
}

/// The first window of a run whose scripted answer must reach a connection
/// that is still inside its window. The first poll is half of it after the
/// broker asked, so the other half is what a busy host may delay the setup
/// and the poll by.
const SCRIPTED_WINDOW_SECS: u64 = 30;

/// A held connection whose setup takes `connect_takes`, whose first
/// reauthorization misses with `miss` and whose later ones pass. `f` changes
/// the broker. Returns the held connection's first failure.
fn one_miss_after(
    connect_takes: Duration,
    miss: Declined,
    f: impl FnOnce(PgBroker) -> PgBroker,
) -> Option<(Duration, String)> {
    let e = env();
    let script = [Step::Miss(miss)];
    let window = Some(SCRIPTED_WINDOW_SECS);
    let (b, authority) = scripted_broker_after(&e, connect_takes, &script, window, f);
    let mut c = Client::connect(&b.socket, &startup_params(&[])).unwrap();
    let begun = Instant::now();
    // The miss, the retry that passes, and the next poll: the third call is
    // asked only once the retry was answered.
    loop {
        if let Err(err) = c.query("select current_user") {
            return Some((begun.elapsed(), err));
        }
        if authority.reauths.load(Ordering::SeqCst) >= 3 {
            break;
        }
        assert!(
            begun.elapsed() < Duration::from_secs(120),
            "the connection was not reauthorized after the miss"
        );
        std::thread::sleep(Duration::from_secs(1));
    }
    c.query("select current_user")
        .err()
        .map(|err| (begun.elapsed(), err))
}

/// [`one_miss_after`] a quick setup. With `defeat` the broker closes on the
/// first miss, as before.
fn one_miss(miss: Declined, defeat: bool) -> Option<(Duration, String)> {
    one_miss_after(Duration::ZERO, miss, |b| {
        if defeat {
            b.defeat_close_on_first_miss()
        } else {
            b
        }
    })
}

#[test]
fn a_held_connection_survives_one_unavailable_reauthorization() {
    let failed = one_miss(Declined::Unavailable(CallPhase::Reply), false);
    assert_eq!(failed, None, "one unanswered call cut a valid connection");
}

#[test]
fn a_held_connection_survives_one_stale_liveness_reauthorization() {
    let stale = crate::runtime::Refusal::StaleLiveness.code();
    let failed = one_miss(Declined::Refused(stale), false);
    assert_eq!(failed, None, "one late liveness cut a valid connection");
}

/// Defeat run: with the close on the first miss restored, the same single
/// miss cuts the connection.
#[test]
fn defeat_run_closing_on_the_first_miss_cuts_the_held_connection() {
    let failed = one_miss(Declined::Unavailable(CallPhase::Reply), true);
    assert!(
        failed.is_some(),
        "the held connection survived the defeat run"
    );
}

/// Longer than half the window, so a first poll counted from the relay's
/// start falls past the window's end, with seconds to spare on both sides.
const SLOW_SETUP: Duration = Duration::from_secs(SCRIPTED_WINDOW_SECS / 2 + 3);

/// The first poll is counted from when the broker asked, so a setup that used
/// more than half the window leaves a missed reauthorization time to be
/// retried.
#[test]
fn a_slow_setup_still_leaves_a_missed_first_reauthorization_time_to_retry() {
    let miss = Declined::Unavailable(CallPhase::Reply);
    let failed = one_miss_after(SLOW_SETUP, miss, |b| b);
    assert_eq!(
        failed, None,
        "one miss after a slow setup cut the connection"
    );
}

/// Defeat run: with the first poll counted from the relay's start, the same
/// setup leaves one call, made at the window's end, and its miss cuts.
#[test]
fn defeat_run_a_first_poll_counted_from_the_relay_start_cuts_after_a_slow_setup() {
    let miss = Declined::Unavailable(CallPhase::Reply);
    let failed = one_miss_after(SLOW_SETUP, miss, |b| b.defeat_first_poll_from_relay_start());
    let (_, err) = failed.expect("the held connection survived the defeat run");
    assert!(
        err.contains("no reauthorization within the authorization window"),
        "cut for another reason: {err}"
    );
}

/// The authorization window's expiry: with no reauthorization answered, the
/// held connection works until the 5 s window ends, then is refused by name.
#[test]
fn a_window_with_no_reauthorization_is_refused_by_name_when_it_ends() {
    assert_eq!(STREAM_REAUTH_SECS, 5, "ccsd/docs/testing-design.md");
    let e = env();
    let miss = Step::Miss(Declined::Unavailable(CallPhase::Reply));
    // More misses than the windows of every try hold retries.
    let (b, _) = scripted_broker(&e, &[miss; 1_000], None, |b| b);
    // A busy host can spend the whole window on the handshake, and the first
    // query is then rightly refused, so it takes a connection that answers
    // one. The window is counted from when the broker asked, which is after
    // `opened`, so the time open is never less than the window.
    let mut tries = 0;
    let (opened, mut c) = loop {
        let opened = Instant::now();
        let mut c = Client::connect(&b.socket, &startup_params(&[])).unwrap();
        match c.query("select current_user") {
            Ok(rows) => {
                assert_eq!(rows, vec![ROLE]);
                break (opened, c);
            }
            Err(err) => {
                tries += 1;
                assert!(tries < 5, "no connection answered a query: {err}");
            }
        }
    };
    let (_, err) = hold_for(&mut c, 30).expect("a connection outlived its window");
    let open = opened.elapsed();
    println!("cut {open:?} after it opened: {err}");
    assert!(
        err.contains("access ended: no reauthorization within the authorization window"),
        "the workload got no reason, but {err:?}"
    );
    assert!(
        open >= Duration::from_secs(STREAM_REAUTH_SECS - 1),
        "cut {open:?} after it opened, inside its window"
    );
}

#[test]
fn a_definitive_refusal_closes_at_once_with_an_error_response_not_a_reset() {
    let e = env();
    let denied = crate::runtime::Refusal::Denied.code();
    let script = [Step::Miss(Declined::Refused(denied))];
    let (b, authority) = scripted_broker(&e, &script, Some(SCRIPTED_WINDOW_SECS), |b| b);
    let opened = Instant::now();
    let mut c = Client::connect(&b.socket, &startup_params(&[])).unwrap();
    assert_eq!(c.query("select current_user").unwrap(), vec![ROLE]);
    // Ask every 100 ms, so a query is in flight around the refusal.
    let begun = Instant::now();
    let err = loop {
        std::thread::sleep(Duration::from_millis(100));
        if let Err(err) = c.query("select current_user") {
            break err;
        }
        assert!(
            begun.elapsed() < Duration::from_secs(60),
            "the refused connection stayed open"
        );
    };
    // At once: on the first answer, with no retry, and not held until the
    // window ends.
    assert_eq!(authority.reauths.load(Ordering::SeqCst), 1, "asked again");
    assert!(
        opened.elapsed() < Duration::from_secs(SCRIPTED_WINDOW_SECS),
        "closed late"
    );
    assert!(
        err.contains("core refused the reauthorization")
            && err.contains(&format!("refusal {denied}")),
        "the workload got no reason, but {err:?}"
    );
}

/// A held connection asks a query while a reauthorization is in flight,
/// held by core until the query is answered or for 10 s. Returns whether the
/// call had returned before the query was answered.
fn query_waited_for_the_reauthorization(defeat: bool) -> Result<bool, String> {
    let e = env();
    // The poll is half the window: 15 s in, with the held call inside it.
    e.window_secs.set(30);
    let script = [Step::Held(Duration::from_secs(10))];
    let (b, authority) = scripted_broker(&e, &script, None, |b| {
        if defeat {
            b.defeat_reauthorize_inline()
        } else {
            b
        }
    });
    let mut c = Client::connect(&b.socket, &startup_params(&[])).unwrap();
    assert_eq!(c.query("select current_user").unwrap(), vec![ROLE]);
    let begun = Instant::now();
    while authority.reauths.load(Ordering::SeqCst) == 0 {
        assert!(
            begun.elapsed() < Duration::from_secs(60),
            "no reauthorization"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(500));
    c.query("select current_user")?;
    let waited = authority.held_returned.load(Ordering::SeqCst);
    authority.release.store(true, Ordering::SeqCst);
    Ok(waited)
}

#[test]
fn a_query_is_answered_while_a_reauthorization_is_in_flight() {
    let waited = query_waited_for_the_reauthorization(false).expect("the query");
    assert!(!waited, "the query waited for the reauthorization");
}

/// Defeat run: with the reauthorization awaited inside the relay, as before,
/// the query sits unread until the call returns.
#[test]
fn defeat_run_a_reauthorization_awaited_in_the_relay_stalls_the_query() {
    let waited = query_waited_for_the_reauthorization(true).expect("the query");
    assert!(
        waited,
        "the query was answered while the call was held during the defeat run"
    );
}

/// Core keeps a database connection's record through a `StaleLiveness`
/// refusal inside its window, so the broker's retry passes. A stale refusal
/// past the window, and a definitive refusal, still end it.
#[test]
fn a_stale_reauthorization_inside_the_window_keeps_the_connection_for_a_retry() {
    use crate::runtime::Refusal;
    let e = env();
    let (rt, session) = granting(&e, false);
    let connect = |id: u8| DbConnect {
        path: PATH,
        destination: "127.0.0.1:6549",
        database: DATABASE,
        role: ROLE,
        scopes: set(&["connect"]),
        client_uid: me(),
        connection_id: [id; 16],
    };
    let live = |late: u64| Liveness {
        incarnation_id: [101; 16],
        observed_at: e.now() - late,
    };
    let unknown = Err(Refusal::Proxy(crate::runtime::ProxyFault::UnknownRequest));

    // Stale inside the window: kept, and the retry passes.
    let c = connect(1);
    let hash = db_connect_hash(&c);
    let grant = rt
        .authorize_db_connection(BROKER, session, c, live(0))
        .unwrap();
    e.time.fetch_add(2, Ordering::SeqCst);
    assert!(e.now() < grant.auth.expires_at);
    assert_eq!(
        rt.reauthorize_db_connection(BROKER, session, hash, live(6)),
        Err(Refusal::StaleLiveness)
    );
    let again = rt
        .reauthorize_db_connection(BROKER, session, hash, live(0))
        .expect("the retry inside the window");
    assert!(again.expires_at > grant.auth.expires_at);

    // Stale past the window: removed.
    e.time.store(again.expires_at, Ordering::SeqCst);
    assert_eq!(
        rt.reauthorize_db_connection(BROKER, session, hash, live(6)),
        Err(Refusal::StaleLiveness)
    );
    assert_eq!(
        rt.reauthorize_db_connection(BROKER, session, hash, live(0)),
        unknown
    );

    // A definitive refusal inside the window: removed.
    let c = connect(2);
    let hash = db_connect_hash(&c);
    rt.authorize_db_connection(BROKER, session, c, live(0))
        .unwrap();
    rt.deny(RESPONDER, Scope::Session(session)).unwrap();
    assert_eq!(
        rt.reauthorize_db_connection(BROKER, session, hash, live(0)),
        Err(Refusal::Denied)
    );
    assert_eq!(
        rt.reauthorize_db_connection(BROKER, session, hash, live(0)),
        unknown
    );
}

/// An idle open database connection writes no record for an unchanged
/// grant (ADR 0010), and a refusal still writes its own.
#[test]
fn an_idle_open_database_connection_journals_no_reauthorization() {
    use crate::runtime::Refusal;
    let e = env();
    let (rt, session) = granting(&e, false);
    let c = DbConnect {
        path: PATH,
        destination: "127.0.0.1:6549",
        database: DATABASE,
        role: ROLE,
        scopes: set(&["connect"]),
        client_uid: me(),
        connection_id: [5; 16],
    };
    let hash = db_connect_hash(&c);
    let live = || Liveness {
        incarnation_id: [101; 16],
        observed_at: e.now(),
    };
    rt.authorize_db_connection(BROKER, session, c, live())
        .unwrap();
    let count = |want_reauth: bool| -> usize {
        let mut n = 0;
        crate::journal::replay_readonly(&e.dir.path().join("journal.log"), |_, a| {
            if let Some(a) = a {
                let r = crate::audit::AuditRecord::decode(&a.bytes).unwrap();
                let reauth = r.action == AuditAction::ProxyReauth as u8;
                n += usize::from(reauth == want_reauth);
            }
            Ok(())
        })
        .unwrap();
        n
    };
    let total = || count(true) + count(false);
    let before = total();
    for _ in 0..29 {
        e.time.fetch_add(2, Ordering::SeqCst);
        rt.reauthorize_db_connection(BROKER, session, hash, live())
            .expect("the unchanged grant is granted again");
    }
    assert_eq!(count(true), 0, "no reauthorization record in 58 s");
    assert_eq!(total(), before, "nothing was journaled while idle");
    rt.deny(RESPONDER, Scope::Session(session)).unwrap();
    assert_eq!(
        rt.reauthorize_db_connection(BROKER, session, hash, live()),
        Err(Refusal::Denied)
    );
    assert_eq!(
        count(true),
        1,
        "the refusal ending the connection is recorded"
    );
}

// ---- core's phase times of a slow reauthorization ---------------------------

/// A reauthorization whose fsync takes `sync_ms`: its phase times and the
/// log line the daemon writes for it.
fn timed_reauth_with_slow_sync(
    sync_ms: u64,
    defeat_stamps: bool,
) -> (crate::runtime::ReauthPhases, Option<String>) {
    let e = env();
    let (rt, session) = granting_with(&e, |cfg| {
        cfg.defeat_phase_stamps = defeat_stamps;
        // The sync is the sync of a record: an unchanged grant writes none, so
        // the per-recheck record is restored to give the sync something to do.
        cfg.defeat_unchanged_reauth_record = true;
    });
    let c = DbConnect {
        path: PATH,
        destination: "127.0.0.1:6549",
        database: DATABASE,
        role: ROLE,
        scopes: set(&["connect"]),
        client_uid: me(),
        connection_id: [9; 16],
    };
    let hash = db_connect_hash(&c);
    let live = Liveness {
        incarnation_id: [101; 16],
        observed_at: e.now(),
    };
    rt.authorize_db_connection(BROKER, session, c, live.clone())
        .expect("the grant");
    rt.journal_sync_delay().store(sync_ms, Ordering::SeqCst);
    let started = std::time::Instant::now();
    let (out, phases) = rt.reauthorize_db_connection_timed(BROKER, session, hash, live);
    out.expect("the reauthorization");
    let line = crate::daemon::slow_reauth_line(
        &hash,
        started.elapsed(),
        Duration::from_millis(3),
        &phases,
        &Ok::<(), crate::runtime::Refusal>(()),
    );
    (phases, line)
}

/// A reauthorization whose disk sync blocks 2 s logs a phase line with a sync
/// time of at least 2000 ms and a small lock wait, and the line carries the
/// hash prefix the broker logs, so the two join.
#[test]
fn a_slow_disk_sync_is_named_in_the_phase_line_of_a_reauthorization() {
    // A busy host can hold any one call off the CPU while its lock wait is
    // timed, so it takes the first of a few calls whose lock wait is small.
    let (phases, line) = (0..5)
        .map(|_| timed_reauth_with_slow_sync(2_000, false))
        .find(|(phases, _)| phases.lock_wait < Duration::from_millis(500))
        .expect("every call waited for the state lock");
    assert!(phases.sync >= Duration::from_millis(2_000), "{phases:?}");
    assert!(phases.lock_wait < Duration::from_millis(500), "{phases:?}");
    let line = line.expect("a call over a second logs a line");
    let sync_ms: u64 = line
        .split("sync_ms=")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .expect("a sync_ms field");
    let lock_ms: u64 = line
        .split("lock_ms=")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .expect("a lock_ms field");
    assert!(sync_ms >= 2_000, "{line}");
    assert!(lock_ms < 500, "{line}");
    let c = DbConnect {
        path: PATH,
        destination: "127.0.0.1:6549",
        database: DATABASE,
        role: ROLE,
        scopes: set(&["connect"]),
        client_uid: me(),
        connection_id: [9; 16],
    };
    assert!(
        line.contains(&format!(
            "hash={}",
            crate::pg_broker::short(&db_connect_hash(&c))
        )),
        "{line}"
    );
    assert!(line.contains("queue_ms=3"), "{line}");
}

/// A quick call logs nothing. A busy host can hold any one call past the
/// threshold, and that call is rightly logged, so calls are made until one is
/// quick. Every line logged on the way must be of a slow call.
#[test]
fn a_quick_reauthorization_logs_no_phase_line() {
    for _ in 0..10 {
        let Some(line) = timed_reauth_with_slow_sync(0, false).1 else {
            return;
        };
        let total_ms: u128 = line
            .split("total_ms=")
            .nth(1)
            .and_then(|r| r.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .expect("a total_ms field");
        assert!(total_ms >= crate::daemon::SLOW_REAUTH.as_millis(), "{line}");
    }
    panic!("every call took over a second");
}

/// Defeat run: with the phase stamps dropped, the 2 s sync is not in the
/// line, so the test above fails on it.
#[test]
fn defeat_run_without_phase_stamps_the_sync_time_is_missing() {
    let (phases, line) = timed_reauth_with_slow_sync(2_000, true);
    assert!(phases.sync < Duration::from_millis(2_000), "{phases:?}");
    let line = line.expect("the call itself took over a second");
    assert!(line.contains("sync_ms=0"), "{line}");
}

/// ADR 0010: core's journal fault clears when the journal writes again, so the
/// broker retries it inside the window.
#[test]
fn a_journal_fault_is_a_transient_reauthorization_miss() {
    let code = crate::runtime::Refusal::JournalFault.code();
    assert!(transient(Declined::Refused(code)));
}

#[test]
fn authorize_db_connection_owes_the_record_of_a_replaced_seal_service() {
    let e = env();
    let (rt, session) = granting(&e, false);
    let c = DbConnect {
        path: PATH,
        destination: "127.0.0.1:6549",
        database: DATABASE,
        role: ROLE,
        scopes: set(&["connect"]),
        client_uid: me(),
        connection_id: [1; 16],
    };
    let live = Liveness {
        incarnation_id: [101; 16],
        observed_at: e.now(),
    };
    // The use-intent is written, and the refusal's record is not.
    crate::runtime::seal_refusal_fault::owes_its_refusal(&rt, BROKER, 1, || {
        rt.authorize_db_connection(BROKER, session, c, live).err()
    });
}

// ---- a new connection's late answer is asked again, nothing else is ------

/// An authority whose connect answers are scripted. Past the script it
/// repeats the last answer. It records each call's connection ID.
struct ConnectScript {
    answers: Vec<Declined>,
    /// How long each call takes.
    takes: Duration,
    asked: std::sync::Mutex<Vec<[u8; 16]>>,
}

impl Authority for ConnectScript {
    fn connect(&self, c: DbConnect<'_>) -> Result<DbGrant, Declined> {
        std::thread::sleep(self.takes);
        let mut asked = self.asked.lock().unwrap();
        asked.push(c.connection_id);
        Err(self.answers[(asked.len() - 1).min(self.answers.len() - 1)])
    }

    fn reauthorize(&self, _: [u8; 32]) -> Result<ProxyAuthorization, Declined> {
        unreachable!("nothing was granted")
    }

    fn end(&self, _: [u8; 32]) {
        unreachable!("nothing was granted")
    }
}

/// What the workload is told, and the calls core got, when core answers a
/// new connection with `answers`.
fn refused_after(answers: &[Declined]) -> (String, Vec<[u8; 16]>) {
    refused_within(Duration::from_secs(30), Duration::ZERO, answers)
}

/// [`refused_after`] with this handshake timeout, each call taking `takes`.
fn refused_within(
    handshake: Duration,
    takes: Duration,
    answers: &[Declined],
) -> (String, Vec<[u8; 16]>) {
    let e = env();
    let authority = Arc::new(ConnectScript {
        answers: answers.to_vec(),
        takes,
        asked: std::sync::Mutex::new(Vec::new()),
    });
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let broker = {
        let _g = tokio_rt.enter();
        let a: Arc<dyn Authority> = authority.clone();
        let mut cfg = e.broker_cfg();
        cfg.handshake_timeout = handshake;
        PgBroker::bind(cfg, a).unwrap()
    };
    let socket = broker.socket_path();
    tokio_rt.spawn(broker.run());
    let err = match Client::connect(&socket, &startup_params(&[])) {
        Ok(_) => panic!("a connection core never granted"),
        Err(e) => e,
    };
    let asked = authority.asked.lock().unwrap().clone();
    (err, asked)
}

#[test]
fn a_late_new_connection_is_refused_by_name_after_a_bounded_number_of_tries() {
    let stale = crate::runtime::Refusal::StaleLiveness.code();
    let (err, asked) = refused_after(&[Declined::Refused(stale)]);
    assert!(err.contains(&format!("(refusal {stale})")), "{err}");
    assert_eq!(asked.len(), 1 + CONNECT_LATE_RETRIES as usize);
    let distinct: std::collections::BTreeSet<_> = asked.iter().collect();
    assert_eq!(distinct.len(), asked.len(), "each try is a new connection");
}

#[test]
fn a_refusal_that_follows_a_late_answer_is_final() {
    use crate::runtime::Refusal;
    let stale = Declined::Refused(Refusal::StaleLiveness.code());
    for why in [
        Refusal::Denied,
        Refusal::Expired,
        Refusal::StaleEpoch,
        Refusal::UnknownSession,
        Refusal::Unavailable,
    ] {
        let code = why.code();
        let (err, asked) = refused_after(&[stale, Declined::Refused(code)]);
        assert!(err.contains(&format!("(refusal {code})")), "{why:?}: {err}");
        assert_eq!(asked.len(), 2, "{why:?} was asked again");
    }
}

#[test]
fn only_a_late_answer_is_asked_again() {
    use crate::runtime::Refusal;
    for why in [
        Declined::Refused(Refusal::Denied.code()),
        Declined::Refused(Refusal::Expired.code()),
        Declined::Unavailable(CallPhase::Reply),
    ] {
        assert_eq!(refused_after(&[why]).1.len(), 1, "{why:?}");
    }
}

#[test]
fn no_new_try_starts_once_the_handshake_deadline_is_reached() {
    let stale = crate::runtime::Refusal::StaleLiveness.code();
    // The call takes 1.9 s of a 2 s handshake, so the next try, 250 ms after
    // its answer, would start past the deadline.
    let (err, asked) = refused_within(
        Duration::from_secs(2),
        Duration::from_millis(1_900),
        &[Declined::Refused(stale)],
    );
    assert!(err.contains(&format!("(refusal {stale})")), "{err}");
    assert_eq!(asked.len(), 1);
}
