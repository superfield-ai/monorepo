//! The product worker host against real components: a real `WorkerApiServer` over mutual-TLS QUIC, Postgres from
//! `melt_runtime::testpg`, the real `melt-inference` client, and the model-service double (`melt_test::model`).
//!
//! - A two-step prompt flow ends `Done`, and the log the API server holds folds to the driver's final state.
//! - A batch step parks the task after one submission. The woken task, on a new handler with a new client, adopts the
//!   batch (one adopt span) and submits nothing. Defeat run: with adopt off the batch is submitted twice.
//! - A flow with a run step is refused by step id before any model call or log append. Defeat run: with the check off
//!   a prompt step reaches the model.
//! - A model refusal ends the flow as refused, with one request for the step.
//! - `flow.log.append` is idempotent on `(seq, event)`, refuses another event or another flow digest with 409, and
//!   refuses a caller with no live claim with 409 `invalid_token`, storing nothing.
//! - Step replies at rest: with encryption (melt-data's key service, the default every other test here takes) no
//!   `flow_events` row holds a reply's text and the done payload has every reply whole. With replies kept out, the
//!   rows hold a digest and a reference, and a two-step flow and a parked batch's adoption on replay both finish.
//! - An execution runs under the flow digest it began with. A task parked on a batch, woken after the product
//!   approved a changed flow, finishes on the old flow and uses the batch result; a new task runs the new flow. A
//!   product that no longer supplies the started flow ends the task with `started_flow_unavailable`, before any model
//!   call. Defeat run: a source that answers only the current approved flow ends the woken task terminal.
//! - A refused key lease ends a batch step's first attempt as a retry that starts `request_not_sent`, with no
//!   `step_pending` row and no model request. A single call retries with the client's own error. The other cases that
//!   keep the client's own error, and the defeat run of the record order, are in `tests/multi_batch.rs`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anomaly::conventions::Resource;
use anomaly::model::SpanRow;
use forge_flow::parse_flow_yaml;
use forge_flow_model::event_log::{decode_line, encode_line, fold, Entry, LogRecord};
use forge_flow_model::reduce::Event;
use forge_flow_model::types::Flow;
use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_flow::host::{DonePayload, FlowHandler, FlowSource, FlowWanted};
use melt_flow::log_store::{flow_digest, AppOps, OP_APPEND, OP_REPLAY};
use melt_flow::prompt_port::{RequestBuilder, RequestNotSent, StepRequest};
use melt_flow::reply_protection::{ReplyAt, ReplyProtection, ReplyVault};
use std::collections::HashMap;
// SCOUT(orphan-code-keep-or-delete-decisions) TEST: decision pending: a melt-inference delete forces this test import, and the test, to change.
use melt_inference::{
    ApiKey, ClientConfig, CredentialError, CredentialSource, InferenceClient, InferenceRequest,
    Rates, ReferenceProvider, RetryPolicy, StaticKey,
};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{WorkerApiHandler, WorkerApiServer, WorkerBinding};
use melt_queue::{NewTask, Queue};
use melt_quic::{Identity, Trust};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_test::model::{ModelDouble, Reply};
use melt_worker::transport::{QuicWorkerApi, WorkerScope};
use melt_worker::{Api, Handler, Outcome, Task};
use serde_json::{json, Value};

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
                "/CN=melt-flow-host-ca",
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

const TENANT: &str = "tenant_a";
const AGENT: &str = "coder";
const WORKER: &str = "worker-run";
const JOB: &str = "flow";

const RATES: Rates = Rates {
    input_per_mtok: 3_000_000,
    output_per_mtok: 15_000_000,
    cache_read_per_mtok: 300_000,
    cache_write_per_mtok: 3_750_000,
};

const TWO_PROMPTS: &str = "name: two
steps:
  - id: s1
    prompt: first
    default: s2
  - id: s2
    prompt: second
";

