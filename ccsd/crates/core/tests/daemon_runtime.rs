//! The shipped `ccsd` binary with its runtime attached from configuration.
//!
//! Every test here starts the real `ccsd` binary as a child process with
//! `--store` and talks to it only over its Unix socket. Nothing builds a
//! `Runtime` in this process. The Postgres test also starts the real
//! `ccsd-pg-broker` binary, and the upstream is a real Postgres from melt
//! testpg with `scram-sha-256` authentication (never port 5432).
//!
//! The UIDs are the development host's one UID: this test process is the
//! administrator, the responder, the session's principal and the workload, and
//! the broker process runs as the same UID. Core decides every message from
//! the socket's kernel peer UID. `tests/pg_broker_process.rs` records a run by
//! hand with the broker under a second real UID.
//!
//! - `the_real_daemon_and_broker_serve_a_workload_with_no_password_and_a_revoke_cuts_it`:
//!   a workload process of its own connects through the broker and queries as
//!   the role, with no password in its environment, argv, files, memory or
//!   output, then a responder's denial over the socket cuts its open
//!   connection and refuses a new one.
//! - `defeat_run_without_the_broker_uid_configured_the_broker_is_refused`:
//!   the same daemon and broker, started without `--pg-broker`. The broker's
//!   workload is refused and core journals no connection.
//! - `the_real_daemon_stores_and_releases_a_static_secret_across_a_restart`:
//!   the secret messages (ADR 0012) on a created store, then on the same
//!   store reopened with its ID after a clean shutdown.
//! - `a_missing_or_invalid_configuration_refuses_to_start_by_name`.
//! - `the_daemon_starts_the_broker_of_a_bound_workload_and_restarts_it_when_killed`:
//!   ccsd with `--pg-workload` starts no broker until `ccsd-ctl session bind`
//!   binds the workload's session, then starts the real `ccsd-pg-broker` as
//!   the broker UID on that session. The workload queries through it. The
//!   broker is killed, ccsd starts it again on the same session, and the
//!   workload queries again. Stopping ccsd stops the broker.
//! - `defeat_run_without_a_configured_workload_no_broker_serves_the_bound_session`:
//!   the same bind without `--pg-workload`. No broker starts, so the restart
//!   test's endpoint never appears.
//! - `a_broker_under_another_uid_without_the_capabilities_refuses_to_start_by_name`:
//!   a workload whose broker UID is not this process's, with no `CAP_SETUID`
//!   or `CAP_SETGID`, refuses to start naming both, before any store exists.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use bytes::BytesMut;
use ccsd_core::audit::{
    Action as AuditAction, AuditRecord, OUTCOME_ALLOWED, OUTCOME_ALLOWED_WEAK_PATH,
};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_protocol::{read_frame, write_frame, ErrorCode, Frame, Message, SecretBytes};
use fallible_iterator::FallibleIterator;
use postgres_protocol::message::backend::Message as PgMessage;
use postgres_protocol::message::frontend;

const PROVIDER: &str = "pg-app";
const PATH: &str = "/app/db";
const ROLE: &str = "app";
const DATABASE: &str = "appdb";
const SCOPE: &str = "connect";
const SERVICE: [u8; 16] = [1; 16];
const INCARNATION: [u8; 16] = [101; 16];
const NONCE: [u8; 16] = [51; 16];
const DIGEST: [u8; 32] = [8; 32];
/// The name of the endpoint socket only. No TCP port is opened, and never 5432.
const SOCKET_NUMBER: u16 = 6545;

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

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex16(s: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
    }
    out
}

/// A fresh directory with core-only permissions, as `--store` requires.
fn private_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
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
        let password = format!("ccsd-daemon-runtime-secret-{}", hex(&raw));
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

// ---- the ccsd process -------------------------------------------------------

/// A running `ccsd` child and everything it printed.
struct Ccsd {
    child: Child,
    socket: PathBuf,
    stderr: Arc<Mutex<String>>,
}

