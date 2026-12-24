//! The Postgres broker as its own process (ADR 0008 broker role, ADR 0013).
//!
//! Core runs in this test process: a [`Runtime`] behind the real daemon on a
//! real Unix socket, with the system clock. The broker is the real
//! `ccsd-pg-broker` binary, started as a child process. It asks core for every
//! workload connection over core's socket (wire types 61 to 64). The upstream
//! is a real Postgres from melt testpg with `scram-sha-256` authentication.
//!
//! What the UIDs are. Without a second account, and with no sudo, user
//! namespaces or `newuidmap` on the development host, the broker process runs
//! as this test's own UID. The tests then change which UID core is configured
//! to trust as the broker, and every decision core makes is taken from the
//! socket's kernel peer UID (`SO_PEERCRED`). So the refusal of a wrong UID is
//! a refusal of a real kernel UID, but not one of a second account.
//!
//! `CCSD_PG_BROKER_WRAP` (a command prefix, split on whitespace) and
//! `CCSD_PG_BROKER_UID` run the same tests with the broker under another real
//! UID, for example through `docker run --user`. The prefix must expose this
//! test's directories and loopback network at the same paths. The run of
//! 6 November 2026 on the development host, by hand:
//!
//! ```text
//! X=$HOME/tmp/ccsd-xuid; mkdir -p $X; chmod 0711 $X
//! BIN=$CARGO_TARGET_DIR/debug
//! CCSD_PG_BROKER_WRAP="docker run --rm --network host --user 4242:4242 \
//!   -v $BIN:$BIN:ro -v $X:$X monorepo-ci:latest" CCSD_PG_BROKER_UID=4242 \
//!   TMPDIR=$X cargo test -p ccsd-core --test pg_broker_process -- --test-threads=1
//! ```
//!
//! All three tests passed with core and the workload as UID 1003 and the
//! broker as UID 4242 (no user namespace remapping, so 4242 is the host
//! kernel UID core read). The core and the workload were still one UID.
//!
//! - `the_broker_process_holds_the_password_and_core_authorizes_it_over_the_socket`
//! - `a_broker_under_the_wrong_uid_is_refused_and_gets_no_password`
//! - `defeat_run_a_non_broker_uid_is_handed_the_password_when_core_trusts_any_peer`:
//!   the defeat run. Core is built to let any peer act as the Postgres
//!   broker. The same requests then carry the password to a non-broker UID,
//!   which the refusal test would catch.
//!
//! The forced lock wait (feature `ccsd-broker-refusals-after-lock-wait`):
//! core's state lock is held for 10 s while the broker is in use.
//!
//! - `after_a_ten_second_lock_wait_the_same_broker_serves_again_within_the_bound`:
//!   a connection asked during the wait is served, not refused, and so is one
//!   asked after it. Both have answered within [`SERVED_AGAIN`] of the wait's
//!   end, through the same broker process on the same session. The held connection is cut at
//!   its window's end, and a denial after the wait still refuses by name.
//! - `defeat_run_without_the_connect_retry_a_connection_asked_during_the_wait_is_refused`

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED};
use ccsd_core::daemon::{Config as DaemonConfig, Daemon, LogSink};
use ccsd_core::latch::Scope;
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{Config as RuntimeConfig, Evidence, Refusal, Runtime, SessionIds};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use fallible_iterator::FallibleIterator;
use postgres_protocol::message::backend::Message as PgMessage;
use postgres_protocol::message::frontend;
use zeroize::Zeroizing;

