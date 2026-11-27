//! Error answers of `flow.log.append` and `flow.log.replay` hold no text of an underlying error, and the server log
//! holds that text under the answer's request id (feature melt-flow-log-ops-carry-no-internal-text).
//!
//! The ops run through a real `WorkerApiHandler`, which proves the caller's claim against a real Postgres. The ops
//! themselves take their own pool, so a test can fail their database and leave the claim proof working. The server
//! log is standard error. Each test runs its scenario in a child process of this test binary, so it can read what the
//! API server wrote there. The child asserts every answer: exactly the keys `error`, `message` and `request_id`, the
//! fixed code and message, and no planted marker. It then names each log line it expects, and the parent looks for
//! that line and for no other `melt-flow:` line.
//!
//! Covered: a database that refuses every connection with a marker in its error, a read and a write the database fails
//! with a marker, a reply vault that fails with a marker, a stored record this server cannot open, malformed records
//! and requests, and the log's own refusals.
//!
//! Defeat run: with `answer` in `src/log_ops.rs` answering with the cause instead of the fixed message, each of these
//! tests fails.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::Arc;

use forge_flow::event_log::{encode_line, LogRecord};
use forge_flow::{parse_flow_yaml, Driver, LogStore, PortCall, PortReply, PromptPort, Start};
use forge_flow_model::spend::Spend;
use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_flow::log_ops;
use melt_flow::log_store::{OP_APPEND, OP_REPLAY};
use melt_flow::reply_protection::{ReplyAt, ReplyProtection, ReplyVault};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{WorkerApiHandler, WorkerBinding, OP_ACTIVITY, OP_REGISTER};
use melt_queue::{NewTask, Queue};
use melt_quic::{Peer, RequestHead, TraceContext};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use serde_json::{json, Value};

const CHILD: &str = "MELT_FLOW_ERROR_ANSWER_CHILD";
const TENANT: &str = "tenant_a";
const AGENT: &str = "coder";
const DIGEST: &str = "digest-of-the-flow";

const STORE_DOWN: (u16, &str, &str) = (
    500,
    "store_failed",
    "the event log is unavailable, retry later",
);
const SEAL_FAILED: (u16, &str, &str) = (
    500,
    "reply_protection_failed",
    "a step reply could not be sealed or opened",
);
const BAD_RECORD: (u16, &str, &str) = (400, "invalid", "a record is not a line of the event log");

// ---- the child process and its log ----

/// Run `scenario` in a child process, then require one server log line for every [`expect_logged`] it called, and no
/// other line from the log ops.
fn with_server_log(test: &str, lines: usize, scenario: fn()) {
    if std::env::var(CHILD).as_deref() == Ok(test) {
        scenario();
        return;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, test)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "the scenario failed\n--- stdout\n{stdout}\n--- stderr\n{log}"
    );
    let expected: Vec<(&str, &str)> = stdout
        .lines()
        .filter_map(|l| l.split_once("EXPECT\t")?.1.split_once('\t'))
        .collect();
    assert_eq!(expected.len(), lines, "{stdout}");
    for (id, cause) in expected {
        let head = format!("melt-flow: request {id}: ");
        assert!(
            log.lines()
                .any(|l| l.starts_with(&head) && l.contains(cause)),
            "no log line for request {id} holding {cause:?}\n--- stderr\n{log}"
        );
    }
    let written = log.lines().filter(|l| l.starts_with("melt-flow:")).count();
    assert_eq!(written, lines, "--- stderr\n{log}");
}

