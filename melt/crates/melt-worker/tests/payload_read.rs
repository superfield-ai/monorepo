//! `worker.payload_read`: a database-free worker reads a stored payload from the API server over mutual-TLS QUIC,
//! with real Postgres (`melt_runtime::testpg`) behind the API server and the filesystem reference source in front
//! of the app (docs/design/scheduler.md, "Worker payload handoff").
//!
//! - A bound worker with a live claim reads 32 MiB through `QuicWorkerApi` and `PayloadOut::read_payload`, and the
//!   SHA-256 matches.
//! - Refusals before any byte is sent: no live claim (wrong token, completed task), another worker naming this
//!   worker's task and token, a caller certificate bound to another worker, a stored payload over the bound, and an
//!   expected SHA-256 the stored payload does not have. The source is never read for any of them.
//! - A source whose bytes do not match the SHA-256 it declared fails the read.
//! - Defeat run: with the read claim check off, the other-worker case fails.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{WorkerApiHandler, WorkerApiServer, WorkerBinding};
use melt_queue::payload::{
    FsPayloadSink, PayloadKey, PayloadLimits, PayloadSink, PayloadSource, SinkError, StoredPayload,
};
use melt_queue::{apply, NewTask, Queue};
use melt_quic::{Identity, Trust, STREAM_CHUNK};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_worker::transport::{QuicWorkerApi, WorkerScope};
use melt_worker::{Api, ApiError, Cancel, PayloadMeta, PayloadOut, PayloadRetry, Task};
use serde_json::json;
use sha2::{Digest, Sha256};

const MIB: u64 = 1024 * 1024;
const TENANT: &str = "tenant_a";
const AGENT: &str = "coder";
const WORKER: &str = "worker-a";
const NAME: &str = "document";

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

struct Pki {
    dir: PathBuf,
    ca: Vec<u8>,
}

impl Pki {
    fn new(dir: &Path) -> Pki {
        let dir = dir.join("pki");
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
                "/CN=melt-worker-payload-read-ca",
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
        let ca = std::fs::read(dir.join("ca.pem")).unwrap();
        Pki { dir, ca }
    }

    fn trust(&self) -> Trust {
        Trust::from_ca_pem(&self.ca).unwrap()
    }

    fn issue(&self, name: &str) -> Identity {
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
        Identity::from_pem(
            &std::fs::read(self.dir.join(&pem)).unwrap(),
            &std::fs::read(self.dir.join(&key)).unwrap(),
        )
        .unwrap()
    }
}

/// A deterministic body made on the fly, never held whole.
struct Pattern {
    len: u64,
    pos: u64,
    seed: u64,
}

impl Pattern {
    fn new(len: u64, seed: u64) -> Pattern {
        Pattern { len, pos: 0, seed }
    }

    fn sha256(len: u64, seed: u64) -> String {
        let mut w = HashWriter::default();
        std::io::copy(&mut Pattern::new(len, seed), &mut w).unwrap();
        w.hex()
    }
}

impl Read for Pattern {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = (self.len - self.pos).min(buf.len() as u64);
        for (i, b) in buf[..n as usize].iter_mut().enumerate() {
            let at = (self.pos + i as u64) ^ self.seed;
            *b = (at.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 29) as u8;
        }
        self.pos += n;
        Ok(n as usize)
    }
}

/// Hashes and counts what a read writes, without holding it.
#[derive(Default)]
struct HashWriter {
    hasher: Sha256,
    len: u64,
}