const STORE: [u8; 16] = [9; 16];
const ADMIN: u32 = 2;
const PROVIDER: &str = "pg-app";
const PATH: &str = "/app/db";
const ROLE: &str = "app";
const DATABASE: &str = "appdb";
const SCOPE: &str = "connect";
const INCARNATION: [u8; 16] = [101; 16];
/// The name of the endpoint socket only. No TCP port is opened, and never 5432.
const SOCKET_NUMBER: u16 = 6544;

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// How the broker process is started, and the UID it runs as.
fn broker_launch() -> (Vec<String>, u32) {
    let wrap: Vec<String> = std::env::var("CCSD_PG_BROKER_WRAP")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if wrap.is_empty() {
        return (wrap, me());
    }
    let uid = std::env::var("CCSD_PG_BROKER_UID")
        .expect("CCSD_PG_BROKER_WRAP needs CCSD_PG_BROKER_UID")
        .parse()
        .expect("CCSD_PG_BROKER_UID is a UID");
    (wrap, uid)
}

/// A UID that is neither this process nor the broker process.
fn other_uid(broker: u32) -> u32 {
    (1..)
        .map(|d| broker.wrapping_add(d))
        .find(|u| *u != me() && *u != broker && *u != 0)
        .unwrap()
}

struct Pg {
    pg: melt_runtime::testpg::TestPg,
    password: String,
}

fn pg() -> &'static Pg {
    static PG: OnceLock<Pg> = OnceLock::new();
    PG.get_or_init(|| {
        let pg = melt_runtime::testpg::start();
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).unwrap();
        let password = format!(
            "ccsd-pg-process-secret-{}",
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

fn upstream() -> String {
    let p = pg();
    format!("{}:{}", p.pg.host, p.pg.port)
}

/// Core in this process, with one bound session of this test's UID.
struct Core {
    dir: tempfile::TempDir,
    _sock_dir: tempfile::TempDir,
    endpoint_dir: tempfile::TempDir,
    socket: PathBuf,
    rt: Arc<Runtime>,
    session: [u8; 16],
    logs: Arc<Mutex<Vec<String>>>,
    _tokio: tokio::runtime::Runtime,
}

/// Starts core trusting `configured_broker` as the Postgres broker UID.
fn core(configured_broker: u32, defeat: bool) -> Core {
    // These tests time the 5 s window and its 2.5 s poll that predate the push
    // (ADR 0013 step 5): the grant is the backstop interval by default.
    core_with_window(
        configured_broker,
        defeat,
        ccsd_core::runtime::STREAM_REAUTH_SECS,
    )
}

fn core_with_window(configured_broker: u32, defeat: bool, window_secs: u64) -> Core {
    let owner = me();
    let (_, broker_uid) = broker_launch();
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = RuntimeConfig::new(dir.path(), STORE);
    cfg.admins = BTreeSet::from([ADMIN]);
    cfg.responders = BTreeSet::from([ADMIN]);
    cfg.brokers = [(configured_broker, PROVIDER.to_string())]
        .into_iter()
        .collect();
    cfg.pg_providers = BTreeSet::from([PROVIDER.to_string()]);
    cfg.db_window_secs = window_secs;
    cfg.defeat_db_broker_uid = defeat;
    let rt = Runtime::bootstrap(cfg).unwrap();

    let rule = Rule {
        id: "app-db".into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([Action::Authorize]),
            uids: BTreeSet::from([owner]),
            paths: BTreeSet::from(["/app/**".to_string()]),
            tiers: BTreeSet::from([1]),
        },
        constraints: Constraints {
            max_local_lifetime_secs: Some(60),
            scopes: Some(BTreeSet::from([SCOPE.to_string()])),
            destinations: Some(BTreeSet::from([upstream()])),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    };
    let policy = Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![rule],
        sources: Default::default(),
    };
    rt.apply_policy(ADMIN, &policy.encode()).unwrap();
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
    let ids = SessionIds {
        service_id: [1; 16],
        incarnation_id: INCARNATION,
        nonce: [51; 16],
        digest: [8; 32],
        job_deadline: None,
    };
    let request = ccsd_core::policy::Request {
        action: Action::Authorize,
        uid: owner,
        path: PATH.into(),
        tier: 1,
        assurance: 0,
        local_lifetime_secs: 60,
        upstream_lifetime_secs: None,
        scopes: BTreeSet::from([SCOPE.to_string()]),
        destination: Some(upstream()),
        delivery_mode: DeliveryMode::CcsdProxy,
    };
    let session = rt.prepare_session(owner, ids, request).unwrap();
    rt.bind_session(
        owner,
        session,
        Evidence {
            incarnation_id: INCARNATION,
            nonce: [51; 16],
            service_id: [1; 16],
            digest: [8; 32],
            observed_at: now(),
        },
    )
    .unwrap();
    let rt = Arc::new(rt);

    let sock_dir = tempfile::tempdir().unwrap();
    let endpoint_dir = tempfile::tempdir().unwrap();
    let socket = sock_dir.path().join("core.sock");
    let logs = Arc::new(Mutex::new(Vec::new()));
    let sink_logs = Arc::clone(&logs);
    let sink: LogSink = Arc::new(move |line| sink_logs.lock().unwrap().push(line.to_string()));
    let tokio_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    {
        let _g = tokio_rt.enter();
        let daemon = Daemon::bind(DaemonConfig {
            socket_path: socket.clone(),
            allowed_uids: BTreeSet::from([owner, broker_uid]),
            frame_deadline: Duration::from_secs(5),
        })
        .unwrap()
        .with_runtime(Arc::clone(&rt))
        .with_log_sink(sink);
        tokio_rt.spawn(daemon.run());
    }
    if broker_uid != owner {
        // Another account must reach core's socket and create its endpoint.
        // The daemon still decides by the peer's kernel UID.
        let open =
            |p: &Path, mode| std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode));
        open(sock_dir.path(), 0o711).unwrap();
        open(&socket, 0o777).unwrap();
        open(endpoint_dir.path(), 0o777).unwrap();
    }
    Core {
        dir,
        _sock_dir: sock_dir,
        endpoint_dir,
        socket,
        rt,
        session,
        logs,
        _tokio: tokio_rt,
    }
}