/// The whole of an error answer: three keys, the fixed code and message, a request id, and no `marker` anywhere.
fn assert_answer(
    what: &str,
    (status, body): (u16, Vec<u8>),
    want: (u16, &str, &str),
    marker: &str,
) -> String {
    let text = String::from_utf8(body).unwrap();
    assert!(!text.contains(marker), "{what} leaks {marker:?}: {text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["error", "message", "request_id"], "{what}: {text}");
    assert_eq!(
        (status, v["error"].as_str(), v["message"].as_str()),
        (want.0, Some(want.1), Some(want.2)),
        "{what}: {text}"
    );
    let id = v["request_id"].as_str().unwrap();
    assert!(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "{what}: {text}"
    );
    id.to_string()
}

/// [`assert_answer`], and tell the parent which log line this answer must have.
fn expect_logged(
    what: &str,
    answer: (u16, Vec<u8>),
    want: (u16, &str, &str),
    marker: &str,
    cause: &str,
) {
    let id = assert_answer(what, answer, want, marker);
    println!("\nEXPECT\t{id}\t{cause}");
}

// ---- fixtures ----

fn options(host: &str, port: u16, user: &str, pw: &str, db: &str) -> ConnectOptions {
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

/// A seeded database with the queue and the event log, and one live claim to call the ops under.
struct Env {
    pg: Scope,
    queue: Arc<Queue>,
    task_id: String,
    token: String,
}

impl Env {
    fn new() -> Env {
        let pg = shared().scope();
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: options(pg.host, pg.port, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        let db = pg.name("superfield_app");
        let mut admin =
            Connection::connect(&options(pg.host, pg.port, USER, &pg.password, &db)).unwrap();
        melt_queue::apply(&mut admin).unwrap();
        log_ops::apply(&mut admin, &pg.name("app_rw")).unwrap();
        let app = options(pg.host, pg.port, &pg.name("app_rw"), "pw", &db);
        let queue = Arc::new(Queue::new(Pool::new(app, 4)));

        // The claim comes through the API, so the worker is registered and accepting as a real one is.
        let setup = WorkerApiHandler::new(Arc::clone(&queue));
        enroll(&setup);
        assert_eq!(call(&setup, OP_REGISTER, json!({ "slots": 1 })).0, 200);
        let accepting = json!({ "seq": 1, "free_slots": 1, "state": "accepting", "claim_ids": [] });
        assert_eq!(call(&setup, OP_ACTIVITY, accepting).0, 200);
        queue
            .enqueue(&NewTask::new(AGENT, "flow", &json!({}), "logged"))
            .unwrap();
        let task = queue
            .claim_as(AGENT, "w", Some("i1"), 600)
            .unwrap()
            .unwrap();
        Env {
            pg,
            queue,
            task_id: task.id,
            token: task.token,
        }
    }

    fn app(&self) -> ConnectOptions {
        let db = self.pg.name("superfield_app");
        options(
            self.pg.host,
            self.pg.port,
            &self.pg.name("app_rw"),
            "pw",
            &db,
        )
    }

    fn admin(&self) -> Connection {
        let db = self.pg.name("superfield_app");
        Connection::connect(&options(
            self.pg.host,
            self.pg.port,
            USER,
            &self.pg.password,
            &db,
        ))
        .unwrap()
    }

    /// An API server whose log ops read and write through `pool`.
    fn server(&self, pool: Pool, replies: ReplyProtection) -> Arc<WorkerApiHandler> {
        let h = WorkerApiHandler::new(Arc::clone(&self.queue));
        enroll(&h);
        log_ops::register(&h, pool, &[AGENT], replies).unwrap();
        h
    }

    /// Call a log op under the live claim.
    fn op(&self, h: &WorkerApiHandler, op: &str, mut body: Value) -> (u16, Vec<u8>) {
        let map = body.as_object_mut().unwrap();
        map.insert("task_id".into(), json!(self.task_id));
        map.insert("token".into(), json!(self.token));
        call(h, op, body)
    }

    fn append(&self, h: &WorkerApiHandler, records: &[&str]) -> (u16, Vec<u8>) {
        let body = json!({ "flow_digest": DIGEST, "records": records });
        self.op(h, OP_APPEND, body)
    }

    fn replay(&self, h: &WorkerApiHandler) -> (u16, Vec<u8>) {
        self.op(h, OP_REPLAY, json!({}))
    }
}

fn enroll(h: &WorkerApiHandler) {
    h.enroll_worker(
        "fp-w",
        WorkerBinding {
            tenant: TENANT.into(),
            agent_type: AGENT.into(),
            worker_id: "w".into(),
            incarnation: "i1".into(),
        },
    );
}

fn call(h: &WorkerApiHandler, op: &str, body: Value) -> (u16, Vec<u8>) {
    h.handle(
        Peer {
            fingerprint: "fp-w".into(),
        },
        RequestHead {
            trace: TraceContext::new_root(),
            op: op.into(),
        },
        body.to_string().into_bytes(),
    )
}

/// A Postgres that is going down: it answers every startup with `FATAL 57P03` and a message holding `marker`.
fn stopped_postgres(marker: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let mut len = [0u8; 4];
            if s.read_exact(&mut len).is_err() {
                continue;
            }
            let mut startup = vec![0u8; (u32::from_be_bytes(len) as usize).saturating_sub(4)];
            if s.read_exact(&mut startup).is_err() {
                continue;
            }
            let fields =
                format!("SFATAL\0C57P03\0Mthe database system is shutting down {marker}\0\0");
            let mut reply = vec![b'E'];
            reply.extend_from_slice(&(fields.len() as u32 + 4).to_be_bytes());
            reply.extend_from_slice(fields.as_bytes());
            let _ = s.write_all(&reply);
        }
    });
    port
}