impl HashWriter {
    fn hex(&self) -> String {
        self.hasher
            .clone()
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

impl Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.hasher.update(buf);
        self.len += buf.len() as u64;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Wraps the filesystem reference source. Counts every open and every byte read from a payload body, and can
/// declare a SHA-256 the bytes do not have.
struct CountingSource {
    inner: FsPayloadSink,
    opens: AtomicUsize,
    body_bytes: Arc<AtomicU64>,
    lie_about_hash: AtomicBool,
}

struct CountedBody {
    inner: Box<dyn Read + Send>,
    bytes: Arc<AtomicU64>,
}

impl Read for CountedBody {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes.fetch_add(n as u64, Ordering::SeqCst);
        Ok(n)
    }
}

#[derive(Clone)]
struct SharedSource(Arc<CountingSource>);

impl PayloadSource for SharedSource {
    fn open(&self, key: &PayloadKey) -> Result<Option<StoredPayload>, SinkError> {
        self.0.opens.fetch_add(1, Ordering::SeqCst);
        let Some(mut stored) = self.0.inner.open(key)? else {
            return Ok(None);
        };
        if self.0.lie_about_hash.load(Ordering::SeqCst) {
            stored.sha256 = "0".repeat(64);
        }
        stored.body = Box::new(CountedBody {
            inner: stored.body,
            bytes: Arc::clone(&self.0.body_bytes),
        });
        Ok(Some(stored))
    }
}

fn opts(pg: &Scope, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

fn binding(worker: &str) -> WorkerBinding {
    WorkerBinding {
        tenant: TENANT.into(),
        agent_type: AGENT.into(),
        worker_id: worker.into(),
        incarnation: String::new(),
    }
}

fn scope(worker: &str) -> WorkerScope {
    WorkerScope {
        tenant: TENANT.into(),
        agent_type: AGENT.into(),
        worker_id: worker.into(),
        incarnation: String::new(),
    }
}

struct Env {
    _pg: Scope,
    dir: PathBuf,
    pki: Pki,
    queue: Arc<Queue>,
    handler: Arc<WorkerApiHandler>,
    server: WorkerApiServer,
    source: Arc<CountingSource>,
    api: QuicWorkerApi,
}

impl Env {
    fn new() -> Env {
        let pg = shared().scope();
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        apply(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap(),
        )
        .unwrap();
        let queue = Arc::new(Queue::new(Pool::new(
            opts(&pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
            8,
        )));
        let dir = scratch("mw-read");
        let pki = Pki::new(&dir);
        let source = Arc::new(CountingSource {
            inner: FsPayloadSink::new(dir.join("store")).unwrap(),
            opens: AtomicUsize::new(0),
            body_bytes: Arc::new(AtomicU64::new(0)),
            lie_about_hash: AtomicBool::new(false),
        });
        let handler = WorkerApiHandler::new(Arc::clone(&queue));
        handler.set_payload_source(Arc::new(SharedSource(Arc::clone(&source))));
        let worker = pki.issue(WORKER);
        handler.enroll_worker(worker.fingerprint(), binding(WORKER));
        let server = WorkerApiServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &pki.issue("api-server"),
            &pki.trust(),
            Arc::clone(&handler),
        )
        .unwrap();
        let api = QuicWorkerApi::connect(
            server.local_addr(),
            "localhost",
            &worker,
            &pki.trust(),
            scope(WORKER),
        )
        .unwrap();
        Env {
            _pg: pg,
            dir,
            pki,
            queue,
            handler,
            server,
            source,
            api,
        }
    }

    /// A client for another worker, enrolled under its own binding.
    fn other_worker(&self, name: &str, bound: WorkerBinding, claims: WorkerScope) -> QuicWorkerApi {
        let id = self.pki.issue(name);
        self.handler.enroll_worker(id.fingerprint(), bound);
        QuicWorkerApi::connect(
            self.server.local_addr(),
            "localhost",
            &id,
            &self.pki.trust(),
            claims,
        )
        .unwrap()
    }

    /// Enqueue one task and claim it as worker A. Returns the claimed task.
    fn claimed(&self, key: &str) -> melt_queue::Claimed {
        let id = self
            .queue
            .enqueue(&NewTask::new(
                AGENT,
                "evaluate",
                &json!({ "doc": key }),
                key,
            ))
            .unwrap()
            .id;
        let task = self.queue.claim(AGENT, WORKER, 60).unwrap().unwrap();
        assert_eq!(task.id, id);
        task
    }

    /// Store `len` bytes of pattern `seed` as the payload the app serves to `task`. Returns its SHA-256.
    fn store(&self, task: &str, len: u64, seed: u64) -> String {
        let key = PayloadKey {
            tenant: TENANT.into(),
            agent_type: AGENT.into(),
            task_id: task.into(),
            name: NAME.into(),
        };
        let mut up = self.source.inner.begin(&key).unwrap();
        let mut body = Pattern::new(len, seed);
        let mut buf = vec![0u8; STREAM_CHUNK];
        loop {
            let n = body.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            up.write(&buf[..n]).unwrap();
        }
        up.commit().unwrap();
        Pattern::sha256(len, seed)
    }

    fn read_with(
        api: &QuicWorkerApi,
        task: &str,
        token: &str,
        expected: Option<&str>,
    ) -> (Result<melt_worker::PayloadRead, ApiError>, HashWriter) {
        let mut out = HashWriter::default();
        let r = api.read_payload(task, token, NAME, expected, &mut out);
        (r, out)
    }

    fn untouched(&self) -> (usize, u64) {
        (
            self.source.opens.load(Ordering::SeqCst),
            self.source.body_bytes.load(Ordering::SeqCst),
        )
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.server.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn rejected_with(r: &Result<melt_worker::PayloadRead, ApiError>, code: &str) -> bool {
    matches!(r, Err(ApiError::Rejected(m)) if m.starts_with(code))
}

#[test]
fn a_bound_worker_with_a_live_claim_reads_32_mib_and_its_hash_matches() {
    let env = Env::new();
    let task = env.claimed("big");
    let len = 32 * MIB;
    let sha = env.store(&task.id, len, 1);

    // Through the transport directly.
    let (r, out) = Env::read_with(&env.api, &task.id, &task.token, None);
    let read = r.unwrap();
    assert_eq!(read.length, len);
    assert_eq!(read.sha256, sha);
    assert_eq!((out.len, out.hex()), (len, sha.clone()));

    // Through the handler's view, which holds the claim token, with the expected hash named.
    let handler_task = Task {
        id: task.id.clone(),
        job_type: "evaluate".into(),
        payload: json!({}),
        idempotency_key: "big".into(),
        attempt: 1,
        max_attempts: 3,
        token: task.token.clone(),
        traceparent: None,
    };
    let cancel = Cancel::default();
    let view = PayloadOut::new(&env.api, &handler_task, &cancel, PayloadRetry::default());
    let mut out = HashWriter::default();
    let read = view
        .read_payload(&PayloadMeta { name: NAME.into() }, Some(&sha), &mut out)
        .unwrap();
    assert_eq!((read.length, read.sha256), (len, sha.clone()));
    assert_eq!((out.len, out.hex()), (len, sha));
    assert!(
        env.handler.payload_claim_queries() >= 4,
        "the claim was proven at open and after the last byte of each read"
    );
}

#[test]
fn a_read_without_the_live_claim_is_refused_before_any_byte_is_sent() {
    let env = Env::new();
    let live = env.claimed("live");
    env.store(&live.id, 256 * 1024, 2);
    for (token, what) in [
        ("00000000-0000-4000-8000-000000000001", "wrong token"),
        ("not-a-uuid", "malformed token"),
    ] {
        let (r, out) = Env::read_with(&env.api, &live.id, token, None);
        assert!(rejected_with(&r, "invalid_token"), "{what}: {r:?}");
        assert_eq!(out.len, 0, "{what}");
    }

    // A completed task: its token is no longer a live claim.
    let done = env.claimed("done");
    env.store(&done.id, 256 * 1024, 3);
    env.queue.start(&done.id, &done.token).unwrap();
    env.queue.submitting(&done.id, &done.token).unwrap();
    env.queue.complete(&done.id, &done.token).unwrap();
    let (r, out) = Env::read_with(&env.api, &done.id, &done.token, None);
    assert!(rejected_with(&r, "invalid_token"), "completed task: {r:?}");
    assert_eq!(out.len, 0);

    assert_eq!(env.untouched(), (0, 0), "the source was never opened");
}

/// Worker B, enrolled as itself, names worker A's task and live token. Returns why the API did not refuse it, if
/// it did not.
fn other_worker_case(env: &Env) -> Result<(), String> {
    let task = env.claimed("foreign");
    env.store(&task.id, 512 * 1024, 4);
    let b = env.other_worker("worker-b", binding("worker-b"), scope("worker-b"));
    let (r, out) = Env::read_with(&b, &task.id, &task.token, None);
    if !rejected_with(&r, "invalid_token") {
        return Err(format!("expected invalid_token, got {r:?}"));
    }
    if out.len != 0 || env.untouched() != (0, 0) {
        return Err(format!(
            "bytes moved: {} received, source {:?}",
            out.len,
            env.untouched()
        ));
    }
    Ok(())
}

#[test]
fn another_worker_cannot_read_a_task_it_does_not_hold() {
    let env = Env::new();
    other_worker_case(&env).unwrap();

    // A certificate bound to worker C that claims to be worker A is refused by the caller binding, before any
    // claim query.
    let task = env.claimed("spoofed");
    env.store(&task.id, 64 * 1024, 5);
    let c = env.other_worker("worker-c", binding("worker-c"), scope(WORKER));
    let queries = env.handler.payload_claim_queries();
    let (r, out) = Env::read_with(&c, &task.id, &task.token, None);
    // SCOUT(melt-protocol-dead-surface-removal) TEST: asserts the `worker_mismatch` code that goes if worker scope
    // comes from the fingerprint. The defeat test below calls `set_payload_read_claim_check`, which then needs the
    // `defeat` feature.
    assert!(rejected_with(&r, "worker_mismatch"), "{r:?}");
    assert_eq!(out.len, 0);
    assert_eq!(env.handler.payload_claim_queries(), queries);
    assert_eq!(env.untouched(), (0, 0));
}

#[test]
fn defeat_run_without_the_read_claim_check_the_other_worker_case_fails() {
    let env = Env::new();
    env.handler.set_payload_read_claim_check(false);
    let err = other_worker_case(&env)
        .expect_err("with the read claim check off, the other-worker case must fail");
    // Worker B read worker A's bytes.
    assert!(err.contains("Ok(PayloadRead"), "{err}");
}

#[test]
fn a_stored_payload_over_the_bound_is_refused_before_any_byte_is_sent() {
    let env = Env::new();
    env.handler.set_payload_limits(PayloadLimits {
        max_bytes: MIB,
        ..PayloadLimits::default()
    });
    let task = env.claimed("over");
    env.store(&task.id, 2 * MIB, 6);
    let (r, out) = Env::read_with(&env.api, &task.id, &task.token, None);
    assert!(rejected_with(&r, "payload_too_large"), "{r:?}");
    assert_eq!(out.len, 0);
    assert_eq!(
        env.untouched(),
        (1, 0),
        "opened to learn its length, never read"
    );

    // Exactly at the bound is served.
    let at = env.claimed("at-bound");
    let sha = env.store(&at.id, MIB, 7);
    let (r, out) = Env::read_with(&env.api, &at.id, &at.token, None);
    assert_eq!(r.unwrap().sha256, sha);
    assert_eq!(out.len, MIB);
}

#[test]
fn a_hash_mismatch_fails_the_read() {
    let env = Env::new();
    let task = env.claimed("hash");
    let sha = env.store(&task.id, 3 * MIB, 8);

    // The caller expects another hash: refused before any byte.
    let (r, out) = Env::read_with(&env.api, &task.id, &task.token, Some(&"a".repeat(64)));
    assert!(rejected_with(&r, "payload_hash_mismatch"), "{r:?}");
    assert_eq!(out.len, 0);
    assert_eq!(env.untouched(), (1, 0));

    // The source declares a hash its bytes do not have: the server resets the stream at the end, and the read
    // fails even though bytes arrived.
    env.source.lie_about_hash.store(true, Ordering::SeqCst);
    let (r, _) = Env::read_with(&env.api, &task.id, &task.token, None);
    assert!(
        r.is_err(),
        "a source whose bytes do not match must fail: {r:?}"
    );

    // The honest source still serves the same task.
    env.source.lie_about_hash.store(false, Ordering::SeqCst);
    let (r, out) = Env::read_with(&env.api, &task.id, &task.token, Some(&sha));
    assert_eq!(r.unwrap().sha256, sha);
    assert_eq!(out.hex(), sha);
}

#[test]
fn a_task_with_no_stored_payload_is_not_found() {
    let env = Env::new();
    let task = env.claimed("empty");
    let (r, out) = Env::read_with(&env.api, &task.id, &task.token, None);
    assert!(rejected_with(&r, "payload_not_found"), "{r:?}");
    assert_eq!(out.len, 0);
}