impl Core {
    fn audit(&self) -> Vec<AuditRecord> {
        let mut out = Vec::new();
        ccsd_core::journal::replay_readonly(&self.dir.path().join("journal.log"), |_, a| {
            if let Some(sa) = a {
                out.push(AuditRecord::decode(&sa.bytes).unwrap());
            }
            Ok(())
        })
        .unwrap();
        out
    }

    fn allowed(&self, action: AuditAction) -> Vec<AuditRecord> {
        self.audit()
            .into_iter()
            .filter(|r| r.action == action as u8 && r.outcome == OUTCOME_ALLOWED)
            .collect()
    }

    fn endpoint(&self) -> PathBuf {
        self.endpoint_dir
            .path()
            .join(format!(".s.PGSQL.{SOCKET_NUMBER}"))
    }

    /// One request frame from this test process, whose UID is the peer core sees.
    fn call(&self, message: Message) -> (Message, Vec<u8>) {
        let mut s = UnixStream::connect(&self.socket).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id: [7; 16],
                message,
            },
        )
        .unwrap();
        let reply = read_frame(&mut s).unwrap();
        let bytes = reply.encode();
        (reply.message, bytes)
    }

    /// The test process asks core for the password directly, as a broker would.
    fn ask_directly(&self) -> (Message, Vec<u8>) {
        let mut connection_id = [0u8; 16];
        getrandom::fill(&mut connection_id).unwrap();
        self.call(Message::AuthorizeDbConnection {
            session_id: self.session,
            path: PATH.into(),
            destination: upstream(),
            database: DATABASE.into(),
            role: ROLE.into(),
            scopes: vec![SCOPE.into()],
            client_uid: me(),
            connection_id,
            incarnation_id: INCARNATION,
            observed_at: now(),
        })
    }

    fn logs_hold(&self, needle: &[u8]) -> bool {
        self.logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| contains(l.as_bytes(), needle))
    }
}

