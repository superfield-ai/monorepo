//! The shipped ccsd renews from a separately running fastenv across token
//! refreshes (feature `ccsd-refreshes-fastenv-token-end-to-end`).
//!
//! REAL: fastenv in its own process: this test binary re-executed as
//! `fastenv_token_refresh_fastenv_helper`, running a
//! `fastenv::wire_server::Server` on a real journal, serving its real version 1
//! socket behind the real socket grant gate and its real operator socket
//! (`watcher_token::bind`, `watcher_token::serve`), with jobs that are real
//! forked processes held at the real prepare barrier. The shipped `ccsd`
//! binary with `--fastenv`, `--pg-workload` and a created store, configured
//! over its socket. The operator's token issue goes over fastenv's operator
//! socket (`watcher_token::request`, the client `fastenv issue-watcher-token`
//! uses) to ccsd's pid, and is written with `watcher_token::write_token_file`,
//! as the command writes it. The job lifecycle (create, prepare, activate,
//! stop) goes over fastenv's version 1 wire with the orchestrator's own token,
//! and the receipt is presented over the wire. The broker is the real
//! `ccsd-pg-broker` the daemon starts. The upstream is a real Postgres from
//! melt testpg with `scram-sha-256` (never port 5432). Every clock is the
//! wall clock, so each test takes minutes.
//!
//! FIXTURE: fastenv's cgroup host is its fixture host, and the orchestrator's
//! tokens are issued inside the fastenv process when it starts (it enrolls
//! this test process as a host controller). Advisory, development host, one
//! UID for every role.
//!
//! - `the_shipped_ccsd_renews_from_a_separate_fastenv_across_token_refreshes_and_loses_access_after_revoke`
//! - `defeat_run_without_the_reread_access_ends_when_the_start_token_ends`
//! - `defeat_run_a_token_issued_to_another_process_is_refused_and_access_ends`
//! - `a_token_presented_while_fastenv_does_not_answer_is_adopted_once_it_does`
//!
//! FIXTURE, for the last: the fastenv process can be told to take
//! connections to its version 1 socket and answer none ([`Fastenv::stall`]),
//! as a host too busy to reply within ccsd's call timeout does.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use bytes::BytesMut;
use ccsd_core::binding::{ActivationReceipt, LifecycleSource, ReceiptSigner};
use ccsd_core::fastenv_source::FastenvSource;
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::system_clock;
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use fallible_iterator::FallibleIterator;
use fastenv::activation::{ActivationConfig, Enrollment as FastenvEnrollment};
use fastenv::backend::{Credentials, ImageRef, Limits, NetworkSpec, ServiceSpec};
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::socket_grant::{Enrollment as GrantEnrollment, Grant, Peer, WATCHER_OPS};
use fastenv::watcher_token::{self, IssueRequest};
use fastenv::wire_server::{self, fixture};
use postgres_protocol::message::backend::Message as PgMessage;
use postgres_protocol::message::frontend;
use serde_json::{json, Value};

const PROVIDER: &str = "pg-app";
const PATH: &str = "/app/db";
const ROLE: &str = "app";
const DATABASE: &str = "appdb";
const SCOPE: &str = "connect";
const SOCKET_NUMBER: u16 = 6547;
const WATCHER: &str = "ccsd-watcher";
const ORCHESTRATOR: &str = "orchestrator";
const AUDIENCE: &str = "fastenv-dom";
const DOMAIN: &str = "dom";
const ISSUER: [u8; 16] = [7; 16];
const JOBS: &str = "jobs";
const DEPLOYMENT: &str = "dep";
/// The fastenv service the database workload runs as.
const SERVICE: &str = "render";
/// How long the long test holds its connection and opens new ones.
const HOLD: Duration = Duration::from_secs(180);
/// The lifetime of each token the operator issues in the long test, and how
/// often it issues the next one.
const REFRESH_TTL_SECS: u64 = 40;
const REFRESH_EVERY: Duration = Duration::from_secs(15);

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

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn digest() -> String {
    format!("sha256:{}", "c".repeat(64))
}

/// A fresh directory under `~/tmp` with owner-only permissions. Unix socket
/// paths stay short there.
fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("ccsd-tr-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn private_write(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn wait_for(what: &str, secs: u64, done: impl FnMut() -> bool) {
    wait_for_or(what, secs, done, String::new);
}