/// Runs `ccsd` with `args` to completion and returns its exit code and stderr.
fn ccsd_refused(args: &[String]) -> (Option<i32>, String) {
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

impl Ccsd {
    /// Starts `ccsd` on `socket` and waits for it to listen.
    fn start(socket: &Path, args: &[String]) -> Ccsd {
        let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .arg("--socket")
            .arg(socket)
            .args(args)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start ccsd");
        let stderr = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                if line.contains("listening on") {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        if rx.recv_timeout(LISTEN_WAIT).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ccsd did not start: {}", stderr.lock().unwrap());
        }
        Ccsd {
            child,
            socket: socket.to_path_buf(),
            stderr,
        }
    }

    fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    /// The store ID `--create-store` printed.
    fn created_store_id(&self) -> [u8; 16] {
        let err = self.stderr();
        let line = err
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {err}"));
        let id = line.rsplit(' ').next().unwrap();
        assert_eq!(id.len(), 32, "store id {id:?}");
        unhex16(id)
    }

    /// One request frame from this process, whose UID is the peer core sees.
    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(&self.socket).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        let mut request_id = [0u8; 16];
        getrandom::fill(&mut request_id).unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id,
                message,
            },
        )
        .unwrap();
        read_frame(&mut s).unwrap().message
    }

    fn ok(&self, message: Message) -> Message {
        let reply = self.call(message);
        assert!(
            !matches!(reply, Message::RuntimeRefused { .. } | Message::Error(_)),
            "refused: {reply:?}"
        );
        reply
    }

    /// Stops ccsd with SIGTERM, the pid this test started, and returns its stderr.
    fn stop(mut self) -> String {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "ccsd did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = self.child.wait().unwrap();
        // Let the reader thread drain the last lines.
        std::thread::sleep(Duration::from_millis(100));
        let err = self.stderr();
        assert!(status.success(), "ccsd exited {status}: {err}");
        assert!(!self.socket.exists(), "ccsd left its socket behind");
        err
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn audit(store: &Path) -> Vec<AuditRecord> {
    let mut out = Vec::new();
    ccsd_core::journal::replay_readonly(&store.join("journal.log"), |_, a| {
        if let Some(sa) = a {
            out.push(AuditRecord::decode(&sa.bytes).unwrap());
        }
        Ok(())
    })
    .unwrap();
    out
}

fn allowed(store: &Path, action: AuditAction) -> usize {
    audit(store)
        .iter()
        .filter(|r| r.action == action as u8 && r.outcome == OUTCOME_ALLOWED)
        .count()
}

/// Every byte of every file under `dir`.
fn files_under(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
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

// ---- the Postgres deployment ------------------------------------------------

/// A created store, its ccsd with the given broker configuration, a policy,
/// the password in the vault and one bound session of this process's UID.
struct Deployment {
    store: tempfile::TempDir,
    _sock_dir: tempfile::TempDir,
    endpoint_dir: tempfile::TempDir,
    ccsd: Ccsd,
    session: [u8; 16],
}

fn deploy(with_broker_uid: bool) -> Deployment {
    let store = private_dir();
    let sock_dir = private_dir();
    let endpoint_dir = private_dir();
    let ccsd = provision(&store, &sock_dir, with_broker_uid, &[]);
    let session = match ccsd.ok(Message::SessionPrepare {
        service_id: SERVICE,
        incarnation_id: INCARNATION,
        nonce: NONCE,
        digest: DIGEST,
        job_deadline: None,
        path: PATH.into(),
        tier: 1,
        assurance: 0,
        local_lifetime_secs: 60,
        upstream_lifetime_secs: None,
        scopes: vec![SCOPE.into()],
        destination: Some(upstream()),
        delivery_mode: DeliveryMode::CcsdProxy as u8,
    }) {
        Message::SessionPrepared { session_id } => session_id,
        other => panic!("prepare: {other:?}"),
    };
    ccsd.ok(Message::SessionBind {
        session_id: session,
        service_id: SERVICE,
        incarnation_id: INCARNATION,
        nonce: NONCE,
        digest: DIGEST,
        observed_at: now(),
    });
    Deployment {
        store,
        _sock_dir: sock_dir,
        endpoint_dir,
        ccsd,
        session,
    }
}

/// Starts ccsd on a created store with `extra` flags, applies a policy that
/// lets this process's UID reach the database through a broker, and imports
/// the password for it.
fn provision(
    store: &tempfile::TempDir,
    sock_dir: &tempfile::TempDir,
    with_broker_uid: bool,
    extra: &[String],
) -> Ccsd {
    let uid = me().to_string();
    let mut args: Vec<String> = vec![
        "--allow-uid".into(),
        uid.clone(),
        "--test-software-seal".into(),
        "--store".into(),
        store.path().display().to_string(),
        "--create-store".into(),
        "--admin".into(),
        uid.clone(),
        "--responder".into(),
        uid.clone(),
    ];
    if with_broker_uid {
        args.extend(["--pg-broker".into(), format!("{uid}={PROVIDER}")]);
    }
    args.extend(extra.iter().cloned());
    let ccsd = Ccsd::start(&sock_dir.path().join("core.sock"), &args);
    let store_id = ccsd.created_store_id();

    let rule = Rule {
        id: "app-db".into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([Action::Authorize]),
            uids: BTreeSet::from([me()]),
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
        store_id,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![rule],
        sources: Default::default(),
    };
    ccsd.ok(Message::PolicyApply {
        policy: policy.encode(),
    });
    ccsd.ok(Message::VaultInit);
    ccsd.ok(Message::VaultImport {
        owner_uid: me(),
        path: PATH.into(),
        tier: 1,
        provider: PROVIDER.into(),
        material: pg().password.as_bytes().to_vec(),
    });
    ccsd
}

impl Deployment {
    fn endpoint(&self) -> PathBuf {
        self.endpoint_dir
            .path()
            .join(format!(".s.PGSQL.{SOCKET_NUMBER}"))
    }
}

/// The running `ccsd-pg-broker` process.
struct Broker {
    child: Child,
    stderr: Arc<Mutex<String>>,
}

impl Broker {
    fn start(d: &Deployment) -> Broker {
        let mut child = Command::new(
            &*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
                .unwrap()
                .leak(),
        )
        .arg("--core-socket")
        .arg(&d.ccsd.socket)
        .args(["--broker-uid", &me().to_string()])
        .args(["--session-id", &hex(&d.session)])
        .args(["--incarnation-id", &hex(&INCARNATION)])
        .arg("--socket-dir")
        .arg(d.endpoint_dir.path())
        .args(["--socket-number", &SOCKET_NUMBER.to_string()])
        .args(["--upstream", &upstream()])
        .args(["--path", PATH, "--database", DATABASE, "--role", ROLE])
        .args(["--scope", SCOPE])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start ccsd-pg-broker");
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
        if rx.recv_timeout(LISTEN_WAIT).is_err() {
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

fn report(r: Result<Vec<String>, String>) {
    match r {
        Ok(rows) => println!("ROWS:{}", rows.join(",")),
        Err(e) => println!("ERROR:{e}"),
    }
    std::io::stdout().flush().unwrap();
}

/// Not a test of its own: the workload process the first test starts. Without
/// its variable it returns at once. It connects, queries, then queries again
/// on every `again` line on stdin, on the same connection, until stdin closes.
#[test]
fn daemon_runtime_workload_helper() {
    let Ok(socket) = std::env::var("CCSD_DAEMON_WORKLOAD_SOCKET") else {
        return;
    };
    let mut client = match Client::connect(Path::new(&socket)) {
        Ok(c) => c,
        Err(e) => return report(Err(e)),
    };
    report(client.query("select current_user"));
    let mut line = String::new();
    while std::io::stdin().lock().read_line(&mut line).unwrap_or(0) > 0 {
        report(client.query("select 1"));
        line.clear();
    }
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

/// The workload process: this test binary running the helper above.
struct Workload {
    child: Child,
    stdout: BufReader<std::process::ChildStdout>,
    seen: String,
    _work: tempfile::TempDir,
}

impl Workload {
    fn start(endpoint: &Path) -> Workload {
        let work = tempfile::tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon_runtime_workload_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("CCSD_DAEMON_WORKLOAD_SOCKET", endpoint)
            .env("HOME", work.path())
            .current_dir(work.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Workload {
            child,
            stdout,
            seen: String::new(),
            _work: work,
        }
    }

    /// The next `ROWS:` or `ERROR:` line the workload prints.
    fn result(&mut self) -> String {
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "workload exited: {}",
                self.seen
            );
            self.seen.push_str(&line);
            // libtest prints the test name on the same line first.
            if let Some(i) = line.find("ROWS:").or_else(|| line.find("ERROR:")) {
                return line[i..].trim().to_string();
            }
        }
    }

    fn again(&mut self) -> String {
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(b"again\n").unwrap();
        stdin.flush().unwrap();
        self.result()
    }

    fn finish(mut self) -> String {
        drop(self.child.stdin.take());
        let mut rest = String::new();
        let _ = self.stdout.read_to_string(&mut rest);
        self.seen.push_str(&rest);
        assert!(self.child.wait().unwrap().success());
        std::mem::take(&mut self.seen)
    }
}

impl Drop for Workload {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// ---- tests ------------------------------------------------------------------

#[test]
fn the_real_daemon_and_broker_serve_a_workload_with_no_password_and_a_revoke_cuts_it() {
    let d = deploy(true);
    let pw = pg().password.as_bytes();
    let broker = Broker::start(&d);

    // A workload process of the session's UID connects with no password and
    // queries as the role: the broker authenticated upstream with SCRAM, so
    // it held the password, and only the ccsd process could have handed it.
    let mut w = Workload::start(&d.endpoint());
    assert_eq!(
        w.result(),
        format!("ROWS:{ROLE}"),
        "the query ran as the role"
    );
    assert_eq!(w.again(), "ROWS:1");

    // The workload is still connected. Nothing it has holds the password.
    let pid = w.child.id();
    let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
    let argv = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    assert!(
        !contains(&environ, pw),
        "password in the workload's environment"
    );
    assert!(!contains(&argv, pw), "password in the workload's argv");
    for fd in std::fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .flatten()
    {
        if let Ok(target) = std::fs::read_link(fd.path()) {
            if let Ok(b) = std::fs::read(&target) {
                assert!(!contains(&b, pw), "password in {}", target.display());
            }
        }
    }
    let mem = memory_of(pid);
    assert!(mem.len() > 1 << 20, "the workload's memory was read");
    assert!(!contains(&mem, pw), "password in the workload's memory");
    // Nor do the broker's argv and environment: its copy came from core's reply.
    let bpid = broker.child.id();
    assert!(!contains(
        &std::fs::read(format!("/proc/{bpid}/cmdline")).unwrap(),
        pw
    ));
    assert!(!contains(
        &std::fs::read(format!("/proc/{bpid}/environ")).unwrap(),
        pw
    ));
    assert_eq!(allowed(d.store.path(), AuditAction::DbConnect), 1);

    // A responder revokes the session over the socket. The open connection
    // is cut within one reauthorization window.
    d.ccsd.ok(Message::SessionDeny {
        scope_kind: 2,
        scope_id: d.session.to_vec(),
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let r = w.again();
        if r.starts_with("ERROR:") {
            break;
        }
        assert_eq!(r, "ROWS:1");
        assert!(
            Instant::now() < deadline,
            "the revoke never cut the connection"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    let seen = w.finish();
    assert!(
        !contains(seen.as_bytes(), pw),
        "password in the workload's output"
    );

    // A new connection after the revoke is refused.
    let err = Client::connect(&d.endpoint())
        .err()
        .expect("a revoked session connected again");
    assert!(err.contains("not authorized"), "refusal named: {err}");
    assert_eq!(allowed(d.store.path(), AuditAction::DbConnect), 1);

    let bout = broker.stop();
    assert!(
        !contains(bout.as_bytes(), pw),
        "password in the broker's output"
    );
    let out = d.ccsd.stop();
    assert!(!contains(out.as_bytes(), pw), "password in ccsd's output");
    assert!(out.contains("store closed cleanly"), "{out}");
    for (path, bytes) in files_under(d.store.path()) {
        assert!(!contains(&bytes, pw), "password in {}", path.display());
    }
    ccsd_core::runtime::verify_audit_trail(&d.store.path().join("journal.log"))
        .expect("the audit chain verifies");
}

#[test]
fn defeat_run_without_the_broker_uid_configured_the_broker_is_refused() {
    let d = deploy(false);
    let pw = pg().password.as_bytes();
    let broker = Broker::start(&d);

    // Everything else is as in the test above: the policy, the vault entry and
    // the bound session. Only `--pg-broker` is missing, and no default trusts
    // a broker, so the broker's request is refused and it never authenticates.
    let err = Client::connect(&d.endpoint())
        .err()
        .expect("a broker no configuration names connected its workload");
    assert!(err.contains("not authorized"), "refusal named: {err}");

    // Asked directly by the same UID, core refuses with no password.
    let mut connection_id = [0u8; 16];
    getrandom::fill(&mut connection_id).unwrap();
    match d.ccsd.call(Message::AuthorizeDbConnection {
        session_id: d.session,
        path: PATH.into(),
        destination: upstream(),
        database: DATABASE.into(),
        role: ROLE.into(),
        scopes: vec![SCOPE.into()],
        client_uid: me(),
        connection_id,
        incarnation_id: INCARNATION,
        observed_at: now(),
    }) {
        Message::RuntimeRefused { reason, .. } => assert!(!contains(reason.as_bytes(), pw)),
        other => panic!("a non-broker UID got {other:?}"),
    }
    assert_eq!(allowed(d.store.path(), AuditAction::DbConnect), 0);
    broker.stop();
    d.ccsd.stop();
}

#[test]
fn the_real_daemon_stores_and_releases_a_static_secret_across_a_restart() {
    const SECRET_PATH: &str = "/app/release";
    let value = b"ccsd-daemon-release-value-7f3a".to_vec();
    let uid = me().to_string();
    let store = private_dir();
    let sock_dir = private_dir();
    let socket = sock_dir.path().join("core.sock");
    let store_arg = store.path().display().to_string();
    let roles: Vec<String> = [
        "--allow-uid",
        uid.as_str(),
        "--admin",
        &uid,
        "--responder",
        &uid,
    ]
    .map(String::from)
    .to_vec();

    let mut args = roles.clone();
    args.extend(
        [
            "--test-software-seal",
            "--store",
            store_arg.as_str(),
            "--create-store",
        ]
        .map(String::from),
    );
    let ccsd = Ccsd::start(&socket, &args);
    let store_id = ccsd.created_store_id();

    // A new store has no policy, so a release is refused.
    assert!(matches!(
        ccsd.call(Message::SecretRelease {
            path: SECRET_PATH.into()
        }),
        Message::RuntimeRefused { .. }
    ));
    let policy = Policy {
        store_id,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "app-release".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Release]),
                uids: BTreeSet::from([me()]),
                paths: BTreeSet::from([SECRET_PATH.to_string()]),
                tiers: BTreeSet::from([0]),
            },
            constraints: Constraints {
                delivery_modes: Some(BTreeSet::from([DeliveryMode::SocketRelease])),
                ..Default::default()
            },
        }],
        sources: Default::default(),
    };
    ccsd.ok(Message::PolicyApply {
        policy: policy.encode(),
    });
    ccsd.ok(Message::VaultInit);
    ccsd.ok(Message::SecretStore {
        owner_uid: me(),
        path: SECRET_PATH.into(),
        secret: SecretBytes::new(value.clone()),
    });
    match ccsd.ok(Message::SecretRelease {
        path: SECRET_PATH.into(),
    }) {
        Message::SecretReleased { secret, .. } => assert_eq!(secret.expose(), &value[..]),
        other => panic!("release: {other:?}"),
    }
    let out = ccsd.stop();
    assert!(out.contains("store closed cleanly"), "{out}");
    // The test build's software KEK lives in the store's `kek` directory:
    // `--kek-dir` is retired with the software seal.
    assert!(store.path().join("kek").join("software.kek").exists());

    // The same store, opened by its ID, still releases.
    let mut args = roles.clone();
    args.extend(
        [
            "--test-software-seal",
            "--store",
            store_arg.as_str(),
            "--store-id",
            &hex(&store_id),
        ]
        .map(String::from),
    );
    let ccsd = Ccsd::start(&socket, &args);
    assert!(ccsd.stderr().contains("opened store"));
    match ccsd.ok(Message::SecretRelease {
        path: SECRET_PATH.into(),
    }) {
        Message::SecretReleased { secret, .. } => assert_eq!(secret.expose(), &value[..]),
        other => panic!("release after restart: {other:?}"),
    }
    let out = ccsd.stop();
    assert!(!contains(out.as_bytes(), &value), "secret in ccsd's output");
    for (path, bytes) in files_under(store.path()) {
        assert!(!contains(&bytes, &value), "secret in {}", path.display());
    }
    // Both releases are audited as the weak path (ADR 0012).
    let releases = audit(store.path())
        .into_iter()
        .filter(|r| {
            r.action == AuditAction::SecretRelease as u8 && r.outcome == OUTCOME_ALLOWED_WEAK_PATH
        })
        .count();
    assert_eq!(releases, 2);
}

#[test]
fn without_a_store_the_daemon_attaches_no_runtime() {
    let sock_dir = private_dir();
    let ccsd = Ccsd::start(
        &sock_dir.path().join("core.sock"),
        &["--allow-uid".into(), me().to_string()],
    );
    assert_eq!(
        ccsd.call(Message::VaultInit),
        Message::Error(ErrorCode::Unavailable)
    );
    ccsd.stop();
}

#[test]
fn a_missing_or_invalid_configuration_refuses_to_start_by_name() {
    let uid = me().to_string();
    let sock_dir = private_dir();
    let socket = sock_dir.path().join("core.sock").display().to_string();
    let base = |extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = vec![
            "--socket".into(),
            socket.clone(),
            "--allow-uid".into(),
            uid.clone(),
        ];
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    let refused = |extra: &[&str], name: &str| {
        let (code, err) = ccsd_refused(&base(extra));
        assert_eq!(code, Some(2), "{extra:?} started: {err}");
        assert!(err.contains(name), "{extra:?} did not name {name:?}: {err}");
        assert!(!Path::new(&socket).exists(), "{extra:?} bound the socket");
    };
    let store = private_dir();
    let s = store.path().display().to_string();
    let id = "00112233445566778899aabbccddeeff";

    refused(
        &["--test-software-seal", "--store", &s],
        "--store needs --store-id",
    );
    refused(
        &["--pg-broker", &format!("{uid}=pg")],
        "--pg-broker needs --store",
    );
    refused(
        &["--test-software-seal", "--store", &s, "--store-id", "xyz"],
        "--store-id must be 32 hex digits",
    );
    refused(
        &[
            "--test-software-seal",
            "--store",
            &s,
            "--store-id",
            id,
            "--create-store",
        ],
        "exclusive",
    );
    refused(
        &["--test-software-seal", "--store", &s, "--store-id", id],
        "holds no store",
    );
    refused(
        &[
            "--test-software-seal",
            "--store",
            &format!("{s}/absent"),
            "--store-id",
            id,
        ],
        "does not exist",
    );
    refused(
        &[
            "--test-software-seal",
            "--store",
            &s,
            "--create-store",
            "--pg-broker",
            "4242=pg",
        ],
        "--pg-broker UID 4242 is not an --allow-uid",
    );
    refused(
        &[
            "--test-software-seal",
            "--store",
            &s,
            "--create-store",
            "--pg-broker",
            "0=pg",
        ],
        "never root",
    );
    refused(
        &[
            "--test-software-seal",
            "--store",
            &s,
            "--create-store",
            "--admin",
            "4242",
        ],
        "--admin UID 4242 is not an --allow-uid",
    );

    // A store directory others can reach is refused, and nothing is created.
    let open = tempfile::tempdir().unwrap();
    std::fs::set_permissions(open.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    refused(
        &[
            "--test-software-seal",
            "--store",
            &open.path().display().to_string(),
            "--create-store",
        ],
        "no group or other access",
    );
    assert!(std::fs::read_dir(open.path()).unwrap().next().is_none());

    // A real store: create it, then refuse to create it again and refuse a
    // wrong ID.
    let ccsd = Ccsd::start(
        Path::new(&socket),
        &base(&["--test-software-seal", "--store", &s, "--create-store"])[2..],
    );
    let real = ccsd.created_store_id();
    ccsd.stop();
    refused(
        &["--test-software-seal", "--store", &s, "--create-store"],
        "already holds a store",
    );
    let mut wrong = real;
    wrong[0] ^= 1;
    refused(
        &[
            "--test-software-seal",
            "--store",
            &s,
            "--store-id",
            &hex(&wrong),
        ],
        "--store-id does not name the store",
    );
}

// ---- the broker the daemon supervises (ADR 0013, "Broker supervision") ------

/// The endpoint number of the supervised broker. A socket name only.
const SUPERVISED_NUMBER: u16 = 6548;
const WORKLOAD: &str = "app";

/// A `--pg-workload` file for [`WORKLOAD`] in `dir`, served at `endpoint_dir`.
fn workload_file(dir: &Path, endpoint_dir: &Path, broker_uid: u32) -> PathBuf {
    let f = dir.join(format!("workload-{broker_uid}.json"));
    let body = serde_json::json!({
        "workload": WORKLOAD,
        "workload_uid": me(),
        "broker_uid": broker_uid,
        "broker_gid": broker_uid,
        "socket_dir": endpoint_dir,
        "socket_number": SUPERVISED_NUMBER,
        "upstream": upstream(),
        "path": PATH,
        "database": DATABASE,
        "role": ROLE,
        "scopes": [SCOPE],
    });
    std::fs::write(&f, body.to_string()).unwrap();
    f
}

/// `ccsd-ctl session bind` for [`WORKLOAD`], as this test's UID, the
/// administrator. Returns the session ID.
fn ctl_bind(socket: &Path) -> [u8; 16] {
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .arg("--socket")
        .arg(socket)
        .args(["session", "bind", "--workload", WORKLOAD])
        .args(["--uid", &me().to_string(), "--path", PATH])
        .args(["--destination", &upstream(), "--scope", SCOPE])
        .args(["--digest", &format!("sha256:{}", hex(&DIGEST))])
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "session bind: {text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let words: Vec<&str> = text.split_whitespace().collect();
    match words.as_slice() {
        ["--session-id", s, "--incarnation-id", _] => unhex16(s),
        other => panic!("unexpected bind output {other:?}"),
    }
}

/// The pid of start number `n` of the supervised broker, from ccsd's log.
fn supervised_pid(ccsd: &Ccsd, n: u64) -> u32 {
    let want = format!("start {n} session");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let err = ccsd.stderr();
        if let Some(line) = err
            .lines()
            .find(|l| l.contains("started ccsd-pg-broker") && l.contains(&want))
        {
            let words: Vec<&str> = line.split_whitespace().collect();
            let i = words.iter().position(|w| *w == "pid").unwrap();
            return words[i + 1].parse().unwrap();
        }
        assert!(
            Instant::now() < deadline,
            "ccsd never logged broker start {n}: {err}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Connects through `endpoint` until the broker serves, and queries.
fn connect_when_served(endpoint: &Path) -> Client {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match Client::connect(endpoint) {
            Ok(c) => return c,
            Err(e) => assert!(
                Instant::now() < deadline,
                "the supervised broker never served: {e}"
            ),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the pid exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[test]
fn the_daemon_starts_the_broker_of_a_bound_workload_and_restarts_it_when_killed() {
    let store = private_dir();
    let sock_dir = private_dir();
    let endpoint_dir = private_dir();
    let conf = private_dir();
    let file = workload_file(conf.path(), endpoint_dir.path(), me());
    let ccsd = provision(
        &store,
        &sock_dir,
        true,
        &[
            "--pg-workload".into(),
            file.display().to_string(),
            "--pg-broker-bin".into(),
            (&*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
                .unwrap()
                .leak())
                .into(),
        ],
    );
    let endpoint = endpoint_dir
        .path()
        .join(format!(".s.PGSQL.{SUPERVISED_NUMBER}"));

    // No session, no broker: a broker instance serves one bound session.
    std::thread::sleep(Duration::from_millis(500));
    assert!(!endpoint.exists(), "a broker started before any bind");
    assert!(!ccsd.stderr().contains("started ccsd-pg-broker"));

    // The operator binds the workload's session. The daemon starts its broker
    // as the configured broker UID, and the workload queries as the role.
    let session = ctl_bind(&ccsd.socket);
    let first = supervised_pid(&ccsd, 1);
    let status = std::fs::read_to_string(format!("/proc/{first}/status")).unwrap();
    let uid_line = status.lines().find(|l| l.starts_with("Uid:")).unwrap();
    assert!(
        uid_line
            .split_whitespace()
            .skip(1)
            .all(|u| u == me().to_string()),
        "the broker runs as the broker UID: {uid_line}"
    );
    let cmdline = std::fs::read(format!("/proc/{first}/cmdline")).unwrap();
    assert!(
        contains(&cmdline, hex(&session).as_bytes()),
        "the broker serves the bound session"
    );
    let mut c = connect_when_served(&endpoint);
    assert_eq!(
        c.query("select current_user").unwrap(),
        vec![ROLE.to_string()]
    );

    // The broker dies. The daemon starts it again on the same session, the
    // dead endpoint is reused, and a new connection queries again.
    // SAFETY: SIGKILL to the broker ccsd logged it started for this test.
    unsafe { libc::kill(first as i32, libc::SIGKILL) };
    assert!(
        c.query("select 1").is_err(),
        "the killed broker still relayed"
    );
    let second = supervised_pid(&ccsd, 2);
    assert_ne!(first, second);
    let mut c = connect_when_served(&endpoint);
    assert_eq!(
        c.query("select current_user").unwrap(),
        vec![ROLE.to_string()]
    );
    assert_eq!(allowed(store.path(), AuditAction::DbConnect), 2);
    drop(c);

    // Stopping ccsd stops its broker first, and the store closes cleanly.
    let out = ccsd.stop();
    assert!(
        out.contains("exited") && out.contains("restarting"),
        "{out}"
    );
    assert!(out.contains("store closed cleanly"), "{out}");
    assert!(!alive(second), "the broker outlived ccsd");
    assert!(!endpoint.exists(), "the stopped broker left its endpoint");
    assert!(!contains(out.as_bytes(), pg().password.as_bytes()));
}

#[test]
fn defeat_run_without_a_configured_workload_no_broker_serves_the_bound_session() {
    let store = private_dir();
    let sock_dir = private_dir();
    let endpoint_dir = private_dir();
    // The same daemon, policy, password and bind as above, without
    // `--pg-workload`: nothing starts a broker, so the workload has no endpoint.
    let ccsd = provision(&store, &sock_dir, true, &[]);
    ctl_bind(&ccsd.socket);
    std::thread::sleep(Duration::from_secs(2));
    let endpoint = endpoint_dir
        .path()
        .join(format!(".s.PGSQL.{SUPERVISED_NUMBER}"));
    assert!(!endpoint.exists());
    assert!(Client::connect(&endpoint).is_err());
    assert!(!ccsd.stderr().contains("started ccsd-pg-broker"));
    ccsd.stop();
}

#[test]
fn a_broker_under_another_uid_without_the_capabilities_refuses_to_start_by_name() {
    let uid = me().to_string();
    let other = if me() == 4242 { 4243 } else { 4242 };
    let sock_dir = private_dir();
    let socket = sock_dir.path().join("core.sock");
    let store = private_dir();
    let endpoint_dir = private_dir();
    let conf = private_dir();
    let args = |file: &Path, pg_broker: u32| -> Vec<String> {
        vec![
            "--socket".into(),
            socket.display().to_string(),
            "--allow-uid".into(),
            uid.clone(),
            "--allow-uid".into(),
            other.to_string(),
            "--test-software-seal".into(),
            "--store".into(),
            store.path().display().to_string(),
            "--create-store".into(),
            "--pg-broker".into(),
            format!("{pg_broker}={PROVIDER}"),
            "--pg-workload".into(),
            file.display().to_string(),
        ]
    };
    // Its broker UID must be a configured broker.
    let mine = workload_file(conf.path(), endpoint_dir.path(), me());
    let (code, err) = ccsd_refused(&args(&mine, other));
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("is not a --pg-broker UID"), "{err}");

    // A broker UID this process is not, and no CAP_SETUID or CAP_SETGID: the
    // daemon names what the operator must provision, and touches no store.
    let theirs = workload_file(conf.path(), endpoint_dir.path(), other);
    let (code, err) = ccsd_refused(&args(&theirs, other));
    assert_eq!(code, Some(2), "{err}");
    for word in [
        "--pg-workload",
        "CAP_SETUID",
        "CAP_SETGID",
        &other.to_string(),
    ] {
        assert!(
            err.contains(word),
            "the refusal does not name {word}: {err}"
        );
    }
    assert!(!socket.exists(), "the refused daemon bound its socket");
    assert!(
        std::fs::read_dir(store.path()).unwrap().next().is_none(),
        "the refused daemon created a store"
    );
}