/// The running `ccsd-pg-broker` process.
struct Broker {
    child: Child,
    stderr: Arc<Mutex<String>>,
}

impl Broker {
    fn start(core: &Core) -> Broker {
        Broker::start_with(core, &[])
    }

    fn start_with(core: &Core, extra: &[&str]) -> Broker {
        let (wrap, uid) = broker_launch();
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let bin = &*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
            .unwrap()
            .leak();
        let mut cmd = match wrap.split_first() {
            Some((first, rest)) => {
                let mut c = Command::new(first);
                c.args(rest).arg(bin);
                c
            }
            None => Command::new(bin),
        };
        cmd.args(["--core-socket"])
            .arg(&core.socket)
            .args(["--broker-uid", &uid.to_string()])
            .args(["--session-id", &hex(&core.session)])
            .args(["--incarnation-id", &hex(&INCARNATION)])
            .arg("--socket-dir")
            .arg(core.endpoint_dir.path())
            .args(["--socket-number", &SOCKET_NUMBER.to_string()])
            .args(["--upstream", &upstream()])
            .args(["--path", PATH, "--database", DATABASE, "--role", ROLE])
            .args(["--scope", SCOPE])
            .args(extra)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("start ccsd-pg-broker");
        let stderr = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if line.contains("listening on") {
                    let _ = tx.send(());
                }
                sink.lock().unwrap().push_str(&line);
                line.clear();
            }
        });
        if rx.recv_timeout(Duration::from_secs(300)).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the broker did not start: {}", stderr.lock().unwrap());
        }
        Broker { child, stderr }
    }

    /// Stops the broker with SIGTERM, the pid this test started.
    fn stop(mut self) -> String {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = self.child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.wait();
        let out = self.stderr.lock().unwrap().clone();
        out
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// ---- a minimal workload client, with no password anywhere ------------------

struct Client {
    s: UnixStream,
    buf: BytesMut,
}

impl Client {
    fn connect(socket: &Path) -> Result<Client, String> {
        let s = UnixStream::connect(socket).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        let mut c = Client {
            s,
            buf: BytesMut::new(),
        };
        let mut out = BytesMut::new();
        frontend::startup_message([("user", ROLE), ("database", DATABASE)], &mut out).unwrap();
        c.s.write_all(&out).map_err(|e| e.to_string())?;
        loop {
            match c.next()? {
                PgMessage::AuthenticationOk => {}
                PgMessage::AuthenticationCleartextPassword
                | PgMessage::AuthenticationMd5Password(_)
                | PgMessage::AuthenticationSasl(_) => {
                    return Err("the endpoint asked the workload for a password".into())
                }
                PgMessage::ErrorResponse(b) => return Err(error_text(&b)),
                PgMessage::ReadyForQuery(_) => return Ok(c),
                _ => {}
            }
        }
    }

    fn next(&mut self) -> Result<PgMessage, String> {
        loop {
            if let Some(m) = PgMessage::parse(&mut self.buf).map_err(|e| e.to_string())? {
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

    fn query(&mut self, sql: &str) -> Result<Vec<String>, String> {
        let mut out = BytesMut::new();
        frontend::query(sql, &mut out).unwrap();
        self.s.write_all(&out).map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        loop {
            match self.next()? {
                PgMessage::DataRow(r) => {
                    let ranges: Vec<_> = r.ranges().collect().unwrap();
                    let v = ranges[0]
                        .clone()
                        .map(|rg| String::from_utf8_lossy(&r.buffer()[rg]).into_owned())
                        .unwrap_or_default();
                    rows.push(v);
                }
                PgMessage::ErrorResponse(b) => return Err(error_text(&b)),
                PgMessage::ReadyForQuery(_) => return Ok(rows),
                _ => {}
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
    Client::connect(socket)?.query("select current_user")
}

// ---- tests ------------------------------------------------------------------

/// ADR 0013 step 5, with the real `ccsd-pg-broker` process and core's daemon:
/// a revoke reaches the broker by push, so an open connection closes well
/// before the next backstop reauthorization. The grant here is 60 s and the
/// poll 30 s after the connection opened, and the revoke comes right after
/// it opened, so only the push can close it inside 15 s, on a busy host too.
#[test]
fn a_revoke_reaches_the_broker_process_by_push_before_its_backstop_poll() {
    let (_, broker_uid) = broker_launch();
    let core = core_with_window(broker_uid, false, 60);
    let _broker = Broker::start(&core);
    let mut c = Client::connect(&core.endpoint()).expect("connect through the broker");
    assert_eq!(
        c.query("select current_user").unwrap(),
        vec![ROLE.to_string()]
    );
    let opened = Instant::now();
    core.rt
        .deny(ADMIN, Scope::Session(core.session))
        .expect("deny the session");
    let err = loop {
        match c.query("select 1") {
            Err(err) => break err,
            Ok(_) => std::thread::sleep(Duration::from_millis(50)),
        }
        assert!(
            opened.elapsed() < Duration::from_secs(60),
            "the revoked connection stayed open"
        );
    };
    let took = opened.elapsed();
    println!("closed {took:?} after it opened, revoke right after: {err}");
    assert!(
        took < Duration::from_secs(15),
        "closed {took:?} after the revoke: the backstop poll cut it, not the push"
    );
    assert!(err.contains("core revoked the connection"), "{err}");
}

#[test]
fn the_broker_process_holds_the_password_and_core_authorizes_it_over_the_socket() {
    let (_, broker_uid) = broker_launch();
    let core = core(broker_uid, false);
    let broker = Broker::start(&core);
    let pw = pg().password.as_bytes();

    // The broker process got the password from nowhere but core's reply.
    let pid = broker.child.id();
    let argv = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
    assert!(!contains(&argv, pw), "password in the broker's argv");
    assert!(
        !contains(&environ, pw),
        "password in the broker's environment"
    );

    // A workload of the session's UID connects with no password and runs a
    // query as the role: the broker authenticated upstream with SCRAM, so it
    // held the password, and core handed it over the socket.
    let mut c = Client::connect(&core.endpoint()).expect("connect through the broker");
    assert_eq!(
        c.query("select current_user").unwrap(),
        vec![ROLE.to_string()]
    );

    // Core journaled the connection for the broker's kernel UID.
    let connects = core.allowed(AuditAction::DbConnect);
    assert_eq!(connects.len(), 1, "one authorized connection");
    assert_eq!(
        connects[0].principal_uid, broker_uid,
        "the broker is the peer UID"
    );
    assert_ne!(connects[0].detail, [0; 32], "the descriptor hash is bound");
    let hash = connects[0].detail;

    // Hold the connection past a whole 5 s grant window. The broker cuts a
    // connection at the end of its window unless core granted it again, so a
    // query that still works proves the broker reauthorized over the wire.
    // Core grants an unchanged grant again with no journal record (ADR 0010,
    // "What a journal record is for"), so the journal holds none.
    std::thread::sleep(Duration::from_millis(6_500));
    assert_eq!(c.query("select 1").unwrap(), vec!["1".to_string()]);
    let reauths = core.allowed(AuditAction::ProxyReauth);
    assert!(
        reauths.is_empty(),
        "an unchanged grant journaled {} reauthorization records",
        reauths.len()
    );

    // Closing the workload ends the connection in core: a later
    // reauthorization of the same hash is refused.
    drop(c);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (reply, _) = core.call(Message::ReauthorizeDbConnection {
            session_id: core.session,
            connection_hash: hash,
            incarnation_id: INCARNATION,
            observed_at: now(),
        });
        if matches!(reply, Message::RuntimeRefused { .. }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the connection never ended in core"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    let stderr = broker.stop();
    assert!(
        !contains(stderr.as_bytes(), pw),
        "password in the broker's output"
    );
    assert!(!core.logs_hold(pw), "password in core's log");
    assert!(!core.endpoint().exists(), "the broker removed its endpoint");
    assert!(core.rt.verify_audit().is_ok());
}

/// What a peer whose UID is not the configured broker gets, with or without
/// the defeat. Returns the direct reply, its bytes, and the workload's result
/// through a broker process of the wrong UID.
fn wrong_uid_run(defeat: bool) -> (Core, Message, Vec<u8>, Result<Vec<String>, String>) {
    let (_, broker_uid) = broker_launch();
    // Core trusts a third UID: neither this process nor the broker process.
    let core = core(other_uid(broker_uid), defeat);
    let (direct, bytes) = core.ask_directly();
    let broker = Broker::start(&core);
    let through_broker = connect_and_ask(&core.endpoint());
    broker.stop();
    (core, direct, bytes, through_broker)
}

#[test]
fn a_broker_under_the_wrong_uid_is_refused_and_gets_no_password() {
    let pw = pg().password.as_bytes();
    let (core, direct, bytes, through_broker) = wrong_uid_run(false);
    let unauthorized = Refusal::Unauthorized.code();

    // This process asked core directly: refused, and no byte of the reply is
    // the password.
    match direct {
        Message::RuntimeRefused { code, .. } => assert_eq!(code, unauthorized),
        other => panic!("a non-broker UID got {other:?}"),
    }
    assert!(!contains(&bytes, pw), "password in a refusal");

    // The broker process of the wrong UID is refused for its workload too.
    let err = through_broker.expect_err("a wrong-UID broker connected its workload");
    assert!(
        err.contains(&format!("not authorized (refusal {unauthorized})")),
        "refusal named: {err}"
    );
    assert!(core.allowed(AuditAction::DbConnect).is_empty());
    assert!(!core.logs_hold(pw), "password in core's log");
}

#[test]
fn defeat_run_a_non_broker_uid_is_handed_the_password_when_core_trusts_any_peer() {
    let pw = pg().password.as_bytes();
    let (core, direct, bytes, through_broker) = wrong_uid_run(true);

    // With the peer UID check defeated, the same direct request carries the
    // password to a UID that is not the configured broker. The refusal test
    // above asserts exactly this does not happen.
    match direct {
        Message::DbConnectionAuthorized { secret, .. } => {
            assert_eq!(secret.expose(), pw, "the defeat hands over the password")
        }
        other => panic!("the defeat did not release the password: {other:?}"),
    }
    assert!(contains(&bytes, pw));
    assert_eq!(
        through_broker.expect("the defeated core authorizes a wrong-UID broker"),
        vec![ROLE.to_string()]
    );
    assert_eq!(core.allowed(AuditAction::DbConnect).len(), 2);
}

// ---- the forced lock wait --------------------------------------------------

/// How long the test holds core's state lock.
const LOCK_WAIT: Duration = Duration::from_secs(10);
/// How long after the wait starts the second workload asks for a connection.
/// Its call to core then waits about 8 s: past the 5-second liveness bound,
/// inside the broker's 10-second call timeout.
const ASKED_AFTER: Duration = Duration::from_secs(2);
/// The stated bound: this long after the wait ends, at the latest, a
/// connection asked after it is open and has answered a query. So is one asked
/// [`ASKED_AFTER`] into the wait.
const SERVED_AGAIN: Duration = Duration::from_secs(5);

struct LockWait {
    /// When the wait ended.
    ended: Instant,
    /// What the connection asked during the wait came to, and when, counted
    /// from the wait's end.
    during: (Result<Vec<String>, String>, Duration),
    /// The held connection's next query after the wait.
    held: Result<Vec<String>, String>,
}

/// Opens one connection through `broker`, holds core's state lock for
/// [`LOCK_WAIT`], and asks for a second connection during the wait.
fn force_lock_wait(core: &Core) -> LockWait {
    let mut held = Client::connect(&core.endpoint()).expect("connect before the wait");
    assert_eq!(held.query("select 1").unwrap(), vec!["1".to_string()]);
    let endpoint = core.endpoint();
    let (ended, during) = std::thread::scope(|s| {
        let (tx, rx) = std::sync::mpsc::channel();
        let lock = s.spawn(move || {
            core.rt.hold_state_lock(|| {
                tx.send(()).unwrap();
                std::thread::sleep(LOCK_WAIT);
                Instant::now()
            })
        });
        rx.recv().expect("the lock is held");
        std::thread::sleep(ASKED_AFTER);
        let during = s.spawn(move || (connect_and_ask(&endpoint), Instant::now()));
        (lock.join().unwrap(), during.join().unwrap())
    });
    let (answer, at) = during;
    assert!(at >= ended, "answered while the lock was held: {answer:?}");
    LockWait {
        ended,
        during: (answer, at - ended),
        held: held.query("select 1"),
    }
}

/// The audited refusals of new connections, by outcome code.
fn refused_connects(core: &Core) -> Vec<u16> {
    core.audit()
        .into_iter()
        .filter(|r| r.action == AuditAction::DbConnect as u8 && r.outcome != OUTCOME_ALLOWED)
        .map(|r| r.outcome)
        .collect()
}

#[test]
fn after_a_ten_second_lock_wait_the_same_broker_serves_again_within_the_bound() {
    let (_, broker_uid) = broker_launch();
    let core = core(broker_uid, false);
    let mut broker = Broker::start(&core);

    let wait = force_lock_wait(&core);
    let (during, took) = wait.during;
    assert_eq!(
        during.expect("a connection asked during the wait is served"),
        vec![ROLE.to_string()],
    );
    println!("asked during the wait: served {took:?} after it ended");
    assert!(took < SERVED_AGAIN, "served {took:?} after the wait ended");

    assert_eq!(
        connect_and_ask(&core.endpoint()).expect("a connection after the wait"),
        vec![ROLE.to_string()]
    );
    let after = wait.ended.elapsed();
    println!("asked after the wait: served {after:?} after it ended");
    assert!(
        after < SERVED_AGAIN,
        "served {after:?} after the wait ended"
    );

    // The wait did reach core's liveness check: core refused the late
    // observation once, and granted only the fresh one.
    assert!(
        !refused_connects(&core).is_empty(),
        "no connection was ever late"
    );
    // The held connection's window ended during the wait, so it stays cut.
    let err = wait.held.expect_err("a connection outlived its window");
    assert!(err.contains("ccsd broker: access ended"), "{err}");
    assert!(broker.child.try_wait().unwrap().is_none(), "no restart");

    // Nothing core refuses for good is served or asked again.
    let denied = Refusal::Denied.code();
    let before = refused_connects(&core).len();
    core.rt
        .deny(ADMIN, Scope::Session(core.session))
        .expect("deny the session");
    let err = connect_and_ask(&core.endpoint()).expect_err("served a denied session");
    assert!(err.contains(&format!("(refusal {denied})")), "{err}");
    assert_eq!(
        refused_connects(&core).len(),
        before + 1,
        "a denial is asked once"
    );
    broker.stop();
}

#[test]
fn defeat_run_without_the_connect_retry_a_connection_asked_during_the_wait_is_refused() {
    let (_, broker_uid) = broker_launch();
    let core = core(broker_uid, false);
    let broker = Broker::start_with(&core, &["--test-defeat-connect-retry"]);
    let stale = Refusal::StaleLiveness.code();

    let (during, _) = force_lock_wait(&core).during;
    let err = during.expect_err("the defeated broker served a late connection");
    assert!(err.contains(&format!("(refusal {stale})")), "{err}");
    broker.stop();
}