/// [`wait_for`], whose failure also prints `context()`.
fn wait_for_or(
    what: &str,
    secs: u64,
    mut done: impl FnMut() -> bool,
    context: impl Fn() -> String,
) {
    let began = Instant::now();
    let deadline = began + Duration::from_secs(secs);
    while !done() {
        assert!(
            Instant::now() < deadline,
            "{what}: not within {secs} s at {} ms\n{}",
            now_ms(),
            context()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!(
        "WAIT {what}: {} ms of {secs} s",
        began.elapsed().as_millis()
    );
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

// ---- Postgres -----------------------------------------------------------------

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
        let password = format!("ccsd-token-refresh-secret-{}", hex(&raw));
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

// ---- fastenv, in its own process ----------------------------------------------

/// The orchestrator's lifecycle grant: create, prepare, activate and stop of
/// the two services, nothing else.
fn lifecycle_grant() -> Grant {
    let set = |v: &[&str]| -> BTreeSet<String> { v.iter().map(|s| s.to_string()).collect() };
    Grant {
        ops: set(&[
            "create",
            "prepare",
            "activate",
            "stop",
            "status",
            "operation",
        ]),
        deployments: set(&[DEPLOYMENT]),
        services: set(&[SERVICE, "render-b"]),
        images: set(&[&digest()]),
        tiers: set(&["grant"]),
        profiles: set(&[fastenv::conformance::CORE_PROFILE]),
        ceilings: [
            ("memory_bytes", 1u64 << 40),
            ("cpus", 8_000),
            ("pids", 4_096),
            ("disk_bytes", 1 << 40),
            ("wall_clock_secs", 86_400),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
        ..Default::default()
    }
}

/// Not a test of its own: the fastenv process the tests start. Without its
/// variable it returns at once. It serves until its stdin closes.
#[test]
fn fastenv_token_refresh_fastenv_helper() {
    let Ok(dir) = std::env::var("CCSD_TR_FASTENV_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let public: [u8; 65] = ::hex::decode(std::env::var("CCSD_TR_RECEIPT_PUBLIC").unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let client: u32 = std::env::var("CCSD_TR_CLIENT_PID")
        .unwrap()
        .parse()
        .unwrap();

    let host = fixture::Host::new(&dir.join("host")).unwrap();
    let job = dir.join("job");
    std::fs::create_dir_all(&job).unwrap();
    let boot = host_boot_id().unwrap();
    let mut cfg = wire_server::Config::new(
        dir.join("state"),
        &boot,
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec![fastenv::conformance::CORE_PROFILE.to_owned()];
    cfg.activation = Some(ActivationConfig {
        enrollment: FastenvEnrollment {
            issuer_id: ISSUER,
            key_epoch: 3,
            audience: AUDIENCE.into(),
            domain: DOMAIN.into(),
            public_key: public,
        },
        // The epoch of the policy core applies, which it puts in every receipt.
        policy_epoch: 1,
        slots: vec![],
        resources: Default::default(),
        prepare_ttl_ms: 600_000,
    });
    let server = wire_server::Server::open(
        cfg,
        Arc::new(PlainHold {
            dir: job,
            defeat: None,
        }),
        Box::new(host.probe()),
    )
    .unwrap();

    // The orchestrator: the test process, a host controller of its own.
    let seen = fastenv::recovery::observe_proc(Path::new("/proc"), client)
        .unwrap()
        .unwrap();
    let peer = Peer {
        uid: me(),
        pid: client,
        start_time: seen.start_time,
        cgroup: seen.cgroup,
    };
    server
        .authority()
        .enroll(GrantEnrollment::controller(ORCHESTRATOR, &peer, &boot))
        .unwrap();
    let lifecycle = server
        .authority()
        .issue_root(ORCHESTRATOR, JOBS, lifecycle_grant(), Some(3_600_000), None)
        .unwrap();
    let attest = server
        .authority()
        .issue_root(
            ORCHESTRATOR,
            "job-orchestrator-attest",
            fastenv::socket_grant::watcher_grant(
                &WATCHER_OPS
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
            Some(3_600_000),
            None,
        )
        .unwrap();

    let v1 = dir.join("fastenv.sock");
    let listener = fastenv::service::bind(&v1).unwrap();
    let serving = Arc::clone(&server);
    // `Server::serve`, except that while `<dir>/stall` exists a connection is
    // taken and not answered: fastenv on a host too busy to reply (FIXTURE,
    // [`Fastenv::stall`]).
    let stall = dir.join("stall");
    std::thread::spawn(move || {
        fastenv::socket_grant::enable_passcred(&listener).unwrap();
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let (me, stall) = (Arc::clone(&serving), stall.clone());
            std::thread::spawn(move || {
                while stall.exists() {
                    std::thread::sleep(Duration::from_millis(50));
                }
                let _ = me.serve_connection(stream);
            });
        }
    });
    // Where `wire_serve::operator_socket` puts it for a `state_dir` of `<dir>/op`.
    let operator = dir.join("op").join("operator").join("operator.sock");
    let listener = watcher_token::bind(&operator).unwrap();
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = watcher_token::serve(listener, serving, BTreeSet::from([WATCHER.to_owned()]));
    });
    watcher_token::write_token_file(&dir.join("orchestrator.token"), &lifecycle.token).unwrap();
    watcher_token::write_token_file(&dir.join("orchestrator-attest.token"), &attest.token).unwrap();
    // Serve until the test closes stdin or ends.
    let mut sink = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut sink);
    std::process::exit(0);
}

/// fastenv, running as its own process.
struct Fastenv {
    dir: tempfile::TempDir,
    child: Child,
    sock: PathBuf,
    operator: PathBuf,
    lifecycle: String,
    /// The orchestrator's `attest`, `attest_snapshot` and `present_receipt`.
    attest: FastenvSource,
    key_file: PathBuf,
}

impl Drop for Fastenv {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_token(p: &Path) -> Option<String> {
    let t = std::fs::read_to_string(p).ok()?;
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

fn fastenv(tag: &str) -> Fastenv {
    let dir = private_dir(&format!("fe-{tag}"));
    // CCSD's receipt issuer key, as `ccsd-ctl receipt-key create` writes it.
    let signer = ReceiptSigner::generate().unwrap();
    let key_file = dir.path().join("receipt.key");
    private_write(&key_file, &signer.to_key_text());
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "fastenv_token_refresh_fastenv_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("CCSD_TR_FASTENV_DIR", dir.path())
        .env("CCSD_TR_RECEIPT_PUBLIC", hex(&signer.public_key()))
        .env("CCSD_TR_CLIENT_PID", std::process::id().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("start fastenv");
    let mut fe = Fastenv {
        sock: dir.path().join("fastenv.sock"),
        operator: dir.path().join("op").join("operator").join("operator.sock"),
        lifecycle: String::new(),
        attest: FastenvSource::without_token(dir.path().join("fastenv.sock"), system_clock()),
        key_file,
        dir,
        child,
    };
    let (lc, at) = (
        fe.dir.path().join("orchestrator.token"),
        fe.dir.path().join("orchestrator-attest.token"),
    );
    wait_for("fastenv serves", 60, || {
        read_token(&lc).is_some() && read_token(&at).is_some() && fe.operator.exists()
    });
    fe.lifecycle = read_token(&lc).unwrap();
    fe.attest.set_token(read_token(&at).unwrap());
    assert_ne!(fe.child.id(), std::process::id());
    fe
}

impl Fastenv {
    /// One lifecycle request over fastenv's version 1 wire.
    fn call(&self, service: &str, n: u64, inc: Option<&str>, body: Value) -> Value {
        let mut req = json!({
            "protocol": 1,
            "token": self.lifecycle,
            "session": uuid(1),
            "request": uuid(n),
            "scope": {"deployment_id": DEPLOYMENT, "service_id": service},
            "expected_generation": 1,
            "body": body,
        });
        if let Some(i) = inc {
            req["incarnation"] = json!(i);
        }
        if body["op"] == json!("create") {
            req.as_object_mut().unwrap().remove("expected_generation");
        }
        let s = UnixStream::connect(&self.sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        let mut w = s.try_clone().unwrap();
        writeln!(w, "{req}").unwrap();
        let mut out = String::new();
        BufReader::new(s.take(1 << 20)).read_line(&mut out).unwrap();
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("reply {out:?}: {e}"))
    }

    /// Creates and prepares one `ccsd-proxy` service: its job is held.
    /// Returns the incarnation.
    fn prepare(&self, service: &str, base: u64) -> String {
        let spec = ServiceSpec {
            image: ImageRef {
                repository: "acme/render".into(),
                digest: digest(),
            },
            command: vec!["/bin/sh".into(), "-c".into(), "exec sleep 600".into()],
            env: BTreeMap::new(),
            network: NetworkSpec::default(),
            limits: Limits {
                memory_bytes: Some(256 << 20),
                cpus: Some(1.0),
                pids: Some(64),
                disk_bytes: Some(64 << 20),
                wall_clock_secs: Some(0),
            },
            tier: "grant".into(),
            profile: fastenv::conformance::CORE_PROFILE.into(),
            credentials: Credentials {
                mode: "ccsd-proxy".into(),
            },
            volumes: vec![],
            files: vec![],
            readiness: None,
            incarnation_env: None,
            image_user: None,
        };
        let r = self.call(service, base, None, json!({"op": "create", "spec": spec}));
        assert_eq!(r["ok"], json!(true), "create: {r}");
        let r = self.call(service, base + 1, None, json!({"op": "prepare"}));
        assert_eq!(r["ok"], json!(true), "prepare: {r}");
        r["result"]["result"]["incarnation"]
            .as_str()
            .unwrap_or_else(|| panic!("{r}"))
            .to_owned()
    }

    fn stop(&self, service: &str, n: u64, inc: &str) {
        let r = self.call(
            service,
            n,
            Some(inc),
            json!({"op": "stop", "grace_secs": 1}),
        );
        assert_eq!(r["ok"], json!(true), "stop: {r}");
    }

    /// The caller's step 6, over the wire: present the receipt, then activate.
    fn activate(&self, service: &str, n: u64, inc: &str, r: &ActivationReceipt) {
        self.attest.present_receipt(r).expect("present the receipt");
        let r = self.call(service, n, Some(inc), json!({"op": "activate"}));
        assert_eq!(r["ok"], json!(true), "activate: {r}");
    }

    /// While `on`, fastenv takes each connection to its version 1 socket and
    /// answers nothing until it is off again. The operator socket still serves.
    fn stall(&self, on: bool) {
        let flag = self.dir.path().join("stall");
        if on {
            std::fs::write(&flag, "").unwrap();
        } else {
            std::fs::remove_file(&flag).unwrap();
        }
    }

    /// The operator: `fastenv issue-watcher-token --pid PID --out FILE`.
    fn issue(&self, pid: u32, ttl_secs: u64, out: &Path) -> u64 {
        let t = watcher_token::request(
            &self.operator,
            &IssueRequest {
                principal: WATCHER.into(),
                pid,
                ops: WATCHER_OPS.iter().map(|s| s.to_string()).collect(),
                ttl_secs: Some(ttl_secs),
            },
        )
        .expect("the operator socket issued");
        watcher_token::write_token_file(out, &t.token).unwrap();
        t.expires_ms / 1000
    }
}

/// Issues the watcher's next token every `every` to `pid`, written to `out`,
/// until dropped. Counts what it issued.
struct Refresher {
    stop: Arc<AtomicBool>,
    issued: Arc<AtomicU32>,
    /// One line per issue: when it was asked for, issued and written, in ms.
    events: Arc<Mutex<Vec<String>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Refresher {
    fn start(fe: &Fastenv, pid: u32, ttl: u64, every: Duration, out: PathBuf) -> Refresher {
        let stop = Arc::new(AtomicBool::new(false));
        let issued = Arc::new(AtomicU32::new(0));
        let operator = fe.operator.clone();
        let (flag, count) = (Arc::clone(&stop), Arc::clone(&issued));
        let events = Arc::new(Mutex::new(Vec::new()));
        let ev = Arc::clone(&events);
        let handle = std::thread::spawn(move || {
            let mut next = Instant::now() + every;
            while !flag.load(Ordering::SeqCst) {
                if Instant::now() >= next {
                    let asked = now_ms();
                    let t = watcher_token::request(
                        &operator,
                        &IssueRequest {
                            principal: WATCHER.into(),
                            pid,
                            ops: WATCHER_OPS.iter().map(|s| s.to_string()).collect(),
                            ttl_secs: Some(ttl),
                        },
                    )
                    .expect("the operator socket issued");
                    let got = now_ms();
                    watcher_token::write_token_file(&out, &t.token).unwrap();
                    let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                    ev.lock().unwrap().push(format!(
                        "{} refresher: token {n} asked {asked} issued {got} written",
                        now_ms()
                    ));
                    next += every;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        Refresher {
            stop,
            issued,
            events,
            handle: Some(handle),
        }
    }

    fn issued(&self) -> u32 {
        self.issued.load(Ordering::SeqCst)
    }

    /// Stops issuing and returns how many tokens were written. The count is
    /// read after the thread ends, so an issue in flight is counted: one
    /// takes up to seconds, and reading before the join missed it
    /// (`ccsd-fastenv-token-refresh-fails-on-main`).
    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    fn finish(&mut self) -> u32 {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            h.join().expect("the refresher thread");
        }
        self.issued()
    }
}

impl Drop for Refresher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ---- the shipped ccsd ----------------------------------------------------------

struct Ccsd {
    _dirs: Vec<tempfile::TempDir>,
    child: Child,
    socket: PathBuf,
    stderr: Arc<Mutex<String>>,
    /// Each stderr line with the wall clock in ms when the test read it.
    stamped: Arc<Mutex<Vec<String>>>,
    token_file: PathBuf,
    endpoint: PathBuf,
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Starts the shipped `ccsd` on a created store with fastenv enrolled from a
/// token file that holds only a placeholder (ccsd's pid is not known yet),
/// the database workload configured for the fastenv service [`SERVICE`],
/// then applies a policy and imports the password over its socket.
fn ccsd(tag: &str, fe: &Fastenv) -> Ccsd {
    let d = private_dir(&format!("ccsd-{tag}"));
    let endpoint_dir = private_dir(&format!("ep-{tag}"));
    let token_file = d.path().join("fastenv.token");
    private_write(&token_file, "placeholder-until-the-operator-issues\n");
    let enrollment = d.path().join("fastenv.json");
    std::fs::write(
        &enrollment,
        json!({
            "socket": fe.sock,
            "peer_uid": me(),
            "token_file": token_file,
            "receipt_key_file": fe.key_file,
            "domain": DOMAIN,
            "audience": AUDIENCE,
            "issuer_id": hex(&ISSUER),
            "key_epoch": 3,
        })
        .to_string(),
    )
    .unwrap();
    let workload = d.path().join("workload.json");
    std::fs::write(
        &workload,
        json!({
            "workload": "app",
            "workload_uid": me(),
            "broker_uid": me(),
            "socket_dir": endpoint_dir.path(),
            "socket_number": SOCKET_NUMBER,
            "upstream": upstream(),
            "path": PATH,
            "database": DATABASE,
            "role": ROLE,
            "scopes": [SCOPE],
            "fastenv_service": SERVICE,
        })
        .to_string(),
    )
    .unwrap();
    let socket = d.path().join("core.sock");
    let uid = me().to_string();
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .arg("--socket")
        .arg(&socket)
        .args(["--allow-uid", &uid, "--test-software-seal", "--store"])
        .arg(d.path().join("store"))
        .args(["--create-store", "--admin", &uid, "--responder", &uid])
        .args(["--pg-broker", &format!("{uid}={PROVIDER}")])
        .arg("--pg-workload")
        .arg(&workload)
        .arg("--pg-broker-bin")
        .arg(
            &*std::env::var("CARGO_BIN_EXE_ccsd-pg-broker")
                .unwrap()
                .leak(),
        )
        .arg("--fastenv")
        .arg(&enrollment)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start ccsd");
    let stderr = Arc::new(Mutex::new(String::new()));
    let mut reader = BufReader::new(child.stderr.take().unwrap());
    let sink = Arc::clone(&stderr);
    let stamped = Arc::new(Mutex::new(Vec::new()));
    let stamps = Arc::clone(&stamped);
    std::thread::spawn(move || {
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            stamps
                .lock()
                .unwrap()
                .push(format!("{} ccsd: {}", now_ms(), line.trim_end()));
            sink.lock().unwrap().push_str(&line);
            line.clear();
        }
    });
    let endpoint = endpoint_dir
        .path()
        .join(format!(".s.PGSQL.{SOCKET_NUMBER}"));
    let c = Ccsd {
        _dirs: vec![d, endpoint_dir],
        child,
        socket,
        stderr,
        stamped,
        token_file,
        endpoint,
    };
    wait_for("ccsd listens", LISTEN_WAIT.as_secs(), || {
        c.stderr().contains("listening on")
    });
    let err = c.stderr();
    assert!(err.contains("and an enrolled fastenv watcher"), "{err}");
    assert!(
        err.contains(&format!(
            "token_file holds no fastenv token yet; the watcher binds nothing through it \
             until the operator writes one issued to pid {}",
            c.pid()
        )),
        "{err}"
    );

    let store_id = {
        let line = err
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {err}"));
        let id = line.rsplit(' ').next().unwrap();
        <[u8; 16]>::try_from(::hex::decode(id).unwrap()).unwrap()
    };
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
    c.ok(Message::PolicyApply {
        policy: policy.encode(),
    });
    c.ok(Message::VaultInit);
    c.ok(Message::VaultImport {
        owner_uid: me(),
        path: PATH.into(),
        tier: 1,
        provider: PROVIDER.into(),
        material: pg().password.as_bytes().to_vec(),
    });
    c
}

impl Ccsd {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn stamped(&self) -> Vec<String> {
        self.stamped.lock().unwrap().clone()
    }

    fn adopted(&self) -> usize {
        self.stderr()
            .matches("adopted the new watcher token")
            .count()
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

    /// Stops ccsd with SIGTERM and returns its stderr.
    fn stop(mut self) -> String {
        // SAFETY: SIGTERM to the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "ccsd did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = self.child.wait().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let err = self.stderr();
        assert!(status.success(), "ccsd exited {status}: {err}");
        assert!(err.contains("store closed cleanly"), "{err}");
        err
    }
}

/// Prepares `service` in fastenv over the wire, then [`bind`]s it. Returns
/// the session, when it was bound and the incarnation.
fn deploy(fe: &Fastenv, c: &Ccsd, service: &str, base: u64) -> ([u8; 16], u64, String) {
    let inc = fe.prepare(service, base);
    bind(fe, c, service, base, inc)
}

/// Reads the prepared record of `inc` over the wire, prepares and binds the
/// session through ccsd's watcher (wire type 67) and activates with the
/// receipt. Returns the session, when it was bound and the incarnation.
fn bind(fe: &Fastenv, c: &Ccsd, service: &str, base: u64, inc: String) -> ([u8; 16], u64, String) {
    let inc_id: [u8; 16] = ::hex::decode(inc.replace('-', ""))
        .unwrap()
        .try_into()
        .unwrap();
    let rec = fe.attest.attest(&inc_id).expect("attest over the wire");
    let session = match c.ok(Message::SessionPrepare {
        service_id: rec.service_id,
        incarnation_id: rec.incarnation_id,
        nonce: rec.nonce,
        digest: rec.digest,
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
    let bound_at = now();
    let receipt = match c.call(Message::WatcherSessionBind {
        session_id: session,
        domain: rec.domain.clone(),
        deployment: rec.deployment.clone(),
        service_id: rec.service_id,
        generation: rec.generation,
        incarnation_id: rec.incarnation_id,
        digest: rec.digest,
        nonce: rec.nonce,
    }) {
        Message::ActivationReceipt(w) => ActivationReceipt::from_wire(&w),
        other => panic!("watcher bind: {other:?}\n{}", c.stderr()),
    };
    assert_eq!(receipt.body.session_id, session);
    assert_eq!(receipt.body.incarnation_id, rec.incarnation_id);
    fe.activate(service, base + 2, &inc, &receipt);
    (session, bound_at, inc)
}

/// The operator issues ccsd's first token after ccsd started, to its pid,
/// and ccsd adopts it. Returns when the token ends, in seconds.
fn first_token(fe: &Fastenv, c: &Ccsd, ttl: u64) -> u64 {
    let exp = fe.issue(c.pid(), ttl, &c.token_file);
    wait_for_or(
        "ccsd adopts its first token",
        15,
        || c.adopted() == 1,
        || c.stamped().join("\n"),
    );
    exp
}

// ---- a minimal workload client, with no password ------------------------------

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

/// A new connection that runs one query as the role.
fn fresh_query(endpoint: &Path) -> Result<(), String> {
    let mut c = Client::connect(endpoint)?;
    let rows = c.query("select current_user")?;
    if rows != vec![ROLE.to_string()] {
        return Err(format!("unexpected rows {rows:?}"));
    }
    Ok(())
}

/// Connects through `endpoint` until the supervised broker serves.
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

/// Opens a new connection every 2 s until one is refused, within `secs`.
/// Returns when access ended.
fn access_ends_within(endpoint: &Path, secs: u64) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let t = now();
        if fresh_query(endpoint).is_err() {
            return t;
        }
        assert!(
            Instant::now() < deadline,
            "access did not end within {secs} s"
        );
        std::thread::sleep(Duration::from_secs(2));
    }
}

// ---- the tests ----------------------------------------------------------------

#[test]
fn the_shipped_ccsd_renews_from_a_separate_fastenv_across_token_refreshes_and_loses_access_after_revoke(
) {
    let fe = fastenv("long");
    let c = ccsd("long", &fe);
    first_token(&fe, &c, REFRESH_TTL_SECS);
    // The operator issues the next token before each one ends, to ccsd's pid,
    // into the file ccsd reads.
    let mut refresher = Refresher::start(
        &fe,
        c.pid(),
        REFRESH_TTL_SECS,
        REFRESH_EVERY,
        c.token_file.clone(),
    );
    let (session, bound_at, inc) = deploy(&fe, &c, SERVICE, 10);
    // A second deployed service with no database.
    let (_, _, inc_b) = deploy(&fe, &c, "render-b", 20);

    let mut held = connect_when_served(&c.endpoint);
    assert_eq!(
        held.query("select current_user").unwrap(),
        vec![ROLE.to_string()]
    );
    // Minutes of access, several token lifetimes: the held connection queries
    // every 5 s, and a new connection opens every 10 s.
    let start = Instant::now();
    let mut opened = 0;
    let mut round = 0u64;
    while start.elapsed() < HOLD {
        let at = now() - bound_at;
        held.query("select 1").unwrap_or_else(|e| {
            panic!("the held connection failed at +{at} s: {e}\n{}", c.stderr())
        });
        round += 1;
        if round.is_multiple_of(2) {
            fresh_query(&c.endpoint).unwrap_or_else(|e| {
                panic!("a new connection failed at +{at} s: {e}\n{}", c.stderr())
            });
            opened += 1;
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    assert!(opened >= 12, "opened {opened} new connections");
    let issued = refresher.finish();
    // Well past one token's life: every token the operator issued was adopted.
    assert!(
        u64::from(issued) * REFRESH_EVERY.as_secs() >= HOLD.as_secs() - REFRESH_EVERY.as_secs(),
        "the operator issued {issued} tokens"
    );
    let finished = now_ms();
    wait_for_or(
        "ccsd adopts the last token",
        5,
        || c.adopted() == 1 + issued as usize,
        || {
            let mut t = refresher.events();
            t.extend(c.stamped());
            t.sort();
            format!(
                "finished {finished}, issued {issued}, adopted {}\n{}",
                c.adopted(),
                t.join("\n")
            )
        },
    );
    {
        let mut t = refresher.events();
        t.extend(c.stamped());
        t.sort();
        eprintln!("TIMELINE finished {finished}\n{}", t.join("\n"));
    }
    drop(refresher);
    let err = c.stderr();
    assert!(!err.contains("refused the new watcher token"), "{err}");
    assert!(!err.contains("the watcher token ended"), "{err}");

    // A responder revokes the session over the socket.
    match c.call(Message::SessionDeny {
        scope_kind: 2,
        scope_id: session.to_vec(),
    }) {
        Message::ControlOk => {}
        other => panic!("deny: {other:?}"),
    }
    let refused = fresh_query(&c.endpoint).expect_err("a new connection after revoke");
    assert!(!refused.is_empty());
    let deadline = Instant::now() + Duration::from_secs(15);
    while held.query("select 1").is_ok() {
        assert!(
            Instant::now() < deadline,
            "the held connection outlived revoke"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    std::thread::sleep(Duration::from_secs(25));
    assert!(fresh_query(&c.endpoint).is_err(), "connected after revoke");
    fe.stop(SERVICE, 30, &inc);
    fe.stop("render-b", 31, &inc_b);
    let err = c.stop();
    assert!(!err.contains(&pg().password), "{err}");
}

/// The operator issues every 10 s exactly as above, but into a file ccsd does
/// not read: ccsd keeps the start token, as it did before this feature, and
/// access ends within one session bound of that token's end.
#[test]
fn defeat_run_without_the_reread_access_ends_when_the_start_token_ends() {
    let fe = fastenv("noreread");
    let c = ccsd("noreread", &fe);
    let ttl = 30;
    // The job is forked and held at the barrier before the short token is
    // issued: that needs no token of ccsd's, and on a busy host it outlasted
    // the token, so the bind found none (`ccsd-fastenv-token-refresh-fails-on-main`).
    let prepared = fe.prepare(SERVICE, 10);
    let token_end = first_token(&fe, &c, ttl);
    let elsewhere = c.token_file.with_extension("unread");
    let refresher = Refresher::start(&fe, c.pid(), ttl, Duration::from_secs(10), elsewhere);
    let (_, bound_at, inc) = bind(&fe, &c, SERVICE, 10, prepared);
    let mut held = connect_when_served(&c.endpoint);
    held.query("select 1").unwrap();

    let lost_at = access_ends_within(&c.endpoint, 150);
    assert!(refresher.issued() >= 3, "the operator kept issuing");
    drop(refresher);
    assert!(
        lost_at <= token_end + 60 + 5,
        "access lasted {} s past the token's end",
        lost_at as i64 - token_end as i64
    );
    assert!(
        lost_at > token_end,
        "access ended {} s after bind, before the token ended",
        lost_at - bound_at
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while held.query("select 1").is_ok() {
        assert!(Instant::now() < deadline, "the held connection survived");
        std::thread::sleep(Duration::from_millis(250));
    }
    let err = c.stderr();
    assert_eq!(c.adopted(), 1, "{err}");
    assert!(err.contains("the watcher token ended"), "{err}");
    fe.stop(SERVICE, 30, &inc);
    c.stop();
}

/// The operator issues a token to another process of the same UID and writes
/// it where ccsd reads. ccsd presents it once, fastenv refuses it, and ccsd
/// never adopts it. Issuing it replaced the watcher principal's enrollment in
/// fastenv, so ccsd's own token is refused too: renewal stops and access ends
/// within one session bound.
#[test]
fn defeat_run_a_token_issued_to_another_process_is_refused_and_access_ends() {
    let fe = fastenv("otherpid");
    let c = ccsd("otherpid", &fe);
    first_token(&fe, &c, 600);
    let (_, _, inc) = deploy(&fe, &c, SERVICE, 10);
    let mut held = connect_when_served(&c.endpoint);
    held.query("select 1").unwrap();
    fresh_query(&c.endpoint).unwrap();

    let mut other = Command::new("sleep")
        .arg("600")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let swapped_at = now();
    fe.issue(other.id(), 600, &c.token_file);
    wait_for_or(
        "ccsd refuses the other process's token",
        15,
        || c.stderr().contains("refused the new watcher token"),
        || c.stamped().join("\n"),
    );
    let err = c.stderr();
    assert!(
        err.contains("fastenv refused it") && err.contains("issued to another process"),
        "{err}"
    );
    assert_eq!(c.adopted(), 1, "{err}");

    let lost_at = access_ends_within(&c.endpoint, 120);
    assert!(
        lost_at <= swapped_at + 60 + 25,
        "access lasted {} s past the swap",
        lost_at - swapped_at
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while held.query("select 1").is_ok() {
        assert!(Instant::now() < deadline, "the held connection survived");
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(c.adopted(), 1, "{}", c.stderr());
    let _ = other.kill();
    let _ = other.wait();
    fe.stop(SERVICE, 30, &inc);
    c.stop();
}

/// The operator writes a new token while fastenv does not answer ccsd's
/// probe within its call timeout, as on a host too busy to reply
/// (`ccsd-fastenv-token-refresh-still-fails-one-in-three`). fastenv judged
/// nothing, so ccsd keeps its token, says so once, and presents the new one
/// again until fastenv answers: then it is adopted, never refused. Before the
/// fix ccsd judged the token on the timeout, refused it as `unavailable` and
/// never presented it again, so the long test's count of adopted tokens fell
/// one short. Defeat run: judge an unanswered token, and this test fails at
/// "ccsd adopts the token fastenv did not answer for".
#[test]
fn a_token_presented_while_fastenv_does_not_answer_is_adopted_once_it_does() {
    let fe = fastenv("stall");
    let c = ccsd("stall", &fe);
    first_token(&fe, &c, 600);
    let (_, _, inc) = deploy(&fe, &c, SERVICE, 10);
    let mut held = connect_when_served(&c.endpoint);
    held.query("select 1").unwrap();

    fe.stall(true);
    fe.issue(c.pid(), 600, &c.token_file);
    // ccsd presents the new token, and the probe times out.
    wait_for_or(
        "ccsd's probe of the new token times out",
        30,
        || {
            let err = c.stderr();
            err.contains("fastenv did not answer") || err.contains("refused the new watcher token")
        },
        || c.stamped().join("\n"),
    );
    // Long enough for a second probe to go unanswered too.
    std::thread::sleep(Duration::from_secs(7));
    assert_eq!(c.adopted(), 1, "{}", c.stderr());
    fe.stall(false);
    wait_for_or(
        "ccsd adopts the token fastenv did not answer for",
        15,
        || c.adopted() == 2,
        || c.stamped().join("\n"),
    );
    let err = c.stderr();
    assert!(!err.contains("refused the new watcher token"), "{err}");
    assert_eq!(err.matches("fastenv did not answer").count(), 1, "{err}");
    // Access went on: a new connection opens and the held one works.
    fresh_query(&c.endpoint).unwrap_or_else(|e| panic!("{e}\n{}", c.stderr()));
    held.query("select 1").unwrap();
    fe.stop(SERVICE, 30, &inc);
    c.stop();
}
