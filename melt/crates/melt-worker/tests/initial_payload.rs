//! A worker that starts with its first task in hand (feature `melt-initial-task-payload-at-launch`,
//! `docs/design/scheduler.md`, "Initial task payload at launch").
//!
//! Evidence class: ADVISORY, developer host. What is real: Postgres (`melt_runtime::testpg`), a real
//! `WorkerApiServer` on mutual-TLS QUIC with the real queue behind it, the pre-claim
//! (`WorkerApiHandler::preclaim_for_launch`), and a real worker process (this test binary re-executed with
//! `MELT_INITIAL_CHILD=1`) that reads `MELT_INITIAL_TASK`, holds no database credential, and runs the real
//! `melt_worker::Worker` over `QuicWorkerApi`. What is NOT real: the launch. The parent spawns the worker process
//! itself where the scheduler's `NativeLauncher` would start it through the fastenv provider, so no fastenv server,
//! cgroup, namespace or VM ran, and nothing here is a Firecracker or KVM measurement. The launcher half is covered
//! in `melt-runtime/tests/scheduler_launcher.rs` against a provider double.
//!
//! Covered: no column change and no database variable in the child's environment, the three bound cases, zero
//! `worker.claim` calls for the first task, the same process running a second and a third task (one of them parked
//! and woken) through the normal path, a worker that ignores the payload, a worker killed before its first heartbeat,
//! the defeat run (the launch payload dropped, so the worker claims and the zero-claim case fails), and the timing
//! of time to first useful work for both paths over 20 paired runs.

