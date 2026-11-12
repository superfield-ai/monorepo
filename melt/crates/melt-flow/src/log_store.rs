//! The worker side of the product's event log: a [`LogStore`] that reaches the product's Postgres through the queue
//! API's app ops, `flow.log.append` and `flow.log.replay`. The worker holds no database credentials.
//!
//! Both ops are bound by the API server to the worker's live claim of the task, so a worker that lost its claim
//! stores nothing. The execution is the task: its id is the execution id, taken from the proven claim, never from the
//! body. The body carries the flow's digest, so a log is only ever extended by the flow that began it.
//!
//! The host reads the log before it chooses a flow ([`AppOpLogStore::started_digest`]), so a resumed execution runs
//! under the digest it began with, then binds the store to that flow ([`AppOpLogStore::bind`]). The records read
//! then answer the driver's first replay, so a claim costs no second read.

use forge_flow::LogStore;
use forge_flow_model::event_log::{decode_line, encode_line, LogRecord};
use forge_flow_model::types::Flow;
// SCOUT(orphan-code-keep-or-delete-decisions) EDIT: decision pending: a melt-worker delete forces this use to change (see the melt-worker line in Cargo.toml).
use melt_worker::{QuicWorkerApi, Task};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const OP_APPEND: &str = "flow.log.append";
pub const OP_REPLAY: &str = "flow.log.replay";

/// The digest that binds an execution's log to its flow: SHA-256 of the flow's JSON, in hex.
pub fn flow_digest(flow: &Flow) -> String {
    let bytes = serde_json::to_vec(flow).expect("a flow serializes");
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A way to call an app op for a claimed task. The API client implements it.
pub trait AppOps: Send + Sync {
    /// Call `op` for `task`. The caller adds the worker's scope, the task id and the claim token to `body`.
    /// Returns the reply status and JSON, or why the call could not be made.
    fn app_op(&self, op: &str, task: &Task, body: Value) -> Result<(u16, Value), String>;
}

impl AppOps for QuicWorkerApi {
    fn app_op(&self, op: &str, task: &Task, mut body: Value) -> Result<(u16, Value), String> {
        let scope = self.scope();
        let map = body.as_object_mut().ok_or("an app op body is an object")?;
        // SCOUT(melt-protocol-dead-surface-removal) EDIT: this production caller injects the four scope fields (tenant, agent_type, worker_id, incarnation)
        // into every app op body. Drop these four inserts if the server derives worker scope from the fingerprint, and drop
        // "the worker's scope" from the `AppOps::app_op` doc above.
        map.insert("tenant".into(), json!(scope.tenant));
        map.insert("agent_type".into(), json!(scope.agent_type));
        map.insert("worker_id".into(), json!(scope.worker_id));
        map.insert("incarnation".into(), json!(scope.incarnation));
        map.insert("task_id".into(), json!(task.id));
        map.insert("token".into(), json!(task.token));
        self.raw_call(op, &body).map_err(|e| format!("{e:?}"))
    }
}

/// Why the log refused, when it did so on principle and a retry cannot help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogRefusal {
    /// The log was begun by another flow (or another version of this one).
    FlowChanged,
    /// The worker no longer holds the claim.
    ClaimLost,
}

pub struct AppOpLogStore<'a> {
    ops: &'a dyn AppOps,
    task: &'a Task,
    digest: String,
    /// What [`Self::started_digest`] read: the stored digest and the records, kept for the next replay.
    read: Option<(Option<String>, Vec<LogRecord>)>,
    refusal: Option<LogRefusal>,
}

impl<'a> AppOpLogStore<'a> {
    /// A store bound to `flow`'s digest.
    pub fn new(ops: &'a dyn AppOps, task: &'a Task, flow: &Flow) -> Self {
        let mut store = Self::unbound(ops, task);
        store.bind(flow);
        store
    }

    /// A store not yet bound to a flow. Call [`Self::started_digest`], choose the flow, then [`Self::bind`] it before
    /// the driver runs: an unbound store refuses every replay and append.
    pub fn unbound(ops: &'a dyn AppOps, task: &'a Task) -> Self {
        AppOpLogStore {
            ops,
            task,
            digest: String::new(),
            read: None,
            refusal: None,
        }
    }

    /// Bind the store to `flow`'s digest. Returns that digest.
    pub fn bind(&mut self, flow: &Flow) -> &str {
        self.digest = flow_digest(flow);
        &self.digest
    }

    /// The digest the execution began with, read from the log, or `None` for an execution with no log yet. The
    /// records read answer the next replay.
    pub fn started_digest(&mut self) -> Result<Option<String>, String> {
        let (digest, records) = self.read_log()?;
        self.read = Some((digest.clone(), records));
        Ok(digest)
    }

    /// The refusal the last failed call ended with, if it was one.
    pub fn refusal(&self) -> Option<&LogRefusal> {
        self.refusal.as_ref()
    }

    fn call(&mut self, op: &str, body: Value) -> Result<Value, String> {
        let (status, reply) = self.ops.app_op(op, self.task, body)?;
        if status == 200 {
            return Ok(reply);
        }
        let code = reply.get("error").and_then(Value::as_str).unwrap_or("");
        if status == 409 && code == "flow_digest_mismatch" {
            self.refusal = Some(LogRefusal::FlowChanged);
        } else if status == 409 && code == "invalid_token" {
            self.refusal = Some(LogRefusal::ClaimLost);
        }
        Err(format!("{op} answered {status} {code}"))
    }

    fn read_log(&mut self) -> Result<(Option<String>, Vec<LogRecord>), String> {
        let reply = self.call(OP_REPLAY, json!({}))?;
        let digest = reply
            .get("flow_digest")
            .and_then(Value::as_str)
            .map(str::to_string);
        let lines = reply
            .get("records")
            .and_then(Value::as_array)
            .ok_or("flow.log.replay answered no records")?;
        lines
            .iter()
            .map(|line| {
                let text = line.as_str().ok_or("a replayed record is not text")?;
                decode_line(text).map_err(|e| format!("a replayed record: {e:?}"))
            })
            .collect::<Result<Vec<_>, String>>()
            .map(|records| (digest, records))
    }

    fn unbound_refusal(&self) -> Result<(), String> {
        if self.digest.is_empty() {
            return Err("the log store is not bound to a flow".to_string());
        }
        Ok(())
    }
}

impl LogStore for AppOpLogStore<'_> {
    fn replay(&mut self) -> Result<Vec<LogRecord>, String> {
        self.unbound_refusal()?;
        let (stored, records) = match self.read.take() {
            Some(read) => read,
            None => self.read_log()?,
        };
        if let Some(stored) = stored {
            if stored != self.digest {
                self.refusal = Some(LogRefusal::FlowChanged);
                return Err("the log was begun by another flow".to_string());
            }
        }
        Ok(records)
    }

    fn append(&mut self, records: &[LogRecord]) -> Result<(), String> {
        self.unbound_refusal()?;
        let lines: Vec<String> = records.iter().map(encode_line).collect();
        self.call(
            OP_APPEND,
            json!({ "flow_digest": self.digest, "records": lines }),
        )
        .map(|_| ())
    }
}