/// A reply vault that fails both ways with a marker in its error.
struct BrokenVault(&'static str);

impl ReplyVault for BrokenVault {
    fn put(&self, _: &ReplyAt<'_>, _: &str) -> Result<String, String> {
        Err(self.0.into())
    }
    fn get(&self, _: &ReplyAt<'_>, _: &str) -> Result<String, String> {
        Err(self.0.into())
    }
}

fn broken_vault(marker: &'static str) -> ReplyProtection {
    ReplyProtection::kept_out(Arc::new(BrokenVault(marker)))
}

/// The lines a real driver appends for a one step flow. One of them is a `step_finished` record with a reply.
fn lines() -> Vec<String> {
    struct Answers;
    impl PromptPort for Answers {
        fn prompt(&mut self, _: &PortCall<'_>) -> PortReply {
            PortReply::Finished {
                reply: "an answer".into(),
                spend: Spend::default(),
                node: None,
            }
        }
    }
    let flow = parse_flow_yaml("name: one\nsteps:\n  - id: s1\n    prompt: only\n").unwrap();
    let mut log = forge_flow::MemLog::default();
    let start = Start {
        exec_id: "exec".into(),
        ..Start::default()
    };
    Driver::new(&flow, &mut Answers, None, &mut log)
        .run(&start)
        .unwrap();
    let records: Vec<LogRecord> = log.replay().unwrap();
    records.iter().map(encode_line).collect()
}

// ---- the database fails ----

#[test]
fn a_database_that_refuses_connections_leaves_no_text_in_either_answer() {
    with_server_log(
        "a_database_that_refuses_connections_leaves_no_text_in_either_answer",
        2,
        || {
            const MARKER: &str = "MARKER-flow-database-down-4b1e";
            let env = Env::new();
            let port = stopped_postgres(MARKER);
            let down = options("127.0.0.1", port, "app_rw", "pw", "superfield_app");
            let h = env.server(Pool::new(down, 2), broken_vault(MARKER));
            let lines = lines();
            expect_logged(
                "append",
                env.append(&h, &[&lines[0]]),
                STORE_DOWN,
                MARKER,
                MARKER,
            );
            expect_logged("replay", env.replay(&h), STORE_DOWN, MARKER, MARKER);
        },
    );
}

#[test]
fn a_read_or_write_the_database_fails_leaves_no_text_in_either_answer() {
    with_server_log(
        "a_read_or_write_the_database_fails_leaves_no_text_in_either_answer",
        2,
        || {
            const MARKER: &str = "MARKER-flow-statement-8d02";
            let env = Env::new();
            let h = env.server(Pool::new(env.app(), 2), broken_vault(MARKER));
            let lines = lines();
            assert_eq!(env.append(&h, &[&lines[0]]).0, 200);
            let mut admin = env.admin();
            admin
                .batch_execute(&format!(
                    "create function refuse() returns boolean language plpgsql as \
                     $$ begin raise exception '{MARKER}'; end $$;
                     create function refuse_row() returns trigger language plpgsql as \
                     $$ begin raise exception '{MARKER}'; end $$;
                     create trigger refuse_row before insert on flow_events \
                     for each row execute function refuse_row();"
                ))
                .unwrap();
            // The insert fails inside the append's transaction.
            expect_logged(
                "append",
                env.append(&h, &[&lines[1]]),
                STORE_DOWN,
                MARKER,
                MARKER,
            );
            admin
                .batch_execute(
                    "alter table flow_events enable row level security;
                     create policy refuse_read on flow_events using (refuse());",
                )
                .unwrap();
            expect_logged("replay", env.replay(&h), STORE_DOWN, MARKER, MARKER);
        },
    );
}

// ---- a reply cannot be sealed or opened ----

#[test]
fn a_reply_that_cannot_be_sealed_or_opened_leaves_no_text_in_either_answer() {
    with_server_log(
        "a_reply_that_cannot_be_sealed_or_opened_leaves_no_text_in_either_answer",
        4,
        || {
            const MARKER: &str = "MARKER-flow-vault-a770";
            let env = Env::new();
            let h = env.server(Pool::new(env.app(), 2), broken_vault(MARKER));
            let lines = lines();
            let finished = lines
                .iter()
                .position(|l| l.contains("\"step_finished\""))
                .unwrap();
            let before: Vec<&str> = lines[..finished].iter().map(String::as_str).collect();
            assert_eq!(env.append(&h, &before).0, 200);
            expect_logged(
                "append",
                env.append(&h, &[&lines[finished]]),
                SEAL_FAILED,
                MARKER,
                MARKER,
            );

            // A stored record the vault is asked for.
            let mut admin = env.admin();
            let seq = finished.to_string();
            let kept = json!({ "seq": finished, "reply_protection":
                { "v": 1, "kind": "kept_out", "sha256": "", "reference": "r" } })
            .to_string();
            admin
                .query(
                    "insert into flow_events (tenant, execution_id, seq, flow_digest, record) \
                     values ($1, $2, $3::bigint, $4, $5::jsonb)",
                    &[
                        Some(TENANT),
                        Some(&env.task_id),
                        Some(&seq),
                        Some(DIGEST),
                        Some(&kept),
                    ],
                )
                .unwrap();
            expect_logged("replay", env.replay(&h), SEAL_FAILED, MARKER, MARKER);
            // The same row is opened to compare a record sent again.
            expect_logged(
                "append again",
                env.append(&h, &[&lines[finished]]),
                SEAL_FAILED,
                MARKER,
                MARKER,
            );

            // A stored record this server cannot read: the error quotes the row's own text.
            admin
                .query(
                    "update flow_events set record = jsonb_set(record, '{reply_protection,kind}', \
                     to_jsonb($1::text)) where seq = $2::bigint",
                    &[Some(MARKER), Some(&seq)],
                )
                .unwrap();
            expect_logged(
                "replay a malformed record",
                env.replay(&h),
                SEAL_FAILED,
                MARKER,
                MARKER,
            );
        },
    );
}

// ---- malformed records and the log's own refusals ----

#[test]
fn a_malformed_or_refused_append_gets_a_fixed_answer_and_its_detail_goes_to_the_log() {
    with_server_log(
        "a_malformed_or_refused_append_gets_a_fixed_answer_and_its_detail_goes_to_the_log",
        5,
        || {
            const MARKER: &str = "MARKER-flow-record-33c9";
            let env = Env::new();
            let h = env.server(Pool::new(env.app(), 2), broken_vault(MARKER));
            let lines = lines();

            // The parser's error quotes the event name the caller sent.
            let unknown = json!({ "seq": 0, "event": MARKER }).to_string();
            expect_logged(
                "an unknown event",
                env.append(&h, &[&unknown]),
                BAD_RECORD,
                MARKER,
                MARKER,
            );
            expect_logged(
                "a record that is not JSON",
                env.append(&h, &[&format!("{{{MARKER}")]),
                BAD_RECORD,
                MARKER,
                "Malformed",
            );

            // Refusals with no underlying error have the same shape and write no log line.
            for (what, body, message) in [
                (
                    "no digest",
                    json!({ "records": [] }),
                    "flow_digest must be text",
                ),
                (
                    "records not a list",
                    json!({ "flow_digest": DIGEST, "records": MARKER }),
                    "records must be a list",
                ),
                (
                    "a record not text",
                    json!({ "flow_digest": DIGEST, "records": [{ "m": MARKER }] }),
                    "a record must be text",
                ),
            ] {
                let answer = env.op(&h, OP_APPEND, body);
                assert_answer(what, answer, (400, "invalid", message), MARKER);
            }

            assert_eq!(env.append(&h, &[&lines[0]]).0, 200);
            let other = json!({ "flow_digest": MARKER, "records": [] });
            assert_answer(
                "another digest",
                env.op(&h, OP_APPEND, other),
                (
                    409,
                    "flow_digest_mismatch",
                    "the execution began with another flow",
                ),
                MARKER,
            );

            let conflict = (
                409,
                "seq_conflict",
                "that seq is already stored with another event",
            );
            let moved = lines[1].replacen("\"seq\":1", "\"seq\":0", 1);
            assert_ne!(moved, lines[1]);
            expect_logged(
                "another event at a stored seq",
                env.append(&h, &[&moved]),
                conflict,
                MARKER,
                "the stored seq 0 holds another event",
            );
            let ahead = lines[1].replacen("\"seq\":1", "\"seq\":7", 1);
            expect_logged(
                "a seq past the next one",
                env.append(&h, &[&ahead]),
                (409, "seq_gap", "a record would leave a hole in the log"),
                MARKER,
                "seq 7 would leave a hole: the next seq is 1",
            );
            env.admin()
                .query(
                    "update flow_events set record = jsonb_build_object('seq', 0, 'event', $1::text)",
                    &[Some(MARKER)],
                )
                .unwrap();
            expect_logged(
                "a stored record that does not decode",
                env.append(&h, &[&lines[0]]),
                conflict,
                MARKER,
                MARKER,
            );
        },
    );
}