use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use melt_core::{Config, Redacted};
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{WorkerApiHandler, WorkerApiServer, WorkerBinding};
use melt_queue::payload::{PayloadKey, PayloadSource, SinkError, StoredPayload};
use melt_queue::{apply, NewTask, Queue};
use melt_quic::{Identity, Trust};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_worker::transport::{QuicWorkerApi, WorkerScope};
use melt_worker::{
    Cancel, Handler, InitialTask, Outcome, PayloadOut, Shutdown, Task, Worker, WorkerConfig,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const TENANT: &str = "tenant_a";
const AGENT: &str = "coder";

fn scratch(prefix: &str) -> PathBuf {
    let parent = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("tmp")))
        .unwrap_or_else(std::env::temp_dir);
    let dir = parent.join(format!(
        "{prefix}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn openssl(dir: &Path, args: &[&str]) {
    let out = Command::new("openssl")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("openssl runs");
    assert!(
        out.status.success(),
        "openssl {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Cert {
    cert_path: PathBuf,
    key_path: PathBuf,
    identity: Identity,
    fingerprint: String,
}

struct Pki {
    dir: PathBuf,
}

impl Pki {
    fn new(root: &Path) -> Pki {
        let dir = root.join("pki");
        std::fs::create_dir_all(&dir).unwrap();
        openssl(
            &dir,
            &[
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-keyout",
                "ca.key",
                "-out",
                "ca.pem",
                "-days",
                "2",
                "-subj",
                "/CN=melt-worker-initial-ca",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-addext",
                "keyUsage=critical,keyCertSign",
            ],
        );
        std::fs::write(
            dir.join("ext.cnf"),
            "subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n",
        )
        .unwrap();
        Pki { dir }
    }

    fn ca_path(&self) -> PathBuf {
        self.dir.join("ca.pem")
    }

    fn trust(&self) -> Trust {
        Trust::from_ca_pem(&std::fs::read(self.ca_path()).unwrap()).unwrap()
    }

    fn issue(&self, name: &str) -> Cert {
        let (key, csr, pem) = (
            format!("{name}.key"),
            format!("{name}.csr"),
            format!("{name}.pem"),
        );
        openssl(
            &self.dir,
            &[
                "req",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-keyout",
                &key,
                "-out",
                &csr,
                "-subj",
                &format!("/CN={name}"),
            ],
        );
        openssl(
            &self.dir,
            &[
                "x509",
                "-req",
                "-in",
                &csr,
                "-CA",
                "ca.pem",
                "-CAkey",
                "ca.key",
                "-CAcreateserial",
                "-out",
                &pem,
                "-days",
                "2",
                "-extfile",
                "ext.cnf",
            ],
        );
        let (cert_path, key_path) = (self.dir.join(&pem), self.dir.join(&key));
        let identity = Identity::from_pem(
            &std::fs::read(&cert_path).unwrap(),
            &std::fs::read(&key_path).unwrap(),
        )
        .unwrap();
        let fingerprint = identity.fingerprint();
        Cert {
            cert_path,
            key_path,
            identity,
            fingerprint,
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// `len` deterministic bytes.
fn payload_bytes(len: usize, seed: u64) -> Vec<u8> {
    (0..len as u64)
        .map(|i| ((i ^ seed).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 29) as u8)
        .collect()
}

/// A payload source with one entry per task id.
#[derive(Default)]
struct MemSource(Mutex<std::collections::HashMap<String, Vec<u8>>>);

impl MemSource {
    fn put(&self, task: &str, bytes: Vec<u8>) {
        self.0.lock().unwrap().insert(task.into(), bytes);
    }
}

impl PayloadSource for MemSource {
    fn open(&self, key: &PayloadKey) -> Result<Option<StoredPayload>, SinkError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(&key.task_id)
            .map(|b| StoredPayload {
                length: b.len() as u64,
                sha256: sha_hex(b),
                body: Box::new(std::io::Cursor::new(b.clone())),
            }))
    }
}

fn opts(host: &str, port: u16, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: host.into(),
        port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

/// The tests of this file run one at a time: the timing test compares two launch paths by wall clock, and another
/// test spawning workers beside it would be noise in both medians.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|p| p.into_inner())
}

fn until(what: &str, timeout: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// Postgres with the queue schema, an API server in this process with a payload source and wake support, a PKI,
/// and a scratch directory.
struct Env {
    pg: Scope,
    dir: PathBuf,
    pki: Pki,
    queue: Arc<Queue>,
    audit: AuditLog,
    handler: Arc<WorkerApiHandler>,
    server: WorkerApiServer,
    source: Arc<MemSource>,
}

impl Env {
    fn new(prefix: &str) -> Env {
        let pg = shared().scope();
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(pg.host, pg.port, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        apply(
            &mut Connection::connect(&opts(
                pg.host,
                pg.port,
                USER,
                &pg.password,
                &pg.name("superfield_app"),
            ))
            .unwrap(),
        )
        .unwrap();
        apply_audit(
            &mut Connection::connect(&opts(
                pg.host,
                pg.port,
                USER,
                &pg.password,
                &pg.name("superfield_audit"),
            ))
            .unwrap(),
        )
        .unwrap();
        let app = || {
            opts(
                pg.host,
                pg.port,
                &pg.name("app_rw"),
                "pw",
                &pg.name("superfield_app"),
            )
        };
        let queue = Arc::new(Queue::new(Pool::new(app(), 8)));
        let audit = AuditLog::new(
            Pool::new(
                opts(
                    pg.host,
                    pg.port,
                    &pg.name("audit_w"),
                    "pw",
                    &pg.name("superfield_audit"),
                ),
                2,
            ),
            Arc::new(Kms::new(vec![(1, [3u8; 32])]).unwrap()),
        );
        let dir = scratch(prefix);
        let pki = Pki::new(&dir);
        let listen = app();
        let handler =
            WorkerApiHandler::with_listen_connector(Arc::clone(&queue), None, move || {
                Connection::connect(&listen)
            });
        let source = Arc::new(MemSource::default());
        handler.set_payload_source(Arc::clone(&source) as Arc<dyn PayloadSource>);
        let server = WorkerApiServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &pki.issue("api-server").identity,
            &pki.trust(),
            Arc::clone(&handler),
        )
        .unwrap();
        Env {
            pg,
            dir,
            pki,
            queue,
            audit,
            handler,
            server,
            source,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.server.local_addr()
    }

    fn admin(&self) -> Connection {
        Connection::connect(&opts(
            self.pg.host,
            self.pg.port,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
    }

    /// Enqueue one task of `job_type` with a payload of `len` bytes in the source. Returns its id.
    fn enqueue(&self, key: &str, job_type: &str, len: usize) -> String {
        let id = self
            .queue
            .enqueue(&NewTask::new(
                AGENT,
                job_type,
                &json!({ "doc_id": key }),
                key,
            ))
            .unwrap()
            .id;
        self.source.put(&id, payload_bytes(len, len as u64));
        id
    }

    fn row(&self, id: &str) -> (String, u32, u32) {
        let r = self
            .admin()
            .query(
                &format!("select status, attempts::text, failures::text from task_queue where id = '{id}'::uuid"),
                &[],
            )
            .unwrap();
        let row = &r.rows[0];
        (
            row[0].clone().unwrap(),
            row[1].as_deref().unwrap().parse().unwrap(),
            row[2].as_deref().unwrap().parse().unwrap(),
        )
    }

    fn columns(&self) -> Vec<String> {
        self.admin()
            .query(
                "select column_name || ':' || data_type || ':' || is_nullable from information_schema.columns where table_name = 'task_queue' order by ordinal_position",
                &[],
            )
            .unwrap()
            .rows
            .into_iter()
            .map(|r| r[0].clone().unwrap())
            .collect()
    }

    fn enroll(&self, cert: &Cert, worker: &str, incarnation: &str) {
        self.handler.enroll_worker(
            cert.fingerprint.clone(),
            WorkerBinding {
                tenant: TENANT.into(),
                agent_type: AGENT.into(),
                worker_id: worker.into(),
                incarnation: incarnation.into(),
            },
        );
    }

    fn preclaim(&self, worker: &str, lease: u32) -> melt_queue::api::LaunchBundle {
        self.handler
            .preclaim_for_launch(TENANT, AGENT, worker, "document", lease)
            .unwrap_or_else(|e| panic!("pre-claim refused: {}", e.name()))
    }

    /// Return every expired claim to the queue until `stop` is set (the API server's own sweep is the app's).
    fn sweeper(&self, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<usize> {
        let (queue, audit_opts, kms) = (
            Arc::clone(&self.queue),
            opts(
                self.pg.host,
                self.pg.port,
                &self.pg.name("audit_w"),
                "pw",
                &self.pg.name("superfield_audit"),
            ),
            Arc::new(Kms::new(vec![(1, [3u8; 32])]).unwrap()),
        );
        std::thread::spawn(move || {
            let audit = AuditLog::new(Pool::new(audit_opts, 2), kms);
            let mut requeued = 0;
            while !stop.load(Ordering::SeqCst) {
                requeued += queue.sweep(&audit).unwrap().requeued;
                std::thread::sleep(Duration::from_millis(200));
            }
            requeued
        })
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.server.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ---- the worker process ---------------------------------------------------------------------------------------

/// What one handler did, appended as one JSON line to the child's output file.
struct ChildHandler {
    out: PathBuf,
    hold: Option<PathBuf>,
    want: usize,
    seen: AtomicUsize,
    done: AtomicUsize,
    parked_once: AtomicBool,
    stop: Shutdown,
}

impl ChildHandler {
    fn line(&self, v: Value) {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.out)
            .unwrap();
        f.write_all(format!("{v}\n").as_bytes()).unwrap();
    }
}

impl Handler for ChildHandler {
    fn handle(&self, _: &Task) -> Outcome {
        Outcome::Terminal("this handler needs the task run output".into())
    }

    fn handle_with_output(&self, task: &Task, _cancel: &Cancel, out: &PayloadOut<'_>) -> Outcome {
        let n = self.seen.fetch_add(1, Ordering::SeqCst);
        let mut line = json!({
            "event": "handler",
            "pid": std::process::id(),
            "task": task.id,
            "job_type": task.job_type,
            "attempt": task.attempt,
            "ts_ns": now_ns().to_string(),
            "initial": out.initial_payload().is_some(),
        });
        if let Some(initial) = out.initial_payload() {
            let mut got = Vec::new();
            line["payload"] = match out.read_initial_payload(&mut got) {
                Some(Ok(r)) => json!({
                    "inline": initial.inline().is_some(),
                    "len": got.len(),
                    "declared_len": initial.length,
                    "sha_ok": sha_hex(&got) == initial.sha256 && r.sha256 == initial.sha256,
                    "name": initial.name,
                }),
                Some(Err(e)) => json!({ "error": format!("{e:?}") }),
                None => Value::Null,
            };
        }
        self.line(line);
        if let (Some(hold), 0) = (&self.hold, n) {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !hold.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        if task.job_type == "park_once" && !self.parked_once.swap(true, Ordering::SeqCst) {
            return Outcome::Parked {
                wake_after: Duration::from_secs(1),
            };
        }
        if self.done.fetch_add(1, Ordering::SeqCst) + 1 >= self.want {
            let stop = self.stop.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                stop.trigger();
            });
        }
        Outcome::Done(task.id.clone().into_bytes())
    }
}

/// The worker process: reads its settings from its environment, refuses any database setting, reads
/// `MELT_INITIAL_TASK`, and runs the real worker until `MELT_CHILD_WANT` tasks are done. Runs when the test binary
/// is spawned with `MELT_INITIAL_CHILD=1`.
#[test]
fn child_initial_worker_entrypoint() {
    if std::env::var("MELT_INITIAL_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k}"));
    let all = Config::from_env();
    let cfg = match WorkerConfig::from_config(&all) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("worker config refused startup: {e}");
            std::process::exit(42);
        }
    };
    let initial = if std::env::var("MELT_CHILD_IGNORE_INITIAL").ok().as_deref() == Some("1") {
        None
    } else {
        InitialTask::from_config(&all).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(43)
        })
    };
    let stop = Shutdown::new();
    let handler = Arc::new(ChildHandler {
        out: PathBuf::from(env("MELT_CHILD_OUT")),
        hold: std::env::var("MELT_CHILD_HOLD").ok().map(PathBuf::from),
        want: std::env::var("MELT_CHILD_WANT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1),
        seen: AtomicUsize::new(0),
        done: AtomicUsize::new(0),
        parked_once: AtomicBool::new(false),
        stop: stop.clone(),
    });
    handler.line(json!({
        "event": "start",
        "pid": std::process::id(),
        "database_keys": melt_worker::config::DATABASE_KEYS
            .iter()
            .filter(|k| std::env::var_os(k).is_some())
            .collect::<Vec<_>>(),
        "initial_present": initial.is_some(),
        "ts_ns": now_ns().to_string(),
    }));
    let identity = Identity::from_pem(
        &std::fs::read(env("MELT_WORKER_CERT_PATH")).unwrap(),
        &std::fs::read(env("MELT_WORKER_KEY_PATH")).unwrap(),
    )
    .unwrap();
    let trust = Trust::from_ca_pem(&std::fs::read(env("MELT_WORKER_CA_PATH")).unwrap()).unwrap();
    let api = Arc::new(
        QuicWorkerApi::connect(
            env("MELT_WORKER_API_ADDR").parse().unwrap(),
            "localhost",
            &identity,
            &trust,
            WorkerScope {
                tenant: env("MELT_WORKER_TENANT"),
                agent_type: cfg.agent_type.clone(),
                worker_id: cfg.worker_id.clone(),
                incarnation: cfg.incarnation.clone().unwrap_or_default(),
            },
        )
        .unwrap(),
    );
    let report = Worker::new(cfg, api, Arc::clone(&handler))
        .with_initial_task(initial)
        .run(&stop);
    handler.line(json!({
        "event": "end",
        "pid": std::process::id(),
        "registered": report.registered,
        "completed": report.completed,
        "parked": report.parked,
        "wakes": report.wakes,
    }));
}

struct Launch<'a> {
    worker: &'a str,
    incarnation: &'a str,
    cert: &'a Cert,
    out: &'a Path,
    bundle: Option<&'a str>,
    hold: Option<&'a Path>,
    want: usize,
    ignore_initial: bool,
}

fn spawn_child(env: &Env, l: &Launch<'_>) -> Child {
    spawn_child_at(env, env.addr(), l)
}

fn spawn_child_at(env: &Env, api: SocketAddr, l: &Launch<'_>) -> Child {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.arg("--exact")
        .arg("child_initial_worker_entrypoint")
        .arg("--nocapture")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", std::env::var("HOME").unwrap_or_default())
        .env("MELT_INITIAL_CHILD", "1")
        .env("MELT_AGENT_TYPE", AGENT)
        .env("MELT_WORKER_ID", l.worker)
        .env("MELT_INCARNATION_ID", l.incarnation)
        .env("MAX_CONCURRENT_TASKS", "1")
        .env("MELT_CLAIM_SECS", "60")
        .env("MELT_DRAIN_SECS", "5")
        .env("MELT_POLL_MS", "200")
        .env("MELT_REPORT_MS", "100")
        .env("MELT_WORKER_API_ADDR", api.to_string())
        .env("MELT_WORKER_TENANT", TENANT)
        .env("MELT_WORKER_CERT_PATH", &l.cert.cert_path)
        .env("MELT_WORKER_KEY_PATH", &l.cert.key_path)
        .env("MELT_WORKER_CA_PATH", env.pki.ca_path())
        .env("MELT_CHILD_OUT", l.out)
        .env("MELT_CHILD_WANT", l.want.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(t) = std::env::var_os("TMPDIR") {
        cmd.env("TMPDIR", t);
    }
    if let Some(b) = l.bundle {
        cmd.env("MELT_INITIAL_TASK", b);
    }
    if let Some(h) = l.hold {
        cmd.env("MELT_CHILD_HOLD", h);
    }
    if l.ignore_initial {
        cmd.env("MELT_CHILD_IGNORE_INITIAL", "1");
    }
    cmd.spawn().expect("the worker process starts")
}

fn lines(out: &Path) -> Vec<Value> {
    std::fs::read_to_string(out)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn handler_lines(out: &Path) -> Vec<Value> {
    lines(out)
        .into_iter()
        .filter(|v| v["event"] == "handler")
        .collect()
}

fn wait_exit(child: &mut Child, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if child.try_wait().unwrap().is_some() {
            return;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("{what}: the worker process did not exit");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

// ---- the cases ------------------------------------------------------------------------------------------------

/// A woken worker runs its first task from `MELT_INITIAL_TASK` with no `worker.claim` call and no database
/// credential. The task row has the columns it always had. The child is held inside its handler, so the counters
/// are read while it holds the task.
#[test]
fn a_woken_worker_runs_its_first_task_with_no_claim_call_and_no_database_credential() {
    let _serial = serial();
    let env = Env::new("melt-initial-first");
    let (worker, inc) = ("replica-first", "inc-first");
    let cert = env.pki.issue(worker);
    env.enroll(&cert, worker, inc);
    let task = env.enqueue("first", "make_doc", 4096);
    let before = env.columns();
    assert!(!before.is_empty());
    let bundle = env.preclaim(worker, 60);
    assert_eq!(env.columns(), before, "task_queue columns are unchanged");
    assert_eq!(env.row(&task), ("claimed".into(), 1, 0));

    let out = env.dir.join("first.jsonl");
    let hold = env.dir.join("first.hold");
    let mut child = spawn_child(
        &env,
        &Launch {
            worker,
            incarnation: inc,
            cert: &cert,
            out: &out,
            bundle: Some(&bundle.value),
            hold: Some(&hold),
            want: 1,
            ignore_initial: false,
        },
    );
    until("the first handler line", Duration::from_secs(60), || {
        !handler_lines(&out).is_empty()
    });
    // The worker is inside its handler with the task: no claim call has reached the API server from it.
    assert_eq!(
        env.handler.claim_calls_of(worker),
        0,
        "worker.claim calls from the worker"
    );
    assert_eq!(
        env.handler.op_calls("worker.claim"),
        0,
        "worker.claim calls in all"
    );
    let h = &handler_lines(&out)[0];
    assert_eq!(h["task"], json!(task));
    assert_eq!(h["initial"], json!(true));
    assert_eq!(h["attempt"], json!(1));
    assert_eq!(h["payload"]["inline"], json!(true));
    assert_eq!(h["payload"]["len"], json!(4096));
    assert_eq!(h["payload"]["sha_ok"], json!(true));
    assert_eq!(
        env.row(&task),
        ("running".into(), 1, 0),
        "started under the pre-claim token"
    );

    // The child's environment holds the bundle and no database variable, read from the kernel and from the child.
    let environ = std::fs::read(format!("/proc/{}/environ", child.id())).unwrap();
    let keys: Vec<String> = environ
        .split(|b| *b == 0)
        .filter_map(|kv| {
            String::from_utf8_lossy(kv)
                .split('=')
                .next()
                .map(str::to_owned)
        })
        .collect();
    assert!(keys.iter().any(|k| k == "MELT_INITIAL_TASK"), "{keys:?}");
    for banned in melt_worker::config::DATABASE_KEYS {
        assert!(
            !keys.iter().any(|k| k == banned),
            "the child holds {banned}"
        );
    }
    let start = lines(&out)
        .into_iter()
        .find(|v| v["event"] == "start")
        .unwrap();
    assert_eq!(start["database_keys"], json!([]));
    assert_eq!(start["initial_present"], json!(true));
    assert_eq!(
        env.columns(),
        before,
        "task_queue columns are unchanged while the worker runs it"
    );

    std::fs::write(&hold, b"go").unwrap();
    wait_exit(&mut child, "first");
    assert_eq!(env.row(&task), ("completed".into(), 1, 0));
}

/// The bound is 65536 bytes: 65535 and 65536 run inline with a matching SHA-256, and 65537 is read through
/// `worker.payload_read` and runs.
fn bound_case(len: usize, inline: bool, name: &str) {
    let _serial = serial();
    let env = Env::new("melt-initial-bound");
    let (worker, inc) = ("replica-bound", "inc-bound");
    let cert = env.pki.issue(worker);
    env.enroll(&cert, worker, inc);
    let task = env.enqueue(name, "make_doc", len);
    let bundle = env.preclaim(worker, 60);
    assert_eq!(bundle.inline, inline, "{len}");
    let out = env.dir.join("bound.jsonl");
    let mut child = spawn_child(
        &env,
        &Launch {
            worker,
            incarnation: inc,
            cert: &cert,
            out: &out,
            bundle: Some(&bundle.value),
            hold: None,
            want: 1,
            ignore_initial: false,
        },
    );
    wait_exit(&mut child, name);
    let h = &handler_lines(&out)[0];
    assert_eq!(h["task"], json!(task));
    assert_eq!(h["initial"], json!(true));
    assert_eq!(h["payload"]["inline"], json!(inline), "{len}: {h}");
    assert_eq!(h["payload"]["len"], json!(len), "{len}: {h}");
    assert_eq!(h["payload"]["declared_len"], json!(len));
    assert_eq!(h["payload"]["sha_ok"], json!(true), "{len}: {h}");
    assert_eq!(env.row(&task), ("completed".into(), 1, 0));
    // An inline payload makes no read. The larger one is read once, under the pre-claim token.
    assert_eq!(
        env.handler.op_calls("worker.payload_read"),
        u64::from(!inline),
        "{len}"
    );
}

#[test]
fn a_payload_of_65535_bytes_runs_inline_with_a_matching_sha256() {
    bound_case(65_535, true, "inline-65535");
}

#[test]
fn a_payload_of_65536_bytes_runs_inline_with_a_matching_sha256() {
    bound_case(65_536, true, "inline-65536");
}

#[test]
fn a_payload_of_65537_bytes_is_not_inlined_and_the_worker_reads_it_through_payload_read() {
    bound_case(65_537, false, "over-65537");
}

/// The same process runs a second and a third task with no restart, through the normal claim, wake and park path:
/// the third is parked once and woken. One process id across three completed tasks.
#[test]
fn the_same_process_runs_a_second_and_a_third_task_through_the_normal_path() {
    let _serial = serial();
    let env = Env::new("melt-initial-three");
    let (worker, inc) = ("replica-three", "inc-three");
    let cert = env.pki.issue(worker);
    env.enroll(&cert, worker, inc);
    let first = env.enqueue("one", "make_doc", 2048);
    let bundle = env.preclaim(worker, 60);
    let out = env.dir.join("three.jsonl");
    let mut child = spawn_child(
        &env,
        &Launch {
            worker,
            incarnation: inc,
            cert: &cert,
            out: &out,
            bundle: Some(&bundle.value),
            hold: None,
            want: 3,
            ignore_initial: false,
        },
    );
    until("the first task", Duration::from_secs(60), || {
        env.row(&first).0 == "completed"
    });
    let second = env.enqueue("two", "make_doc", 10);
    let third = env.enqueue("three", "park_once", 10);
    wait_exit(&mut child, "three");
    let hs = handler_lines(&out);
    let pids: std::collections::BTreeSet<_> = hs.iter().map(|h| h["pid"].to_string()).collect();
    assert_eq!(
        pids.len(),
        1,
        "more than one process ran the tasks: {pids:?}"
    );
    for t in [&first, &second, &third] {
        assert_eq!(env.row(t).0, "completed", "{t}");
    }
    assert_eq!(hs[0]["task"], json!(first));
    assert_eq!(hs[0]["initial"], json!(true));
    assert!(
        hs.iter().skip(1).all(|h| h["initial"] == json!(false)),
        "{hs:?}"
    );
    // The third ran twice: it parked, and the wake brought it back to this process.
    assert_eq!(
        hs.iter().filter(|h| h["task"] == json!(third)).count(),
        2,
        "{hs:?}"
    );
    assert!(
        env.handler.claim_calls_of(worker) >= 2,
        "later tasks come through claim"
    );
    let end = lines(&out)
        .into_iter()
        .find(|v| v["event"] == "end")
        .unwrap();
    assert_eq!(
        (end["completed"].clone(), end["parked"].clone()),
        (json!(3), json!(1))
    );
}

/// A worker that ignores the initial payload registers, claims and completes as today. The pre-claimed task is not
/// lost: it waits out its lease, the sweep returns it, and the worker claims it again and completes it.
#[test]
fn a_worker_that_ignores_the_initial_payload_claims_the_task_after_the_lease() {
    let _serial = serial();
    let env = Env::new("melt-initial-ignored");
    let (worker, inc) = ("replica-ignore", "inc-ignore");
    let cert = env.pki.issue(worker);
    env.enroll(&cert, worker, inc);
    let task = env.enqueue("ignored", "make_doc", 1024);
    let bundle = env.preclaim(worker, 5);
    let out = env.dir.join("ignored.jsonl");
    let stop = Arc::new(AtomicBool::new(false));
    let sweeper = env.sweeper(Arc::clone(&stop));
    let mut child = spawn_child(
        &env,
        &Launch {
            worker,
            incarnation: inc,
            cert: &cert,
            out: &out,
            bundle: Some(&bundle.value),
            hold: None,
            want: 1,
            ignore_initial: true,
        },
    );
    wait_exit(&mut child, "ignored");
    stop.store(true, Ordering::SeqCst);
    assert_eq!(
        sweeper.join().unwrap(),
        1,
        "the sweep returned the task once"
    );
    let hs = handler_lines(&out);
    assert_eq!(hs.len(), 1, "{hs:?}");
    assert_eq!(hs[0]["task"], json!(task));
    assert_eq!(
        hs[0]["initial"],
        json!(false),
        "the worker ran it through a claim"
    );
    assert_eq!(hs[0]["attempt"], json!(2));
    assert_eq!(env.row(&task), ("completed".into(), 2, 1));
    assert!(env.handler.claim_calls_of(worker) >= 1);
}

/// A worker killed before its first heartbeat returns the task to pending exactly once. The task is then claimed
/// and completes once, with two attempts and one failure.
#[test]
fn a_worker_killed_before_its_first_heartbeat_returns_the_task_once_and_it_completes_once() {
    let _serial = serial();
    let env = Env::new("melt-initial-crash");
    let (worker, inc) = ("replica-crash", "inc-crash");
    let cert = env.pki.issue(worker);
    env.enroll(&cert, worker, inc);
    let task = env.enqueue("crash", "make_doc", 512);
    let bundle = env.preclaim(worker, 5);
    let lease_before = env
        .admin()
        .query(
            &format!("select claim_expires_at::text from task_queue where id = '{task}'::uuid"),
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    let out = env.dir.join("crash.jsonl");
    let mut child = spawn_child(
        &env,
        &Launch {
            worker,
            incarnation: inc,
            cert: &cert,
            out: &out,
            bundle: Some(&bundle.value),
            hold: None,
            want: 1,
            ignore_initial: false,
        },
    );
    kill_and_reap(&mut child);
    assert!(
        handler_lines(&out).is_empty(),
        "the worker ran before it was killed"
    );
    let lease_after = env
        .admin()
        .query(
            &format!("select claim_expires_at::text from task_queue where id = '{task}'::uuid"),
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    assert_eq!(lease_after, lease_before, "no heartbeat extended the lease");

    // The lease expires; the sweep returns the task once, and a second sweep returns nothing.
    until("the lease to expire", Duration::from_secs(30), || {
        env.queue.sweep(&env.audit).unwrap().requeued == 1
    });
    assert_eq!(env.queue.sweep(&env.audit).unwrap().requeued, 0);
    assert_eq!(env.row(&task), ("pending".into(), 1, 1));

    // A later worker claims it once and completes it once.
    let (worker2, inc2) = ("replica-crash-2", "inc-crash-2");
    let cert2 = env.pki.issue(worker2);
    env.enroll(&cert2, worker2, inc2);
    let out2 = env.dir.join("crash2.jsonl");
    let mut second = spawn_child(
        &env,
        &Launch {
            worker: worker2,
            incarnation: inc2,
            cert: &cert2,
            out: &out2,
            bundle: None,
            hold: None,
            want: 1,
            ignore_initial: false,
        },
    );
    wait_exit(&mut second, "crash second worker");
    assert_eq!(handler_lines(&out2).len(), 1);
    assert_eq!(env.row(&task), ("completed".into(), 2, 1));
}

/// One in-process worker over the real transport. Its handler records, for each task it runs, how many
/// `worker.claim` calls the API server had seen from it at that moment.
struct Counting {
    handler: Arc<WorkerApiHandler>,
    worker: String,
    ran: Mutex<Vec<(String, u64)>>,
}

impl Handler for Counting {
    fn handle(&self, task: &Task) -> Outcome {
        self.ran
            .lock()
            .unwrap()
            .push((task.id.clone(), self.handler.claim_calls_of(&self.worker)));
        Outcome::Done(Vec::new())
    }
}

/// Two tasks are queued, A first. A launch pre-claims A for the replica and the worker, started with the bundle,
/// must run A first with zero `worker.claim` calls. With the launch payload dropped (`drop`) the worker claims
/// instead, so B runs first after a claim, and this returns the error the zero-claim test fails on.
fn zero_claim_case(drop_payload: bool) -> Result<(), String> {
    let _serial = serial();
    let env = Env::new("melt-initial-zero");
    let (worker, inc) = ("replica-zero", "inc-zero");
    let cert = env.pki.issue(worker);
    env.enroll(&cert, worker, inc);
    let a = env.enqueue("a", "make_doc", 3000);
    let b = env.enqueue("b", "make_doc", 10);
    let bundle = env.preclaim(worker, 5);
    if bundle.task_id != a {
        return Err("the pre-claim took the wrong task".into());
    }
    let initial = InitialTask::parse(&bundle.value).map_err(|e| e.to_string())?;
    let api = Arc::new(
        QuicWorkerApi::connect(
            env.addr(),
            "localhost",
            &cert.identity,
            &env.pki.trust(),
            WorkerScope {
                tenant: TENANT.into(),
                agent_type: AGENT.into(),
                worker_id: worker.into(),
                incarnation: inc.into(),
            },
        )
        .unwrap(),
    );
    let counting = Arc::new(Counting {
        handler: Arc::clone(&env.handler),
        worker: worker.into(),
        ran: Mutex::new(Vec::new()),
    });
    let cfg = WorkerConfig {
        agent_type: AGENT.into(),
        worker_id: worker.into(),
        max_concurrent: 1,
        claim_secs: 60,
        drain_secs: 2,
        poll_ms: 100,
        incarnation: Some(inc.into()),
        report_ms: 100,
    };
    let stop = Shutdown::new();
    let mut w = Worker::new(cfg, api, Arc::clone(&counting)).with_initial_task(Some(initial));
    if drop_payload {
        w = w.defeat_drop_initial_task_for_test();
    }
    let runner = {
        let stop = stop.clone();
        std::thread::spawn(move || w.run(&stop))
    };
    let waited = Instant::now();
    let result = loop {
        let ran = counting.ran.lock().unwrap().clone();
        if let Some((first, claims)) = ran.first() {
            break if *first == a && *claims == 0 {
                Ok(())
            } else {
                Err(format!(
                    "the first task run was {} after {claims} claim calls (A is {a}, B is {b})",
                    if *first == a { "A" } else { "B" }
                ))
            };
        }
        if waited.elapsed() > Duration::from_secs(30) {
            break Err("no task ran".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    stop.trigger();
    let _ = runner.join();
    result
}

#[test]
fn the_first_task_runs_with_zero_claim_calls_counted_on_the_real_api_server() {
    zero_claim_case(false).unwrap();
}

#[test]
fn defeat_run_with_the_launch_payload_dropped_the_worker_claims_and_the_zero_claim_case_fails() {
    let err = zero_claim_case(true).expect_err("with the payload dropped the worker must claim");
    assert!(err.contains("claim calls"), "{err}");
    assert!(err.contains("the first task run was B after"), "{err}");
}

// ---- the structural property: claim calls --------------------------------------------------------------------

/// Without the initial payload the worker makes one `worker.claim` call for its first task, and the queue records
/// one claim (attempt 1). With it (`the_first_task_runs_with_zero_claim_calls_*`) it makes none, and the queue
/// still records exactly one claim, made by the pre-claim.
#[test]
fn without_the_initial_payload_the_worker_makes_one_claim_call_and_the_queue_records_one_claim() {
    let _serial = serial();
    let env = Env::new("melt-initial-structural");
    let (worker, inc) = ("replica-plain", "inc-plain");
    let cert = env.pki.issue(worker);
    env.enroll(&cert, worker, inc);
    let task = env.enqueue("plain", "make_doc", 100);
    let out = env.dir.join("plain.jsonl");
    let mut child = spawn_child(
        &env,
        &Launch {
            worker,
            incarnation: inc,
            cert: &cert,
            out: &out,
            bundle: None,
            hold: None,
            want: 1,
            ignore_initial: false,
        },
    );
    wait_exit(&mut child, "plain");
    let h = &handler_lines(&out)[0];
    assert_eq!(
        (
            h["task"].clone(),
            h["initial"].clone(),
            h["attempt"].clone()
        ),
        (json!(task), json!(false), json!(1))
    );
    assert!(env.handler.claim_calls_of(worker) >= 1);
    assert_eq!(
        env.row(&task),
        ("completed".into(), 1, 0),
        "one claim recorded"
    );
}

// ---- time to first useful work, modeled latency ---------------------------------------------------------------

/// One-way latency of the modeled network, per direction, for every worker call.
const ONE_WAY_MS: u64 = 10;

/// A UDP relay between the worker process and the API server that delays every datagram by `ONE_WAY_MS` in each
/// direction. QUIC runs over it unchanged, so every worker call (register, report, claim, start) pays a modeled
/// round trip of `2 * ONE_WAY_MS`. The in-process pre-claim in the launcher pays none, as it would not on a real
/// network. This models a worker across a network. It is not a measurement of any real network and not the fastenv
/// native launcher.
struct LatencyRelay {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl LatencyRelay {
    fn start(server: SocketAddr) -> LatencyRelay {
        let front = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let back = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        back.connect(server).unwrap();
        let addr = front.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let client: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
        let delay = Duration::from_millis(ONE_WAY_MS);
        type Q = Arc<Mutex<std::collections::VecDeque<(Instant, Vec<u8>)>>>;
        let up: Q = Arc::default();
        let down: Q = Arc::default();
        let (front, back) = (Arc::new(front), Arc::new(back));
        for s in [&front, &back] {
            s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        }
        // Receivers stamp each datagram with its release time.
        {
            let (front, up, client, stop) =
                (front.clone(), up.clone(), client.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 65_536];
                while !stop.load(Ordering::SeqCst) {
                    if let Ok((n, from)) = front.recv_from(&mut buf) {
                        *client.lock().unwrap() = Some(from);
                        up.lock()
                            .unwrap()
                            .push_back((Instant::now() + delay, buf[..n].to_vec()));
                    }
                }
            });
        }
        {
            let (back, down, stop) = (back.clone(), down.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 65_536];
                while !stop.load(Ordering::SeqCst) {
                    if let Ok(n) = back.recv(&mut buf) {
                        down.lock()
                            .unwrap()
                            .push_back((Instant::now() + delay, buf[..n].to_vec()));
                    }
                }
            });
        }
        // One sender releases both queues in order when each datagram is due.
        {
            let (front, back, up, down, client, stop) =
                (front, back, up, down, client, stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let now = Instant::now();
                    let mut idle = true;
                    loop {
                        let due = {
                            let mut q = up.lock().unwrap();
                            if q.front().is_some_and(|(t, _)| *t <= now) {
                                q.pop_front()
                            } else {
                                None
                            }
                        };
                        let Some((_, d)) = due else { break };
                        idle = false;
                        let _ = back.send(&d);
                    }
                    loop {
                        let due = {
                            let mut q = down.lock().unwrap();
                            if q.front().is_some_and(|(t, _)| *t <= now) {
                                q.pop_front()
                            } else {
                                None
                            }
                        };
                        let Some((_, d)) = due else { break };
                        idle = false;
                        if let Some(c) = *client.lock().unwrap() {
                            let _ = front.send_to(&d, c);
                        }
                    }
                    if idle {
                        std::thread::sleep(Duration::from_micros(200));
                    }
                }
            });
        }
        LatencyRelay { addr, stop }
    }
}

impl Drop for LatencyRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

/// From the queue event to the first handler line, in milliseconds, for one launch of a worker process that reaches
/// the API server through `api`. `with_payload` is the initial-payload path (the pre-claim and the launch carrying
/// the bundle) and otherwise the register-then-claim path.
fn first_work_ms(env: &Env, api: SocketAddr, cert: &Cert, run: usize, with_payload: bool) -> f64 {
    let tag = if with_payload { "i" } else { "r" };
    let (worker, inc) = (format!("replica-{tag}-{run}"), format!("inc-{tag}-{run}"));
    env.enroll(cert, &worker, &inc);
    let task = env.enqueue(&format!("timing-{tag}-{run}"), "make_doc", 2048);
    let out = env.dir.join(format!("timing-{tag}-{run}.jsonl"));
    let t0 = now_ns();
    let bundle = with_payload.then(|| {
        let b = env.preclaim(&worker, 120);
        assert_eq!(b.task_id, task);
        b
    });
    let mut child = spawn_child_at(
        env,
        api,
        &Launch {
            worker: &worker,
            incarnation: &inc,
            cert,
            out: &out,
            bundle: bundle.as_ref().map(|b| b.value.as_str()),
            hold: None,
            want: 1,
            ignore_initial: false,
        },
    );
    until("the first handler line", Duration::from_secs(60), || {
        !handler_lines(&out).is_empty()
    });
    let seen = handler_lines(&out)[0].clone();
    kill_and_reap(&mut child);
    assert_eq!(seen["task"], json!(task));
    assert_eq!(seen["initial"], json!(with_payload));
    let ts: u128 = seen["ts_ns"].as_str().unwrap().parse().unwrap();
    (ts - t0) as f64 / 1e6
}

/// MODELED LATENCY, not the native fastenv launcher: 20 paired runs of register-then-claim against the initial
/// payload with a fixed 10 ms one way (20 ms round trip) between the worker process and the API server, alternating
/// order. The worker's claim costs one modeled round trip, so the initial-payload start must be lower by about that
/// much. Prints both medians. ADVISORY, developer host. On plain loopback the two are within a few milliseconds and
/// the initial payload was not faster (29.8 ms against 26.7 ms), which is why the latency is modeled.
#[test]
fn modeled_latency_time_to_first_useful_work_is_lower_by_about_one_round_trip_over_20_paired_runs()
{
    let _serial = serial();
    let env = Env::new("melt-initial-timing");
    let relay = LatencyRelay::start(env.addr());
    let cert = env.pki.issue("timing-worker");
    first_work_ms(&env, relay.addr, &cert, 0, false);
    first_work_ms(&env, relay.addr, &cert, 0, true);
    let (mut claim, mut initial) = (Vec::new(), Vec::new());
    for run in 1..=20 {
        if run % 2 == 1 {
            claim.push(first_work_ms(&env, relay.addr, &cert, run, false));
            initial.push(first_work_ms(&env, relay.addr, &cert, run, true));
        } else {
            initial.push(first_work_ms(&env, relay.addr, &cert, run, true));
            claim.push(first_work_ms(&env, relay.addr, &cert, run, false));
        }
    }
    let (mc, mi) = (median(&mut claim.clone()), median(&mut initial.clone()));
    let wins = claim.iter().zip(&initial).filter(|(c, i)| i < c).count();
    let round_trip = (2 * ONE_WAY_MS) as f64;
    eprintln!(
        "MODELED latency {ONE_WAY_MS} ms each way (not the native fastenv launcher), 20 paired runs, queue event to first handler line: register-then-claim median {mc:.2} ms, initial payload median {mi:.2} ms, saving {:.2} ms against one modeled round trip of {round_trip} ms, initial lower in {wins} of 20 pairs",
        mc - mi
    );
    eprintln!("register-then-claim ms: {claim:.2?}");
    eprintln!("initial payload ms: {initial:.2?}");
    assert!(mi < mc, "initial {mi:.2} ms is not lower than {mc:.2} ms");
    let saving = mc - mi;
    assert!(
        saving > round_trip * 0.5 && saving < round_trip * 2.0,
        "the saving {saving:.2} ms is not about one modeled round trip ({round_trip} ms)"
    );
}