const BATCH_THEN_CALL: &str = "name: batch-then-call
steps:
  - id: b1
    prompt: grade the document
    default: s2
  - id: s2
    prompt: summarize the grade
";

const PROMPT_THEN_RUN: &str = "name: prompt-then-run
steps:
  - id: s1
    prompt: first
    default: build
  - id: build
    run: echo hi
";

/// `BATCH_THEN_CALL` as a product changes it: another prompt for `s2` and a third step.
const BATCH_THEN_CALL_V2: &str = "name: batch-then-call
steps:
  - id: b1
    prompt: grade the document
    default: s2
  - id: s2
    prompt: summarize the grade in one line
    default: s3
  - id: s3
    prompt: name the next action
";

const ONE_PROMPT: &str = "name: one
steps:
  - id: s1
    prompt: only
";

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

fn admin(pg: &Scope) -> Connection {
    Connection::connect(&opts(pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap()
}

struct Env {
    pg: Scope,
    dir: PathBuf,
    queue: Queue,
    server: WorkerApiServer,
    api: Arc<QuicWorkerApi>,
    rt: tokio::runtime::Runtime,
    double: ModelDouble,
    keys: std::cell::Cell<u32>,
}

/// A product-side reply store, in memory.
#[derive(Default)]
struct Vault(Mutex<HashMap<String, String>>);

impl ReplyVault for Vault {
    fn put(&self, at: &ReplyAt<'_>, reply: &str) -> Result<String, String> {
        let reference = format!("{}/{}/{}", at.tenant, at.execution, at.seq);
        self.0
            .lock()
            .unwrap()
            .insert(reference.clone(), reply.into());
        Ok(reference)
    }
    fn get(&self, _: &ReplyAt<'_>, reference: &str) -> Result<String, String> {
        self.0
            .lock()
            .unwrap()
            .get(reference)
            .cloned()
            .ok_or_else(|| format!("no reply {reference}"))
    }
}

/// Replies encrypted with melt-data's key service: the choice a product takes by default.
fn encrypted() -> ReplyProtection {
    ReplyProtection::encrypted(Arc::new(
        melt_cred::kms::Kms::new(vec![(1, [5u8; melt_cred::kms::KEY_LEN])]).unwrap(),
    ))
}

impl Env {
    fn new() -> Env {
        Env::with(encrypted())
    }

    fn with(replies: ReplyProtection) -> Env {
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
        let mut conn = admin(&pg);
        melt_queue::apply(&mut conn).unwrap();
        melt_flow::log_ops::apply(&mut conn, &pg.name("app_rw")).unwrap();
        let app = || {
            Pool::new(
                opts(&pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
                4,
            )
        };
        let handler = WorkerApiHandler::new(Arc::new(Queue::new(app())));
        melt_flow::log_ops::register(&handler, app(), &[AGENT], replies).unwrap();
        let dir = scratch("mf-host");
        let pki = Pki::new(&dir);
        let id = pki.issue(WORKER);
        handler.enroll_worker(id.fingerprint(), binding(WORKER));
        let server = WorkerApiServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            &pki.issue("api-server"),
            &pki.trust(),
            Arc::clone(&handler),
        )
        .unwrap();
        let api = Arc::new(
            QuicWorkerApi::connect(
                server.local_addr(),
                "localhost",
                &id,
                &pki.trust(),
                scope(WORKER),
            )
            .unwrap(),
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        let double = rt.block_on(ModelDouble::start());
        Env {
            queue: Queue::new(app()),
            pg,
            dir,
            server,
            api,
            rt,
            double,
            keys: std::cell::Cell::new(0),
        }
    }

    /// A client at the double, and the spans it emits.
    fn client(&self) -> (Arc<InferenceClient>, Arc<Mutex<Vec<SpanRow>>>) {
        self.client_with(StaticKey(ApiKey::new("sk-test-key")))
    }

    fn client_with(
        &self,
        keys: impl CredentialSource + 'static,
    ) -> (Arc<InferenceClient>, Arc<Mutex<Vec<SpanRow>>>) {
        let spans: Arc<Mutex<Vec<SpanRow>>> = Arc::default();
        let mut cfg = ClientConfig::new(
            self.double.url(),
            1_000_000_000,
            RATES,
            Resource::new("melt-flow-test", "0.1.0", "acme", "docs").with_deployment("dep-1"),
        );
        cfg.retry = RetryPolicy {
            max_attempts: 2,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(10),
        };
        let sink = Arc::clone(&spans);
        cfg.on_span = Some(Arc::new(move |row| sink.lock().unwrap().push(row)));
        let http = melt_http::Client::builder()
            .timeout(Duration::from_secs(5))
            .build();
        let client = InferenceClient::new(http, ReferenceProvider::new(), keys, cfg);
        (Arc::new(client), spans)
    }

    /// The handler a product registers: `yaml` is the approved flow, and steps whose id starts with `b` are batches.
    fn handler(&self, client: Arc<InferenceClient>, yaml: &'static str) -> FlowHandler {
        let flow: Arc<FlowSource> =
            Arc::new(move |_, _| parse_flow_yaml(yaml).map_err(|e| e.to_string()));
        self.handler_with(client, flow)
    }

    /// The handler a product registers, with its own flow source.
    fn handler_with(&self, client: Arc<InferenceClient>, flow: Arc<FlowSource>) -> FlowHandler {
        let build: Arc<RequestBuilder> = Arc::new(|step, prompt| {
            let request = InferenceRequest::new("model-a", prompt, 64);
            Ok(if step.id.starts_with('b') {
                StepRequest::Items(vec![("only".to_string(), request)])
            } else {
                StepRequest::Call(request)
            })
        });
        FlowHandler::new(
            Arc::clone(&self.api) as Arc<dyn AppOps>,
            client,
            flow,
            build,
        )
        .with_wake_after(Duration::from_secs(1))
    }

    /// Enqueue one flow task and claim it as the worker.
    fn claimed(&self) -> Task {
        let n = self.keys.get() + 1;
        self.keys.set(n);
        self.queue
            .enqueue(&NewTask::new(
                AGENT,
                JOB,
                &json!({ "doc": "d1" }),
                &format!("flow-{n}"),
            ))
            .unwrap();
        self.claim().expect("the task is claimable")
    }

    fn claim(&self) -> Option<Task> {
        for _ in 0..100 {
            if let Some(task) = self.api.claim(AGENT, WORKER, 60).unwrap() {
                return Some(task);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    fn rows(&self, task: &Task) -> i64 {
        admin(&self.pg)
            .query(
                "select count(*)::text from flow_events where execution_id = $1",
                &[Some(&task.id)],
            )
            .unwrap()
            .rows[0][0]
            .as_deref()
            .unwrap()
            .parse()
            .unwrap()
    }

    fn posts(&self, path: &str) -> usize {
        self.double
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && r.path == path)
            .count()
    }

    /// The log the API server holds for `task`, decoded.
    fn replayed(&self, task: &Task) -> Vec<LogRecord> {
        let (status, body) = self.api.app_op(OP_REPLAY, task, json!({})).unwrap();
        assert_eq!(status, 200, "{body}");
        body["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| decode_line(l.as_str().unwrap()).unwrap())
            .collect()
    }

    /// Let a parked batch end at the double.
    fn end_batches(&self) {
        self.double.with(|s| {
            s.polls_before_end = 0;
            for b in s.batches.values_mut() {
                b.polls_left = 0;
            }
        });
    }

    /// Park the claimed task the way the worker does, and claim it again.
    fn wake(&self, task: &Task) -> Task {
        self.api.park(&task.id, &task.token, 0).unwrap();
        let woken = self.claim().expect("a parked task wakes");
        assert_eq!(woken.id, task.id);
        woken
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.server.shutdown();
        self.double.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = &self.rt;
    }
}

fn batch_adopt_spans(spans: &Arc<Mutex<Vec<SpanRow>>>) -> usize {
    spans
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.name == "melt.inference.batch.adopt")
        .count()
}

fn stopped(text: &str, stop_reason: &str) -> Value {
    json!({
        "id": "msg_01",
        "type": "message",
        "role": "assistant",
        "model": "model-a",
        "content": [{"type": "text", "text": text}],
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {"input_tokens": 7, "output_tokens": 3}
    })
}

#[test]
fn single_calls_finish_and_log_folds_to_state() {
    let env = Env::new();
    let (client, _) = env.client();
    let handler = env.handler(client, TWO_PROMPTS);
    let task = env.claimed();
    let outcome = handler.handle(&task);
    let Outcome::Done(body) = &outcome else {
        panic!("{outcome:?}")
    };
    let body: Value = serde_json::from_slice(body).unwrap();
    assert_eq!(body["replies"].as_array().map(Vec::len), Some(2), "{body}");
    assert_eq!(env.posts("/v1/messages"), 2, "one call per step");
    let state = handler.last_state().expect("the run reached a conclusion");
    assert!(state.closed);
    let log = env.replayed(&task);
    assert!(!log.is_empty());
    let flow = parse_flow_yaml(TWO_PROMPTS).unwrap();
    assert_eq!(fold(&flow, &log), state);
}

#[test]
fn batch_step_parks_the_task() {
    let env = Env::new();
    env.double.with(|s| s.polls_before_end = 1000);
    let (client, _) = env.client();
    let handler = env.handler(client, BATCH_THEN_CALL);
    let task = env.claimed();
    let outcome = handler.handle(&task);
    assert_eq!(
        outcome,
        Outcome::Parked {
            wake_after: Duration::from_secs(1)
        }
    );
    assert_eq!(env.posts("/v1/messages/batches"), 1);
    assert_eq!(env.posts("/v1/messages"), 0, "the next step waits");
}

/// Run the batch flow to its park, end the batch at the double, and run the woken task on a new handler with a new
/// client. Returns the second outcome, the number of batch submissions and the number of adopt spans.
fn park_then_wake(defeat_adopt: bool) -> (Outcome, usize, usize) {
    park_then_wake_with(Env::new(), defeat_adopt)
}

fn park_then_wake_with(env: Env, defeat_adopt: bool) -> (Outcome, usize, usize) {
    env.double.with(|s| s.polls_before_end = 1000);
    let (first_client, _) = env.client();
    let first = env.handler(first_client, BATCH_THEN_CALL);
    let task = env.claimed();
    assert!(matches!(first.handle(&task), Outcome::Parked { .. }));
    env.end_batches();
    let woken = env.wake(&task);
    let (second_client, spans) = env.client();
    let mut second = env.handler(second_client, BATCH_THEN_CALL);
    if defeat_adopt {
        second = second.defeat_adopt_for_test();
    }
    let outcome = second.handle(&woken);
    (
        outcome,
        env.posts("/v1/messages/batches"),
        batch_adopt_spans(&spans),
    )
}

#[test]
fn replay_adopts_the_batch_and_submits_nothing() {
    let (outcome, submissions, adopts) = park_then_wake(false);
    assert!(matches!(outcome, Outcome::Done(_)), "{outcome:?}");
    assert_eq!(submissions, 1, "the double counts one batch submission");
    assert_eq!(adopts, 1, "one melt.inference.batch.adopt span");
}

#[test]
fn defeat_run_without_adopt_the_batch_is_submitted_twice() {
    // With the adopt path off the replay test's assertions fail: it expects one submission and one adopt span.
    let (_, submissions, adopts) = park_then_wake(true);
    assert_eq!(submissions, 2, "the reissue paid for the batch again");
    assert_eq!(adopts, 0);
}

#[test]
fn run_step_is_refused_by_name_before_any_step() {
    let env = Env::new();
    let (client, _) = env.client();
    let handler = env.handler(client, PROMPT_THEN_RUN);
    let task = env.claimed();
    match handler.handle(&task) {
        Outcome::Terminal(text) => {
            assert!(text.contains("build"), "names the step: {text}");
            assert!(text.contains("run"), "names the kind: {text}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(env.double.count(), 0, "the model saw nothing");
    assert_eq!(env.rows(&task), 0, "nothing was logged");
}

#[test]
fn defeat_run_without_the_check_a_prompt_step_starts() {
    let env = Env::new();
    let (client, _) = env.client();
    let handler = env
        .handler(client, PROMPT_THEN_RUN)
        .defeat_run_check_for_test();
    let task = env.claimed();
    let _ = handler.handle(&task);
    // With the check off the run_step test's zero-request assertion fails: the first prompt step reached the model.
    assert_eq!(env.double.count(), 1);
    assert!(env.rows(&task) > 0);
}

#[test]
fn model_refusal_is_a_conclusion_and_is_not_retried() {
    let env = Env::new();
    env.double.push(Reply::json(
        200,
        stopped("I can't help with that.", "refusal"),
    ));
    let (client, _) = env.client();
    let handler = env.handler(client, ONE_PROMPT);
    let task = env.claimed();
    match handler.handle(&task) {
        Outcome::Terminal(text) => assert!(text.contains("refused"), "{text}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(env.posts("/v1/messages"), 1, "one request for the step");
}

fn event(seq: u64, exec: &str) -> String {
    encode_line(&LogRecord {
        seq,
        entry: Entry::Event(Event::Started {
            exec_id: exec.into(),
            budget: None,
            strategies: Default::default(),
            now: 1,
        }),
    })
}

#[test]
fn append_is_idempotent_and_bound_to_the_flow_digest() {
    let env = Env::new();
    let task = env.claimed();
    let call = |digest: &str, lines: Vec<String>| {
        env.api
            .app_op(
                OP_APPEND,
                &task,
                json!({ "flow_digest": digest, "records": lines }),
            )
            .unwrap()
    };
    let (status, body) = call("d1", vec![event(0, "x")]);
    assert_eq!((status, body["stored"].as_u64()), (200, Some(1)), "{body}");
    let (status, body) = call("d1", vec![event(0, "x")]);
    assert_eq!((status, body["stored"].as_u64()), (200, Some(0)), "{body}");
    assert_eq!(env.rows(&task), 1, "a repeated seq stores one row");
    let (status, body) = call("d1", vec![event(0, "another")]);
    assert_eq!(
        (status, body["error"].as_str()),
        (409, Some("seq_conflict"))
    );
    let (status, body) = call("d2", vec![event(1, "x")]);
    assert_eq!(
        (status, body["error"].as_str()),
        (409, Some("flow_digest_mismatch"))
    );
    let (status, body) = call("d1", vec![event(5, "x")]);
    assert_eq!((status, body["error"].as_str()), (409, Some("seq_gap")));
    assert_eq!(env.rows(&task), 1, "no refusal stored a row");
}

#[test]
fn append_needs_a_live_claim() {
    let env = Env::new();
    let task = env.claimed();
    let stale = Task {
        token: "not-the-claim".into(),
        ..task.clone()
    };
    let (status, body) = env
        .api
        .app_op(
            OP_APPEND,
            &stale,
            json!({ "flow_digest": "d1", "records": [event(0, "x")] }),
        )
        .unwrap();
    assert_eq!(
        (status, body["error"].as_str()),
        (409, Some("invalid_token")),
        "{body}"
    );
    assert_eq!(env.rows(&task), 0, "nothing was stored");
}

/// Every `flow_events` row of `task`, as Postgres holds it.
fn stored_rows(env: &Env, task: &Task) -> Vec<String> {
    admin(&env.pg)
        .query(
            "select record::text from flow_events where execution_id = $1 order by seq",
            &[Some(&task.id)],
        )
        .unwrap()
        .rows
        .into_iter()
        .map(|r| r[0].clone().unwrap())
        .collect()
}

/// Run TWO_PROMPTS with distinctive replies. Returns the done payload, the stored rows, and the replies.
fn two_secret_replies(env: &Env) -> (DonePayload, Vec<String>, [&'static str; 2]) {
    let secrets = [
        "confidential knowledge base answer one",
        "confidential knowledge base answer two",
    ];
    for text in secrets {
        env.double.push(Reply::json(200, stopped(text, "end_turn")));
    }
    let (client, _) = env.client();
    let handler = env.handler(client, TWO_PROMPTS);
    let task = env.claimed();
    let outcome = handler.handle(&task);
    let Outcome::Done(body) = &outcome else {
        panic!("{outcome:?}")
    };
    let payload = DonePayload::decode(body).unwrap();
    let flow = parse_flow_yaml(TWO_PROMPTS).unwrap();
    assert_eq!(
        fold(&flow, &env.replayed(&task)),
        handler.last_state().unwrap(),
        "the replayed log folds to the driver's state"
    );
    (payload, stored_rows(env, &task), secrets)
}

#[test]
fn encrypted_replies_are_ciphertext_in_postgres_and_whole_in_the_payload() {
    let env = Env::new();
    let (payload, rows, secrets) = two_secret_replies(&env);
    let responses: Vec<&str> = payload
        .replies
        .iter()
        .map(|r| r.response.as_str())
        .collect();
    assert_eq!(responses, secrets);
    let sealed = rows
        .iter()
        .filter(|r| r.contains("reply_protection"))
        .count();
    assert_eq!(sealed, 2, "{rows:?}");
    for row in &rows {
        assert!(!row.contains("confidential"), "a row holds a reply: {row}");
    }
}

#[test]
fn kept_out_replies_leave_a_digest_in_postgres_and_replay_whole() {
    let vault = Arc::new(Vault::default());
    let env = Env::with(ReplyProtection::kept_out(vault.clone()));
    let (payload, rows, secrets) = two_secret_replies(&env);
    let responses: Vec<&str> = payload
        .replies
        .iter()
        .map(|r| r.response.as_str())
        .collect();
    assert_eq!(responses, secrets);
    for row in &rows {
        assert!(!row.contains("confidential"), "a row holds a reply: {row}");
    }
    assert_eq!(rows.iter().filter(|r| r.contains("\"sha256\"")).count(), 2);
    assert_eq!(vault.0.lock().unwrap().len(), 2);
}

#[test]
fn kept_out_replies_still_adopt_the_batch_on_replay() {
    let env = Env::with(ReplyProtection::kept_out(Arc::new(Vault::default())));
    let (outcome, submissions, adopts) = park_then_wake_with(env, false);
    assert!(matches!(outcome, Outcome::Done(_)), "{outcome:?}");
    assert_eq!(submissions, 1);
    assert_eq!(adopts, 1);
}

/// The product's flow versions: every version it keeps, by digest, and the one approved now.
#[derive(Clone)]
struct Versions(Arc<Mutex<(String, HashMap<String, Flow>)>>);

impl Versions {
    fn new(yaml: &str) -> Versions {
        let versions = Versions(Arc::new(Mutex::new((String::new(), HashMap::new()))));
        versions.approve(yaml);
        versions
    }

    /// Approve `yaml` as the current flow, keeping every earlier version. Returns its digest.
    fn approve(&self, yaml: &str) -> String {
        let flow = parse_flow_yaml(yaml).unwrap();
        let digest = flow_digest(&flow);
        let mut held = self.0.lock().unwrap();
        held.0 = digest.clone();
        held.1.insert(digest.clone(), flow);
        digest
    }

    /// Drop a version the product no longer keeps.
    fn forget(&self, digest: &str) {
        self.0.lock().unwrap().1.remove(digest);
    }

    /// The source a product registers: the approved flow for a new task, the started one for a resumed task.
    fn source(&self) -> Arc<FlowSource> {
        let versions = self.clone();
        Arc::new(move |_, wanted| {
            let held = versions.0.lock().unwrap();
            let digest = match wanted {
                FlowWanted::Approved => held.0.as_str(),
                FlowWanted::Started(digest) => digest,
            };
            held.1
                .get(digest)
                .cloned()
                .ok_or_else(|| format!("no flow version {digest} is kept"))
        })
    }

    /// Defeat run only: the current-flow load, which answers the approved flow whatever the host asks for.
    fn current_only(&self) -> Arc<FlowSource> {
        let versions = self.clone();
        Arc::new(move |_, _| {
            let held = versions.0.lock().unwrap();
            Ok(held.1[&held.0].clone())
        })
    }
}

/// The digests the stored rows of `task` were appended under.
fn stored_digests(env: &Env, task: &Task) -> Vec<String> {
    admin(&env.pg)
        .query(
            "select distinct flow_digest from flow_events where execution_id = $1",
            &[Some(&task.id)],
        )
        .unwrap()
        .rows
        .into_iter()
        .map(|r| r[0].clone().unwrap())
        .collect()
}

fn steps(outcome: &Outcome) -> Vec<String> {
    let Outcome::Done(bytes) = outcome else {
        panic!("the task did not finish: {outcome:?}")
    };
    DonePayload::decode(bytes)
        .unwrap()
        .replies
        .into_iter()
        .map(|r| r.step)
        .collect()
}

/// Park a task on the batch of `BATCH_THEN_CALL`, approve `BATCH_THEN_CALL_V2`, end the batch, and wake the task.
/// Returns the env, the woken task, the product's versions, and the two digests.
fn park_then_change() -> (Env, Task, Versions, String, String) {
    let env = Env::new();
    env.double.with(|s| s.polls_before_end = 1000);
    let versions = Versions::new(BATCH_THEN_CALL);
    let old = flow_digest(&parse_flow_yaml(BATCH_THEN_CALL).unwrap());
    let (client, _) = env.client();
    let first = env.handler_with(client, versions.source());
    let task = env.claimed();
    assert!(matches!(first.handle(&task), Outcome::Parked { .. }));
    let new = versions.approve(BATCH_THEN_CALL_V2);
    assert_ne!(old, new, "the change gives another digest");
    env.end_batches();
    let woken = env.wake(&task);
    (env, woken, versions, old, new)
}

#[test]
fn a_parked_execution_finishes_on_the_flow_it_began_with_after_a_change() {
    let (env, woken, versions, old, _) = park_then_change();
    let (client, spans) = env.client();
    let second = env.handler_with(client, versions.source());
    let outcome = second.handle(&woken);
    assert_eq!(
        steps(&outcome),
        ["b1", "s2"],
        "the old flow's steps, not s3"
    );
    let Outcome::Done(bytes) = &outcome else {
        unreachable!()
    };
    let b1 = &DonePayload::decode(bytes).unwrap().replies[0];
    assert_eq!(b1.verdict, forge_flow_model::reduce::Verdict::Finished);
    assert!(!b1.response.is_empty(), "the batch result is used");
    assert_eq!(
        env.posts("/v1/messages/batches"),
        1,
        "the batch is not paid twice"
    );
    assert_eq!(
        batch_adopt_spans(&spans),
        1,
        "the woken task adopts the batch"
    );
    assert_eq!(
        stored_digests(&env, &woken),
        [old],
        "every event is under the old digest"
    );
}

#[test]
fn a_new_task_after_the_change_runs_the_new_flow() {
    let (env, woken, versions, _, new) = park_then_change();
    let (client, _) = env.client();
    let handler = env.handler_with(client, versions.source());
    assert!(matches!(handler.handle(&woken), Outcome::Done(_)));
    let mut task = env.claimed();
    let outcome = loop {
        match handler.handle(&task) {
            Outcome::Parked { .. } => {
                env.end_batches();
                task = env.wake(&task);
            }
            other => break other,
        }
    };
    assert_eq!(steps(&outcome), ["b1", "s2", "s3"]);
    assert_eq!(stored_digests(&env, &task), [new]);
}

#[test]
fn a_started_flow_the_product_no_longer_keeps_ends_the_task_by_name() {
    let (env, woken, versions, old, _) = park_then_change();
    versions.forget(&old);
    let rows = env.rows(&woken);
    let (client, spans) = env.client();
    let second = env.handler_with(client, versions.source());
    match second.handle(&woken) {
        Outcome::Terminal(text) => {
            assert!(text.starts_with("started_flow_unavailable"), "{text}");
            assert!(text.contains(&old), "names the digest: {text}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(batch_adopt_spans(&spans), 0, "no model call");
    assert_eq!(env.posts("/v1/messages"), 0);
    assert_eq!(env.rows(&woken), rows, "nothing was logged");
}

#[test]
fn defeat_run_the_current_flow_load_ends_the_woken_task_terminal() {
    // A source that answers only the approved flow is the current-flow load this feature replaced. The first test
    // then fails: the woken task ends terminal instead of finishing on the old flow.
    let (env, woken, versions, _, _) = park_then_change();
    let (client, spans) = env.client();
    let second = env.handler_with(client, versions.current_only());
    let outcome = second.handle(&woken);
    assert!(matches!(outcome, Outcome::Terminal(_)), "{outcome:?}");
    assert_eq!(batch_adopt_spans(&spans), 0, "the batch result is lost");
}

/// A lease service that refuses every lease, as Melt's refuses one asked for longer than its maximum.
struct RefusedLease;

impl CredentialSource for RefusedLease {
    fn load(&self) -> Result<ApiKey, CredentialError> {
        Err(CredentialError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the lease was refused",
        )))
    }
}

/// Run `yaml` under a lease that is refused. Returns the retry text, after checking that the task logged no
/// `step_pending` row, reserved nothing and reached no model.
fn refused_lease_retry(env: &Env, yaml: &'static str) -> String {
    let (client, _) = env.client_with(RefusedLease);
    let handler = env.handler(Arc::clone(&client), yaml);
    let task = env.claimed();
    let why = match handler.handle(&task) {
        Outcome::Retry(why) => why,
        other => panic!("expected a retry, got {other:?}"),
    };
    assert!(why.contains("the lease was refused"), "{why}");
    let log = env.replayed(&task);
    assert!(!log.is_empty(), "the flow began");
    assert!(
        !log.iter()
            .any(|r| matches!(r.entry, Entry::Event(Event::StepPending { .. }))),
        "no step_pending record: {log:?}"
    );
    assert_eq!(client.ledger().reserved_micros, 0);
    assert_eq!(env.double.count(), 0, "the model saw nothing");
    why
}

#[test]
fn a_refused_key_lease_ends_the_task_unsent_with_no_step_pending() {
    let why = refused_lease_retry(&Env::new(), BATCH_THEN_CALL);
    assert!(RequestNotSent::matches(&why), "{why}");
    assert!(why.contains("step b1 "), "{why}");
}

#[test]
fn a_refused_key_lease_on_a_single_call_retries_with_the_clients_own_error() {
    let why = refused_lease_retry(&Env::new(), ONE_PROMPT);
    assert!(!RequestNotSent::matches(&why), "{why}");
    assert!(why.starts_with("step s1 aborted: credential: "), "{why}");
}
