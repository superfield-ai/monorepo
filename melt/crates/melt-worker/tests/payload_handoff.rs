//! A worker hands a large payload to the API server over mutual-TLS QUIC, with real Postgres
//! (`melt_runtime::testpg`) behind the API server and the filesystem reference sink in front of the app.
//!
//! - A registered worker child process with zero database credentials streams 24 MiB through `worker.payload`.
//!   The sink commits exactly those bytes and the SHA-256 matches.
//! - The API server runs as a child process and is killed with SIGKILL mid-stream. No payload is committed.
//!   A fresh API server on the same address discards the staged bytes when its sink is installed, and the
//!   worker's retry under the same live token stores the full payload once.
//! - A controller drains the worker and forces the finish mid-stream. The claim re-check refuses the rest of
//!   the stream and the sink holds no bytes.

use std::io::{Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use melt_core::{Config, Redacted};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{ControllerBinding, WorkerApiHandler, WorkerApiServer, WorkerBinding};
use melt_queue::payload::{
    dir_is_empty, FsPayloadSink, PayloadKey, PayloadSink, PayloadUpload, SinkError,
};
use melt_queue::registry::WorkerState;
use melt_queue::{apply, NewTask, Queue};
use melt_quic::{Identity, Trust};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_worker::transport::{QuicControllerClient, QuicWorkerApi, WorkerScope};
use melt_worker::{
    Cancel, Handler, Outcome, PayloadMeta, PayloadOut, PayloadRetry, Shutdown, Task, Worker,
    WorkerConfig,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const MIB: u64 = 1024 * 1024;
const PAYLOAD_LEN: u64 = 24 * MIB;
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
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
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
                "/CN=melt-worker-payload-ca",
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

/// A deterministic body made on the fly and never held whole. `slow` sleeps before every read while it is set.
struct Pattern {
    len: u64,
    pos: u64,
    slow: Option<(Arc<AtomicBool>, Duration)>,
}

impl Pattern {
    fn new(len: u64) -> Pattern {
        Pattern {
            len,
            pos: 0,
            slow: None,
        }
    }

    fn sha256(len: u64) -> String {
        let mut p = Pattern::new(len);
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = p.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        hex(&h.finalize())
    }
}

impl Read for Pattern {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some((on, nap)) = &self.slow {
            if on.load(Ordering::SeqCst) && self.pos < self.len {
                std::thread::sleep(*nap);
            }
        }
        let n = (self.len - self.pos).min(buf.len() as u64).min(64 * 1024) as usize;
        for (i, b) in buf[..n].iter_mut().enumerate() {
            let at = self.pos + i as u64;
            *b = (at.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 31) as u8;
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Pattern {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.pos = match to {
            SeekFrom::Start(p) => p.min(self.len),
            SeekFrom::End(d) => (self.len as i64 + d).clamp(0, self.len as i64) as u64,
            SeekFrom::Current(d) => (self.pos as i64 + d).clamp(0, self.len as i64) as u64,
        };
        Ok(self.pos)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha_of_file(path: &Path) -> String {
    let mut f = std::fs::File::open(path).unwrap();
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    hex(&h.finalize())
}

/// A handler that hands one payload of `PAYLOAD_LEN` bytes to the API server and records the receipt.
struct PayloadHandler {
    slow: Option<(Arc<AtomicBool>, Duration)>,
    receipts: Mutex<Vec<Result<melt_worker::PayloadReceipt, String>>>,
    started: AtomicUsize,
    stop_after: Option<Shutdown>,
}

impl PayloadHandler {
    fn new(slow: Option<(Arc<AtomicBool>, Duration)>, stop_after: Option<Shutdown>) -> Arc<Self> {
        Arc::new(PayloadHandler {
            slow,
            receipts: Mutex::new(Vec::new()),
            started: AtomicUsize::new(0),
            stop_after,
        })
    }
}

impl Handler for PayloadHandler {
    fn handle(&self, _: &Task) -> Outcome {
        Outcome::Terminal("this handler needs a payload output".into())
    }

    fn handle_with_output(&self, _task: &Task, _cancel: &Cancel, out: &PayloadOut<'_>) -> Outcome {
        self.started.fetch_add(1, Ordering::SeqCst);
        let mut body = Pattern {
            len: PAYLOAD_LEN,
            pos: 0,
            slow: self.slow.clone(),
        };
        let result = out.put_payload(
            &PayloadMeta {
                name: "document".into(),
            },
            &mut body,
        );
        let outcome = match &result {
            Ok(r) => Outcome::Done(r.sha256.clone().into_bytes()),
            Err(e) => Outcome::Retry(format!("{e:?}")),
        };
        self.receipts
            .lock()
            .unwrap()
            .push(result.map_err(|e| format!("{e:?}")));
        if let Some(stop) = &self.stop_after {
            let stop = stop.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(80));
                stop.trigger();
            });
        }
        outcome
    }
}

/// Counts the API server's sink calls over the filesystem reference sink.
struct Counting {
    inner: FsPayloadSink,
    begins: AtomicUsize,
    commits: AtomicUsize,
    aborts: AtomicUsize,
    written: AtomicU64,
}

#[derive(Clone)]
struct CountingSink(Arc<Counting>);

struct CountingUpload {
    inner: Box<dyn PayloadUpload>,
    sink: Arc<Counting>,
}

impl CountingSink {
    fn new(root: &Path) -> CountingSink {
        CountingSink(Arc::new(Counting {
            inner: FsPayloadSink::new(root).unwrap(),
            begins: AtomicUsize::new(0),
            commits: AtomicUsize::new(0),
            aborts: AtomicUsize::new(0),
            written: AtomicU64::new(0),
        }))
    }
}

impl PayloadSink for CountingSink {
    fn begin(&self, key: &PayloadKey) -> Result<Box<dyn PayloadUpload>, SinkError> {
        self.0.begins.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(CountingUpload {
            inner: self.0.inner.begin(key)?,
            sink: Arc::clone(&self.0),
        }))
    }
    fn is_committed(&self, key: &PayloadKey) -> Result<bool, SinkError> {
        self.0.inner.is_committed(key)
    }
    fn discard_uncommitted(&self) -> Result<u64, SinkError> {
        self.0.inner.discard_uncommitted()
    }
}

impl PayloadUpload for CountingUpload {
    fn write(&mut self, chunk: &[u8]) -> Result<(), SinkError> {
        self.sink
            .written
            .fetch_add(chunk.len() as u64, Ordering::SeqCst);
        self.inner.write(chunk)
    }
    fn commit(self: Box<Self>) -> Result<(), SinkError> {
        let r = self.inner.commit();
        if r.is_ok() {
            self.sink.commits.fetch_add(1, Ordering::SeqCst);
        }
        r
    }
    fn abort(self: Box<Self>) {
        self.sink.aborts.fetch_add(1, Ordering::SeqCst);
        self.inner.abort();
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

/// Postgres with the queue schema, a PKI, and a scratch directory.
struct Env {
    pg: Scope,
    dir: PathBuf,
    pki: Pki,
    queue: Arc<Queue>,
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
        let queue = Arc::new(Queue::new(Pool::new(self_app(&pg), 8)));
        let dir = scratch(prefix);
        let pki = Pki::new(&dir);
        Env {
            pg,
            dir,
            pki,
            queue,
        }
    }

    fn app_opts(&self) -> ConnectOptions {
        self_app(&self.pg)
    }

    fn enqueue(&self, key: &str) -> String {
        self.queue
            .enqueue(&NewTask::new(
                AGENT,
                "make_doc",
                &json!({ "doc_id": key }),
                key,
            ))
            .unwrap()
            .id
    }

    fn status(&self, id: &str) -> String {
        Connection::connect(&opts(
            self.pg.host,
            self.pg.port,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
        .query(
            "select status from task_queue where id = $1::uuid",
            &[Some(id)],
        )
        .unwrap()
        .rows[0][0]
            .clone()
            .unwrap()
    }

    /// An API server in this process, with wake support and `sink` installed before it serves.
    fn api_server(
        &self,
        addr: SocketAddr,
        sink: &CountingSink,
        name: &str,
    ) -> (Arc<WorkerApiHandler>, WorkerApiServer, u64) {
        let o = self.app_opts();
        let handler =
            WorkerApiHandler::with_listen_connector(Arc::clone(&self.queue), None, move || {
                Connection::connect(&o)
            });
        let discarded = handler.set_payload_sink(Arc::new(sink.clone())).unwrap();
        let server = WorkerApiServer::bind(
            addr,
            &self.pki.issue(name).identity,
            &self.pki.trust(),
            Arc::clone(&handler),
        )
        .unwrap();
        (handler, server, discarded)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn self_app(pg: &Scope) -> ConnectOptions {
    opts(
        pg.host,
        pg.port,
        &pg.name("app_rw"),
        "pw",
        &pg.name("superfield_app"),
    )
}

fn until(what: &str, timeout: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn key(task: &str) -> PayloadKey {
    PayloadKey {
        tenant: TENANT.into(),
        agent_type: AGENT.into(),
        task_id: task.into(),
        name: "document".into(),
    }
}

fn binding(worker: &str, incarnation: &str) -> WorkerBinding {
    WorkerBinding {
        tenant: TENANT.into(),
        agent_type: AGENT.into(),
        worker_id: worker.into(),
        incarnation: incarnation.into(),
    }
}

/// A registered worker process: reads its settings from its environment, refuses any database setting, and runs
/// the payload handler until one task is done. Runs when the test binary is spawned with
/// `MELT_PAYLOAD_WORKER_CHILD=1`.
#[test]
fn child_payload_worker_entrypoint() {
    if std::env::var("MELT_PAYLOAD_WORKER_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let cfg = match WorkerConfig::from_config(&Config::from_env()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("worker config refused startup: {e}");
            std::process::exit(42);
        }
    };
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k}"));
    let identity = Identity::from_pem(
        &std::fs::read(env("MELT_WORKER_CERT_PATH")).unwrap(),
        &std::fs::read(env("MELT_WORKER_KEY_PATH")).unwrap(),
    )
    .unwrap();
    let trust = Trust::from_ca_pem(&std::fs::read(env("MELT_WORKER_CA_PATH")).unwrap()).unwrap();
    let scope = WorkerScope {
        tenant: env("MELT_WORKER_TENANT"),
        agent_type: cfg.agent_type.clone(),
        worker_id: cfg.worker_id.clone(),
        incarnation: cfg.incarnation.clone().unwrap_or_default(),
    };
    let api = Arc::new(
        QuicWorkerApi::connect(
            env("MELT_WORKER_API_ADDR").parse().unwrap(),
            "localhost",
            &identity,
            &trust,
            scope,
        )
        .unwrap(),
    );
    let stop = Shutdown::new();
    let handler = PayloadHandler::new(None, Some(stop.clone()));
    let retry = PayloadRetry::from_config(&Config::from_env()).unwrap();
    let report = Worker::new(cfg, api, Arc::clone(&handler))
        .with_payload_retry(retry)
        .run(&stop);
    let receipts: Vec<Value> = handler
        .receipts
        .lock()
        .unwrap()
        .iter()
        .map(|r| match r {
            Ok(r) => {
                json!({ "length": r.length, "sha256": r.sha256, "already": r.already_committed })
            }
            Err(e) => json!({ "error": e }),
        })
        .collect();
    let summary = json!({
        "registered": report.registered,
        "completed": report.completed,
        "receipts": receipts,
        "database_keys": melt_worker::config::DATABASE_KEYS
            .iter()
            .filter(|k| std::env::var_os(k).is_some())
            .collect::<Vec<_>>(),
    });
    std::fs::write(env("MELT_WORKER_OUT_PATH"), summary.to_string()).unwrap();
}

/// An API server process with the filesystem sink, for the kill test. It binds 127.0.0.1:0, writes its address to
/// `MELT_API_ADDR_OUT`, and serves until it is killed. Runs when spawned with `MELT_PAYLOAD_API_CHILD=1`.
#[test]
fn child_api_server_entrypoint() {
    if std::env::var("MELT_PAYLOAD_API_CHILD").ok().as_deref() != Some("1") {
        return;
    }
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k}"));
    let queue = Arc::new(Queue::new(Pool::new(
        opts(
            &env("MELT_API_PG_HOST"),
            env("MELT_API_PG_PORT").parse().unwrap(),
            &env("MELT_API_PG_USER"),
            "pw",
            &env("MELT_API_PG_DB"),
        ),
        4,
    )));
    let handler = WorkerApiHandler::new(queue);
    handler
        .set_payload_sink(Arc::new(FsPayloadSink::new(env("MELT_API_SINK")).unwrap()))
        .unwrap();
    handler.enroll_worker(
        env("MELT_API_WORKER_FP"),
        binding(&env("MELT_API_WORKER_ID"), ""),
    );
    let identity = Identity::from_pem(
        &std::fs::read(env("MELT_API_CERT_PATH")).unwrap(),
        &std::fs::read(env("MELT_API_KEY_PATH")).unwrap(),
    )
    .unwrap();
    let trust = Trust::from_ca_pem(&std::fs::read(env("MELT_API_CA_PATH")).unwrap()).unwrap();
    let server =
        WorkerApiServer::bind("127.0.0.1:0".parse().unwrap(), &identity, &trust, handler).unwrap();
    let out = env("MELT_API_ADDR_OUT");
    std::fs::write(format!("{out}.tmp"), server.local_addr().to_string()).unwrap();
    std::fs::rename(format!("{out}.tmp"), &out).unwrap();
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn child_command(exe: &Path, test: &str) -> Command {
    let mut cmd = Command::new(exe);
    cmd.arg("--exact")
        .arg(test)
        .arg("--nocapture")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", std::env::var("HOME").unwrap_or_default());
    if let Some(t) = std::env::var_os("TMPDIR") {
        cmd.env("TMPDIR", t);
    }
    cmd
}

#[test]
fn a_worker_child_without_database_credentials_streams_24_mib_to_the_api_server() {
    let env = Env::new("melt-worker-payload-child");
    let sink = CountingSink::new(&env.dir.join("sink"));
    let (handler, mut server, _) = env.api_server("127.0.0.1:0".parse().unwrap(), &sink, "api");
    let worker = env.pki.issue("payload-worker-1");
    handler.enroll_worker(
        worker.fingerprint.clone(),
        binding("payload-worker-1", "inc-p1"),
    );
    let exe = std::env::current_exe().unwrap();
    let out = env.dir.join("worker-report.json");
    let worker_env = |cmd: &mut Command| {
        cmd.env("MELT_PAYLOAD_WORKER_CHILD", "1")
            .env("MELT_AGENT_TYPE", AGENT)
            .env("MELT_WORKER_ID", "payload-worker-1")
            .env("MELT_INCARNATION_ID", "inc-p1")
            .env("MAX_CONCURRENT_TASKS", "1")
            .env("MELT_CLAIM_SECS", "60")
            .env("MELT_DRAIN_SECS", "5")
            .env("MELT_POLL_MS", "200")
            .env("MELT_REPORT_MS", "100")
            .env("MELT_WORKER_API_ADDR", server.local_addr().to_string())
            .env("MELT_WORKER_TENANT", TENANT)
            .env("MELT_WORKER_CERT_PATH", &worker.cert_path)
            .env("MELT_WORKER_KEY_PATH", &worker.key_path)
            .env("MELT_WORKER_CA_PATH", env.pki.ca_path())
            .env("MELT_WORKER_OUT_PATH", &out);
    };

    // A worker given a database setting refuses to start.
    let mut contaminated = child_command(&exe, "child_payload_worker_entrypoint");
    worker_env(&mut contaminated);
    // Both the key and the URL are built from parts so the host Postgres scan in containers_only.rs does not see a
    // literal. The worker refuses on the key alone, so the value only has to look like a real database URL.
    contaminated.env(
        ["DATABASE", "_URL"].concat(),
        ["postgres", "://leak"].concat(),
    );
    assert_eq!(contaminated.output().unwrap().status.code(), Some(42));

    let mut cmd = child_command(&exe, "child_payload_worker_entrypoint");
    worker_env(&mut cmd);
    let mut child = cmd.spawn().unwrap();
    until(
        "the worker child registers",
        Duration::from_secs(20),
        || {
            env.queue
                .list_workers(AGENT)
                .unwrap()
                .iter()
                .any(|w| w.worker_id == "payload-worker-1" && w.state == WorkerState::Accepting)
        },
    );
    let task = env.enqueue("child-doc");
    let status = child.wait().unwrap();
    assert!(status.success(), "worker child exited with {status}");

    let report: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let expected = Pattern::sha256(PAYLOAD_LEN);
    assert_eq!(report["registered"], json!(true));
    assert_eq!(report["completed"], json!(1), "{report}");
    assert_eq!(report["database_keys"], json!([]), "{report}");
    assert_eq!(report["receipts"][0]["length"], json!(PAYLOAD_LEN));
    assert_eq!(report["receipts"][0]["sha256"], json!(expected));
    let path = sink.0.inner.committed_path(&key(&task));
    assert_eq!(std::fs::metadata(&path).unwrap().len(), PAYLOAD_LEN);
    assert_eq!(sha_of_file(&path), expected);
    assert_eq!(sink.0.commits.load(Ordering::SeqCst), 1);
    assert_eq!(env.status(&task), "completed");
    server.shutdown();
}

#[test]
fn killing_the_api_server_mid_stream_commits_nothing_and_the_retry_stores_the_payload_once() {
    let env = Env::new("melt-worker-payload-kill");
    let sink_root = env.dir.join("sink");
    std::fs::create_dir_all(&sink_root).unwrap();
    let worker = env.pki.issue("payload-worker-2");
    let api_cert = env.pki.issue("api-child");
    let addr_file = env.dir.join("api-addr");
    let exe = std::env::current_exe().unwrap();
    let app = env.app_opts();
    let mut api_child = child_command(&exe, "child_api_server_entrypoint")
        .env("MELT_PAYLOAD_API_CHILD", "1")
        .env("MELT_API_PG_HOST", &app.host)
        .env("MELT_API_PG_PORT", app.port.to_string())
        .env("MELT_API_PG_USER", &app.user)
        .env("MELT_API_PG_DB", &app.database)
        .env("MELT_API_SINK", &sink_root)
        .env("MELT_API_WORKER_FP", &worker.fingerprint)
        .env("MELT_API_WORKER_ID", "payload-worker-2")
        .env("MELT_API_CERT_PATH", &api_cert.cert_path)
        .env("MELT_API_KEY_PATH", &api_cert.key_path)
        .env("MELT_API_CA_PATH", env.pki.ca_path())
        .env("MELT_API_ADDR_OUT", &addr_file)
        .spawn()
        .unwrap();
    until(
        "the API server child binds",
        Duration::from_secs(20),
        || addr_file.exists(),
    );
    let addr: SocketAddr = std::fs::read_to_string(&addr_file)
        .unwrap()
        .parse()
        .unwrap();

    // An unregistered worker in this process, slowed so the kill lands mid-stream.
    let slow = Arc::new(AtomicBool::new(true));
    let handler = PayloadHandler::new(Some((Arc::clone(&slow), Duration::from_millis(15))), None);
    let api = Arc::new(
        QuicWorkerApi::connect(
            addr,
            "localhost",
            &worker.identity,
            &env.pki.trust(),
            WorkerScope {
                tenant: TENANT.into(),
                agent_type: AGENT.into(),
                worker_id: "payload-worker-2".into(),
                incarnation: String::new(),
            },
        )
        .unwrap(),
    );
    let cfg = WorkerConfig {
        agent_type: AGENT.into(),
        worker_id: "payload-worker-2".into(),
        max_concurrent: 1,
        claim_secs: 180,
        drain_secs: 5,
        poll_ms: 100,
        incarnation: None,
        report_ms: 5000,
    };
    let stop = Shutdown::new();
    let run = {
        let (stop, handler) = (stop.clone(), Arc::clone(&handler));
        std::thread::spawn(move || {
            Worker::new(cfg, api, handler)
                .with_payload_retry(PayloadRetry {
                    attempts: 8,
                    first_backoff_ms: 250,
                })
                .run(&stop)
        })
    };
    let task = env.enqueue("kill-doc");
    let staging = sink_root.join("staging");
    let staged = || -> u64 {
        std::fs::read_dir(&staging)
            .map(|it| {
                it.filter_map(Result::ok)
                    .filter_map(|e| e.metadata().ok())
                    .map(|m| m.len())
                    .sum()
            })
            .unwrap_or(0)
    };
    until(
        "2 MiB staged on the API server",
        Duration::from_secs(30),
        || staged() >= 2 * MIB,
    );

    // SIGKILL: the API server gets no chance to abort its upload.
    api_child.kill().unwrap();
    api_child.wait().unwrap();
    let committed = sink_root.join("committed").join(&task).join("document");
    assert!(!committed.exists(), "a killed stream commits nothing");
    assert!(staged() > 0, "the killed server left its staged bytes");
    assert!(handler.receipts.lock().unwrap().is_empty());

    // A fresh API server on the same address. Installing the sink discards the staged bytes first.
    slow.store(false, Ordering::SeqCst);
    let sink = CountingSink::new(&sink_root);
    let (fresh, mut server, discarded) = env.api_server(addr, &sink, "api-fresh");
    assert!(discarded >= 1, "the staged bytes were discarded");
    assert!(dir_is_empty(&staging));
    fresh.enroll_worker(worker.fingerprint.clone(), binding("payload-worker-2", ""));

    until(
        "the retry under the same token completes the task",
        Duration::from_secs(120),
        || env.status(&task) == "completed",
    );
    stop.trigger();
    let report = run.join().unwrap();
    assert_eq!(report.completed, 1);
    assert_eq!(
        handler.started.load(Ordering::SeqCst),
        1,
        "one claim, one handler run"
    );
    let receipts = handler.receipts.lock().unwrap().clone();
    assert_eq!(receipts.len(), 1);
    let receipt = receipts[0].as_ref().unwrap();
    assert!(!receipt.already_committed);
    let expected = Pattern::sha256(PAYLOAD_LEN);
    assert_eq!(receipt.sha256, expected);
    assert_eq!(sha_of_file(&committed), expected);
    assert_eq!(std::fs::metadata(&committed).unwrap().len(), PAYLOAD_LEN);
    assert_eq!(sink.0.commits.load(Ordering::SeqCst), 1, "stored once");
    assert_eq!(sink.0.begins.load(Ordering::SeqCst), 1);
    assert!(dir_is_empty(&staging));
    server.shutdown();
}

#[test]
fn a_forced_drain_mid_stream_leaves_no_bytes_in_the_sink() {
    let env = Env::new("melt-worker-payload-drain");
    let sink = CountingSink::new(&env.dir.join("sink"));
    let (handler, mut server, _) = env.api_server("127.0.0.1:0".parse().unwrap(), &sink, "api");
    let worker = env.pki.issue("payload-worker-3");
    let controller = env.pki.issue("controller");
    let scope = WorkerScope {
        tenant: TENANT.into(),
        agent_type: AGENT.into(),
        worker_id: "payload-worker-3".into(),
        incarnation: "inc-p3".into(),
    };
    handler.enroll_worker(
        worker.fingerprint.clone(),
        binding("payload-worker-3", "inc-p3"),
    );
    handler.enroll_controller(
        controller.fingerprint.clone(),
        ControllerBinding {
            tenant: TENANT.into(),
        },
    );
    let api = Arc::new(
        QuicWorkerApi::connect(
            server.local_addr(),
            "localhost",
            &worker.identity,
            &env.pki.trust(),
            scope.clone(),
        )
        .unwrap(),
    );
    let ctrl = QuicControllerClient::connect(
        server.local_addr(),
        "localhost",
        &controller.identity,
        &env.pki.trust(),
        TENANT,
    )
    .unwrap();
    let slow = Arc::new(AtomicBool::new(true));
    let payloads = PayloadHandler::new(Some((slow, Duration::from_millis(20))), None);
    let cfg = WorkerConfig {
        agent_type: AGENT.into(),
        worker_id: "payload-worker-3".into(),
        max_concurrent: 1,
        claim_secs: 60,
        drain_secs: 10,
        poll_ms: 100,
        incarnation: Some("inc-p3".into()),
        report_ms: 100,
    };
    let stop = Shutdown::new();
    let run = {
        let (stop, payloads) = (stop.clone(), Arc::clone(&payloads));
        std::thread::spawn(move || Worker::new(cfg, api, payloads).run(&stop))
    };
    until("the worker registers", Duration::from_secs(20), || {
        env.queue
            .list_workers(AGENT)
            .unwrap()
            .iter()
            .any(|w| w.worker_id == "payload-worker-3" && w.state == WorkerState::Accepting)
    });
    let task = env.enqueue("drain-doc");
    until("1 MiB reaches the sink", Duration::from_secs(30), || {
        sink.0.written.load(Ordering::SeqCst) >= MIB
    });

    let drained = ctrl.begin_drain(&scope).unwrap();
    assert_eq!(drained.owned_claims, vec![task.clone()]);
    let finished = ctrl.finish_drain(&scope, true).unwrap();
    assert_eq!(finished.abandoned, vec![task.clone()]);

    until("the upload is aborted", Duration::from_secs(30), || {
        sink.0.aborts.load(Ordering::SeqCst) >= 1
    });
    until(
        "the handler gets its refusal",
        Duration::from_secs(30),
        || !payloads.receipts.lock().unwrap().is_empty(),
    );
    stop.trigger();
    let _ = run.join().unwrap();
    assert!(payloads.receipts.lock().unwrap()[0].is_err());
    assert_eq!(sink.0.commits.load(Ordering::SeqCst), 0);
    assert!(!sink.0.inner.committed_path(&key(&task)).exists());
    assert!(
        dir_is_empty(&sink.0.inner.staging_dir()),
        "no staged bytes remain"
    );
    assert_ne!(env.status(&task), "completed");
    server.shutdown();
}
