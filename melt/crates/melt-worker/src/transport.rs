//! Mutual-TLS QUIC client for the internal authenticated worker API (`docs/design/scheduler.md`).
//!
//! A worker process uses [`QuicWorkerApi`] to register, report activity, claim tasks, receive
//! bounded wake hints with reconnect snapshots, and submit results over [`melt_quic`].
//! The worker never receives database credentials or opens a database connection.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use melt_quic::{
    BlockingClient, BlockingReply, Error as QuicError, Identity, TraceContext, Trust,
    DEFAULT_MAX_BODY, STREAM_CHUNK,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::telemetry::{TelemetryBatch, TelemetryReceipt, MAX_BATCH_BYTES, MAX_BATCH_ROWS};
use crate::{
    ActivityAck, ActivityReport, Api, ApiError, AuditRecord, FailureDisposition, Lifecycle,
    PayloadMeta, PayloadRead, PayloadReceipt, Task, Wake, WorkerIdentity,
};

pub const OP_REGISTER: &str = "worker.register";
pub const OP_ACTIVITY: &str = "worker.activity";
pub const OP_CLAIM: &str = "worker.claim";
pub const OP_DRAIN: &str = "worker.drain";
pub const OP_FINISH: &str = "worker.finish";
pub const OP_WAKE: &str = "worker.wake";
pub const OP_PENDING: &str = "scheduler.pending";
pub const OP_WORKERS: &str = "scheduler.workers";
pub const OP_IDLE: &str = "scheduler.idle";
pub const OP_START: &str = "worker.start";
pub const OP_HEARTBEAT: &str = "worker.heartbeat";
pub const OP_SUBMITTING: &str = "worker.submitting";
pub const OP_COMPLETE: &str = "worker.complete";
pub const OP_FAIL: &str = "worker.fail";
/// End a live claim with a park (melt-queue `Queue::park`). An API server that predates it answers
/// `404 unsupported_op`, which maps to `ApiError::Unsupported`.
pub const OP_PARK: &str = "worker.park";
pub const OP_AUDIT: &str = "worker.audit";
/// The streamed payload handoff. Body: `header_len:u32 | header JSON | payload bytes` (melt-queue `payload.rs`).
pub const OP_PAYLOAD: &str = "worker.payload";
/// The streamed payload read. Request: small JSON. Reply: `header_len:u32 | header JSON | payload bytes`.
pub const OP_PAYLOAD_READ: &str = "worker.payload_read";
/// Spans and logs to the API server's telemetry sink (melt-queue `telemetry`).
pub const OP_TELEMETRY: &str = "worker.telemetry";
/// Controller calls that bind and unbind a scaled replica's certificate fingerprint (melt-queue `api.rs`).
pub const OP_ENROLL: &str = "worker.enroll";
pub const OP_REVOKE: &str = "worker.revoke";
/// Largest reply header frame of `worker.payload_read` (melt-queue `payload::MAX_HEADER`).
const MAX_READ_HEADER: usize = 4096;

/// Scope sent with every worker API call and checked against the peer's mTLS certificate binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerScope {
    pub tenant: String,
    pub agent_type: String,
    pub worker_id: String,
    pub incarnation: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainReply {
    pub state: String,
    pub owned_claims: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishDrainReply {
    pub abandoned: Vec<String>,
}

/// One registry row as the API server reports it to a controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerRow {
    pub worker_id: String,
    pub incarnation: String,
    pub state: String,
    pub slots: u64,
    pub free_slots: u64,
    /// Whole seconds since the last authenticated report. `None` until the first.
    pub report_age_secs: Option<u64>,
    pub reported_claims: Vec<String>,
}

/// Worker-side mutual-TLS QUIC client implementing [`Api`].
pub struct QuicWorkerApi {
    scope: WorkerScope,
    rpc: BlockingClient,
    wake: BlockingClient,
    needs_reconnect_snapshot: AtomicBool,
    reconnect_recovery_enabled: AtomicBool,
    wake_slice_ms: AtomicU64,
    claims: Mutex<ClaimRequests>,
    /// [`QuicWorkerApi::defeat_raw_call_trace_for_test`]: `raw_call` sends a new root trace, as it did before.
    defeat_raw_call_trace: AtomicBool,
}

/// Numbers registered claims. A claim the API may have applied without the reply arriving keeps its number, and the
/// next claim resends it, so the API answers with the task that claim took instead of claiming another one.
#[derive(Default)]
struct ClaimRequests {
    last: u64,
    unanswered: Option<u64>,
}

impl QuicWorkerApi {
    pub fn connect(
        addr: SocketAddr,
        server_name: impl Into<String>,
        identity: &Identity,
        trust: &Trust,
        scope: WorkerScope,
    ) -> Result<QuicWorkerApi, QuicError> {
        let server_name = server_name.into();
        let rpc = BlockingClient::new(addr, server_name.clone(), identity, trust)?;
        let wake = BlockingClient::new(addr, server_name, identity, trust)?;
        Ok(QuicWorkerApi {
            scope,
            rpc,
            wake,
            needs_reconnect_snapshot: AtomicBool::new(true),
            reconnect_recovery_enabled: AtomicBool::new(true),
            wake_slice_ms: AtomicU64::new(250),
            claims: Mutex::default(),
            defeat_raw_call_trace: AtomicBool::new(false),
        })
    }

    pub fn scope(&self) -> &WorkerScope {
        &self.scope
    }

    pub fn set_wake_slice(&self, d: Duration) {
        let ms = u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(20);
        self.wake_slice_ms.store(ms, Ordering::SeqCst);
    }

    /// Defeat runs only: make `raw_call` send a new root trace and no body `traceparent`, as it did before feature
    /// melt-queue-app-op-trace-context, so a test can show its trace assertion fails without the change.
    pub fn defeat_raw_call_trace_for_test(&self) {
        self.defeat_raw_call_trace.store(true, Ordering::SeqCst);
    }

    /// Enable or disable reconnect snapshot and claim recovery (default `true`; `false` for defeat tests).
    pub fn set_reconnect_recovery(&self, enabled: bool) {
        self.reconnect_recovery_enabled
            .store(enabled, Ordering::SeqCst);
    }

    /// Drop the cached wake QUIC connection so the next `wait_wake` call reconnects.
    pub fn drop_wake_connection(&self) {
        self.needs_reconnect_snapshot.store(true, Ordering::SeqCst);
        self.wake.disconnect();
    }

    /// Perform an explicit call, such as an app op, with the body as given (tests also use it to verify spoofing
    /// refusal). It sends the caller's [`crate::current_trace`], the span of the task whose handler is running on
    /// this thread: in the stream header, and as the body's `traceparent` when the body is a JSON object that names
    /// none. Outside a handler it sends a new root trace and adds no field. The API server hands a well-formed
    /// `traceparent` to the app op as the queue API's `AppOpCall::traceparent` and drops a malformed one. It is
    /// never identity: the caller's certificate binding stays the only authority.
    pub fn raw_call(&self, op: &str, body: &Value) -> Result<(u16, Value), ApiError> {
        let current = if self.defeat_raw_call_trace.load(Ordering::SeqCst) {
            None
        } else {
            crate::current_trace()
        };
        let mut body = body.clone();
        if let (Some(t), Some(map)) = (&current, body.as_object_mut()) {
            map.entry("traceparent")
                .or_insert_with(|| Value::String(t.traceparent()));
        }
        let trace = current.unwrap_or_else(TraceContext::new_root);
        let bytes = body.to_string().into_bytes();
        let reply = self
            .rpc
            .call_retrying(op, &trace, &bytes)
            .map_err(|e| ApiError::Transient(e.to_string()))?;
        let parsed = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
        Ok((reply.status, parsed))
    }

    fn rpc_json(&self, op: &str, body: Value) -> Result<Value, ApiError> {
        let trace = TraceContext::new_root();
        let bytes = body.to_string().into_bytes();
        let reply = self
            .rpc
            .call_retrying(op, &trace, &bytes)
            .map_err(|e| ApiError::Transient(e.to_string()))?;
        json_reply(reply)
    }

    /// Like [`Self::rpc_json`] without the transport resend, for calls the API refuses to apply twice.
    fn rpc_json_once(&self, op: &str, body: Value) -> Result<Value, ApiError> {
        let trace = TraceContext::new_root();
        let bytes = body.to_string().into_bytes();
        let reply = self
            .rpc
            .call(op, &trace, &bytes)
            .map_err(|e| ApiError::Transient(e.to_string()))?;
        json_reply(reply)
    }
}

fn json_reply(reply: BlockingReply) -> Result<Value, ApiError> {
    if reply.status == 200 {
        serde_json::from_slice(&reply.body)
            .map_err(|e| ApiError::Rejected(format!("bad JSON response: {e}")))
    } else {
        Err(map_status_error(reply.status, &reply.body))
    }
}

// SCOUT(melt-protocol-dead-surface-removal) EDIT: every worker call below sends `tenant`, `agent_type`, `worker_id`
// and `incarnation`, which the API server only compares with the certificate binding. Drop them from each body if the
// server derives the scope from the fingerprint (melt-queue api.rs `handle`).
impl Api for QuicWorkerApi {
    fn claim(
        &self,
        agent_type: &str,
        worker_id: &str,
        claim_secs: u32,
    ) -> Result<Option<Task>, ApiError> {
        let v = self.rpc_json(
            OP_CLAIM,
            json!({
                "tenant": self.scope.tenant,
                "agent_type": agent_type,
                "worker_id": worker_id,
                "incarnation": "",
                "claim_secs": claim_secs,
            }),
        )?;
        parse_claimed_task(&v)
    }

    fn start(&self, task_id: &str, token: &str) -> Result<(), ApiError> {
        self.rpc_json(
            OP_START,
            json!({
                "tenant": self.scope.tenant,
                "agent_type": self.scope.agent_type,
                "worker_id": self.scope.worker_id,
                "incarnation": self.scope.incarnation,
                "task_id": task_id,
                "token": token,
            }),
        )?;
        Ok(())
    }

    fn heartbeat(&self, task_id: &str, token: &str, extend_secs: u32) -> Result<(), ApiError> {
        self.rpc_json(
            OP_HEARTBEAT,
            json!({
                "tenant": self.scope.tenant,
                "agent_type": self.scope.agent_type,
                "worker_id": self.scope.worker_id,
                "incarnation": self.scope.incarnation,
                "task_id": task_id,
                "token": token,
                "extend_secs": extend_secs,
            }),
        )?;
        Ok(())
    }

    fn submitting(&self, task_id: &str, token: &str) -> Result<(), ApiError> {
        self.rpc_json(
            OP_SUBMITTING,
            json!({
                "tenant": self.scope.tenant,
                "agent_type": self.scope.agent_type,
                "worker_id": self.scope.worker_id,
                "incarnation": self.scope.incarnation,
                "task_id": task_id,
                "token": token,
            }),
        )?;
        Ok(())
    }

    fn complete(&self, task_id: &str, token: &str) -> Result<(), ApiError> {
        self.rpc_json(
            OP_COMPLETE,
            json!({
                "tenant": self.scope.tenant,
                "agent_type": self.scope.agent_type,
                "worker_id": self.scope.worker_id,
                "incarnation": self.scope.incarnation,
                "task_id": task_id,
                "token": token,
            }),
        )?;
        Ok(())
    }

    fn fail(
        &self,
        task_id: &str,
        token: &str,
        error: &str,
        terminal: bool,
    ) -> Result<FailureDisposition, ApiError> {
        let v = self.rpc_json(
            OP_FAIL,
            json!({
                "tenant": self.scope.tenant,
                "agent_type": self.scope.agent_type,
                "worker_id": self.scope.worker_id,
                "incarnation": self.scope.incarnation,
                "task_id": task_id,
                "token": token,
                "error": error,
                "terminal": terminal,
            }),
        )?;
        if v.get("dead").and_then(Value::as_bool).unwrap_or(false) {
            Ok(FailureDisposition::Dead)
        } else {
            Ok(FailureDisposition::RetryScheduled)
        }
    }

    fn park(&self, task_id: &str, token: &str, wake_after_secs: u32) -> Result<(), ApiError> {
        self.rpc_json(
            OP_PARK,
            json!({
                "tenant": self.scope.tenant,
                "agent_type": self.scope.agent_type,
                "worker_id": self.scope.worker_id,
                "incarnation": self.scope.incarnation,
                "task_id": task_id,
                "token": token,
                "wake_after_secs": wake_after_secs,
            }),
        )?;
        Ok(())
    }

    fn audit(&self, record: &AuditRecord) -> Result<(), ApiError> {
        self.rpc_json(
            OP_AUDIT,
            json!({
                "tenant": self.scope.tenant,
                "agent_type": self.scope.agent_type,
                "worker_id": self.scope.worker_id,
                "incarnation": self.scope.incarnation,
                "task_id": record.task_id,
                "token": record.token,
                "record_agent_type": record.agent_type,
                "operation": record.operation,
                "input_hash": record.input_hash,
                "output_hash": record.output_hash,
                "status": record.status,
            }),
        )?;
        Ok(())
    }

    fn export_telemetry(&self, batch: &TelemetryBatch) -> Result<TelemetryReceipt, ApiError> {
        if batch.rows() > MAX_BATCH_ROWS {
            return Err(ApiError::Rejected(format!(
                "telemetry_batch_too_large: {} rows, over the bound of {MAX_BATCH_ROWS}",
                batch.rows()
            )));
        }
        let (spans, logs) = batch.to_json();
        let body = json!({
            "tenant": self.scope.tenant,
            "agent_type": self.scope.agent_type,
            "worker_id": self.scope.worker_id,
            "incarnation": self.scope.incarnation,
            "spans": spans,
            "logs": logs,
        })
        .to_string()
        .into_bytes();
        if body.len() > MAX_BATCH_BYTES {
            return Err(ApiError::Rejected(format!(
                "telemetry_batch_too_large: {} bytes, over the bound of {MAX_BATCH_BYTES}",
                body.len()
            )));
        }
        let reply = self
            .rpc
            .call(OP_TELEMETRY, &TraceContext::new_root(), &body)
            .map_err(|e| ApiError::Transient(format!("telemetry export: {e}")))?;
        if reply.status == 429 {
            let ApiError::Rejected(msg) = map_status_error(reply.status, &reply.body) else {
                unreachable!("a 429 maps to Rejected");
            };
            return Err(ApiError::Transient(msg));
        }
        let v = json_reply(reply)?;
        Ok(TelemetryReceipt {
            accepted: v.get("accepted").and_then(Value::as_u64).unwrap_or(0),
            dropped: v.get("dropped").and_then(Value::as_u64).unwrap_or(0),
        })
    }

    fn register(
        &self,
        agent_type: &str,
        identity: &WorkerIdentity,
        slots: u32,
    ) -> Result<(), ApiError> {
        self.rpc_json(
            OP_REGISTER,
            json!({
                "tenant": self.scope.tenant,
                "agent_type": agent_type,
                "worker_id": identity.worker_id,
                "incarnation": identity.incarnation,
                "slots": slots,
            }),
        )?;
        Ok(())
    }

    fn claim_registered(
        &self,
        agent_type: &str,
        identity: &WorkerIdentity,
        claim_secs: u32,
    ) -> Result<Option<Task>, ApiError> {
        let mut claims = self.claims.lock().unwrap_or_else(|p| p.into_inner());
        let request = match claims.unanswered {
            Some(request) => request,
            None => {
                claims.last += 1;
                claims.last
            }
        };
        claims.unanswered = Some(request);
        let body = json!({
            "tenant": self.scope.tenant,
            "agent_type": agent_type,
            "worker_id": identity.worker_id,
            "incarnation": identity.incarnation,
            "claim_secs": claim_secs,
            "claim_request": request,
        });
        let reply = self
            .rpc
            .call_retrying(
                OP_CLAIM,
                &TraceContext::new_root(),
                body.to_string().as_bytes(),
            )
            .map_err(|e| ApiError::Transient(e.to_string()))?;
        // The API answered this number. A later claim takes a new one.
        claims.unanswered = None;
        parse_claimed_task(&json_reply(reply)?)
    }

    fn report_activity(&self, report: &ActivityReport) -> Result<ActivityAck, ApiError> {
        let state = match report.state {
            Lifecycle::Starting => "starting",
            Lifecycle::Accepting => "accepting",
            Lifecycle::Draining => "draining",
        };
        // One attempt only: a resent report would replay a sequence number the API may have applied.
        let v = self.rpc_json_once(
            OP_ACTIVITY,
            json!({
                "tenant": self.scope.tenant,
                "agent_type": report.agent_type,
                "worker_id": report.identity.worker_id,
                "incarnation": report.identity.incarnation,
                "seq": report.seq,
                "state": state,
                "claim_ids": report.claim_ids,
                "free_slots": report.free_slots,
            }),
        )?;
        Ok(ActivityAck {
            draining: v.get("draining").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    fn wait_wake(
        &self,
        agent_type: &str,
        identity: &WorkerIdentity,
        timeout: Duration,
    ) -> Result<Wake, ApiError> {
        let slice_cap = self.wake_slice_ms.load(Ordering::SeqCst);
        let timeout_ms = u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .min(slice_cap)
            .max(20);
        let recovery_on = self.reconnect_recovery_enabled.load(Ordering::SeqCst);
        let want_snapshot = self.needs_reconnect_snapshot.load(Ordering::SeqCst) && recovery_on;
        let body = json!({
            "tenant": self.scope.tenant,
            "agent_type": agent_type,
            "worker_id": identity.worker_id,
            "incarnation": identity.incarnation,
            "timeout_ms": timeout_ms,
            "reconnect_snapshot": want_snapshot,
        })
        .to_string()
        .into_bytes();

        let trace = TraceContext::new_root();
        let reply = match self.wake.call(OP_WAKE, &trace, &body) {
            Ok(r) => r,
            Err(e) => {
                self.needs_reconnect_snapshot.store(true, Ordering::SeqCst);
                return Err(ApiError::Transient(e.to_string()));
            }
        };
        if reply.status != 200 {
            if reply.status >= 500 {
                self.needs_reconnect_snapshot.store(true, Ordering::SeqCst);
            }
            return Err(map_status_error(reply.status, &reply.body));
        }
        self.needs_reconnect_snapshot.store(false, Ordering::SeqCst);
        let v: Value = serde_json::from_slice(&reply.body)
            .map_err(|e| ApiError::Rejected(format!("bad wake JSON: {e}")))?;
        let w = match v.get("wake").and_then(Value::as_str) {
            Some("hint") => Wake::Hint,
            _ => Wake::Quiet,
        };
        if w == Wake::Quiet && reply.reconnected && !want_snapshot && recovery_on {
            let probe = json!({
                "tenant": self.scope.tenant,
                "agent_type": agent_type,
                "worker_id": identity.worker_id,
                "incarnation": identity.incarnation,
                "timeout_ms": 20,
                "reconnect_snapshot": true,
            })
            .to_string()
            .into_bytes();
            if let Ok(probe_reply) = self.wake.call(OP_WAKE, &trace, &probe) {
                if probe_reply.status == 200 {
                    if let Ok(pv) = serde_json::from_slice::<Value>(&probe_reply.body) {
                        if pv.get("wake").and_then(Value::as_str) == Some("hint") {
                            return Ok(Wake::Hint);
                        }
                    }
                }
            }
        }
        Ok(w)
    }

    fn reconnect_recovery(&self) -> bool {
        self.reconnect_recovery_enabled.load(Ordering::SeqCst)
    }

    /// One streamed `worker.payload` call on the existing RPC connection. Never resent here: the caller
    /// ([`crate::PayloadOut::put_payload`]) decides, and a resend starts from byte zero.
    fn put_payload(
        &self,
        task_id: &str,
        token: &str,
        meta: &PayloadMeta,
        length: u64,
        sha256: &str,
        body: &mut dyn Read,
    ) -> Result<PayloadReceipt, ApiError> {
        let header = json!({
            "tenant": self.scope.tenant,
            "agent_type": self.scope.agent_type,
            "worker_id": self.scope.worker_id,
            "incarnation": self.scope.incarnation,
            "task_id": task_id,
            "token": token,
            "name": meta.name,
            "length": length,
            "sha256": sha256,
        })
        .to_string()
        .into_bytes();
        let mut head = Vec::with_capacity(4 + header.len());
        head.extend_from_slice(&(header.len() as u32).to_be_bytes());
        head.extend_from_slice(&header);
        let reply = self
            .rpc
            .call_streaming(OP_PAYLOAD, &TraceContext::new_root(), &head, body)
            .map_err(|e| ApiError::Transient(e.to_string()))?;
        let v: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
        let code = v.get("error").and_then(Value::as_str).unwrap_or("");
        match reply.status {
            200 => Ok(PayloadReceipt {
                length: v.get("length").and_then(Value::as_u64).unwrap_or(length),
                sha256: v
                    .get("sha256")
                    .and_then(Value::as_str)
                    .unwrap_or(sha256)
                    .to_string(),
                already_committed: false,
            }),
            409 if code == "payload_already_committed" => Ok(PayloadReceipt {
                length,
                sha256: sha256.to_string(),
                already_committed: true,
            }),
            // The stream broke before the server read it all, such as a reset mid-stream: send it again.
            400 if code == "payload_incomplete" => Err(ApiError::Transient(code.to_string())),
            status => Err(map_status_error(status, &reply.body)),
        }
    }

    /// One `worker.payload_read` call on the existing RPC connection. The reply is read in chunks into `out` and
    /// checked against the declared length and SHA-256. A reset stream (lost claim, a source whose bytes do not
    /// match, a lost connection) is `Transient`. A mismatch found here is `Rejected`.
    fn read_payload(
        &self,
        task_id: &str,
        token: &str,
        name: &str,
        expected_sha256: Option<&str>,
        out: &mut dyn Write,
    ) -> Result<PayloadRead, ApiError> {
        let request = json!({
            "tenant": self.scope.tenant,
            "agent_type": self.scope.agent_type,
            "worker_id": self.scope.worker_id,
            "incarnation": self.scope.incarnation,
            "task_id": task_id,
            "token": token,
            "name": name,
            "sha256": expected_sha256.unwrap_or(""),
        })
        .to_string()
        .into_bytes();
        let transient = |e: QuicError| ApiError::Transient(format!("payload read: {e}"));
        let mut reply = self
            .rpc
            .call_reading(OP_PAYLOAD_READ, &TraceContext::new_root(), &request)
            .map_err(transient)?;
        if reply.status() != 200 {
            let status = reply.status();
            let body = reply.read_to_limit(DEFAULT_MAX_BODY).unwrap_or_default();
            return Err(map_status_error(status, &body));
        }
        let mut len = [0u8; 4];
        reply.read_exact(&mut len).map_err(transient)?;
        let len = u32::from_be_bytes(len) as usize;
        if len == 0 || len > MAX_READ_HEADER {
            return Err(ApiError::Rejected("payload read: bad header frame".into()));
        }
        let mut raw = vec![0u8; len];
        reply.read_exact(&mut raw).map_err(transient)?;
        let header: Value = serde_json::from_slice(&raw)
            .map_err(|_| ApiError::Rejected("payload read: header is not JSON".into()))?;
        let (Some(length), Some(sha256)) = (
            header.get("length").and_then(Value::as_u64),
            header.get("sha256").and_then(Value::as_str),
        ) else {
            return Err(ApiError::Rejected(
                "payload read: header lacks length or sha256".into(),
            ));
        };
        if expected_sha256.is_some_and(|e| e != sha256) {
            return Err(ApiError::Rejected(
                "payload read: payload_hash_mismatch".into(),
            ));
        }
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; STREAM_CHUNK];
        let mut counted = 0u64;
        loop {
            let n = reply.read_chunk(&mut buf).map_err(transient)?;
            if n == 0 {
                break;
            }
            counted += n as u64;
            if counted > length {
                return Err(ApiError::Rejected(
                    "payload read: longer than its declared length".into(),
                ));
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n])
                .map_err(|e| ApiError::Rejected(format!("payload read: writer: {e}")))?;
        }
        let digest: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if counted != length || digest != sha256 {
            return Err(ApiError::Rejected(
                "payload read: payload_hash_mismatch: the bytes do not match the declared length and sha256"
                    .into(),
            ));
        }
        Ok(PayloadRead {
            length,
            sha256: digest,
        })
    }
}

/// Scheduler controller client for `worker.drain`, `worker.finish`, `worker.enroll`, `worker.revoke` and the
/// `scheduler.*` reads over mutual-TLS QUIC.
pub struct QuicControllerClient {
    tenant: String,
    rpc: BlockingClient,
}

impl QuicControllerClient {
    pub fn connect(
        addr: SocketAddr,
        server_name: impl Into<String>,
        identity: &Identity,
        trust: &Trust,
        tenant: impl Into<String>,
    ) -> Result<QuicControllerClient, QuicError> {
        let rpc = BlockingClient::new(addr, server_name, identity, trust)?;
        Ok(QuicControllerClient {
            tenant: tenant.into(),
            rpc,
        })
    }

    pub fn tenant(&self) -> &str {
        &self.tenant
    }

    pub fn begin_drain(&self, scope: &WorkerScope) -> Result<DrainReply, ApiError> {
        let v = self.call_json(
            OP_DRAIN,
            json!({
                "tenant": scope.tenant,
                "agent_type": scope.agent_type,
                "worker_id": scope.worker_id,
                "incarnation": scope.incarnation,
            }),
        )?;
        let state = v
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let owned_claims = string_array(&v, "owned_claims");
        Ok(DrainReply {
            state,
            owned_claims,
        })
    }

    pub fn finish_drain(
        &self,
        scope: &WorkerScope,
        forced: bool,
    ) -> Result<FinishDrainReply, ApiError> {
        let v = self.call_json(
            OP_FINISH,
            json!({
                "tenant": scope.tenant,
                "agent_type": scope.agent_type,
                "worker_id": scope.worker_id,
                "incarnation": scope.incarnation,
                "forced": forced,
            }),
        )?;
        let abandoned = string_array(&v, "abandoned");
        Ok(FinishDrainReply { abandoned })
    }

    /// Bind a replica certificate's fingerprint to the exact worker scope, before that incarnation starts. Both
    /// calls are idempotent, so the transport may resend them.
    pub fn enroll_worker(&self, scope: &WorkerScope, fingerprint: &str) -> Result<(), ApiError> {
        self.call_json(OP_ENROLL, Self::fingerprint_body(scope, fingerprint))
            .map(|_| ())
    }

    /// Remove the binding of a replica certificate. `Ok(false)` when the server held no binding for it.
    pub fn revoke_worker(&self, scope: &WorkerScope, fingerprint: &str) -> Result<bool, ApiError> {
        let v = self.call_json(OP_REVOKE, Self::fingerprint_body(scope, fingerprint))?;
        Ok(v.get("revoked").and_then(Value::as_bool).unwrap_or(false))
    }

    fn fingerprint_body(scope: &WorkerScope, fingerprint: &str) -> Value {
        json!({
            "tenant": scope.tenant,
            "agent_type": scope.agent_type,
            "worker_id": scope.worker_id,
            "incarnation": scope.incarnation,
            "fingerprint": fingerprint,
        })
    }

    /// Tasks of the type that can be claimed now.
    pub fn pending(&self, agent_type: &str) -> Result<u64, ApiError> {
        let v = self.call_json(OP_PENDING, self.type_scope(agent_type))?;
        v.get("pending")
            .and_then(Value::as_u64)
            .ok_or_else(|| ApiError::Rejected("scheduler.pending: no count in the reply".into()))
    }

    /// Every registry row of the type.
    pub fn workers(&self, agent_type: &str) -> Result<Vec<WorkerRow>, ApiError> {
        let v = self.call_json(OP_WORKERS, self.type_scope(agent_type))?;
        let rows = v
            .get("workers")
            .and_then(Value::as_array)
            .ok_or_else(|| ApiError::Rejected("scheduler.workers: no rows in the reply".into()))?;
        rows.iter()
            .map(|r| {
                let s = |k: &str| {
                    r.get(k)
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .ok_or_else(|| {
                            ApiError::Rejected(format!("scheduler.workers: missing {k}"))
                        })
                };
                let n = |k: &str| {
                    r.get(k).and_then(Value::as_u64).ok_or_else(|| {
                        ApiError::Rejected(format!("scheduler.workers: missing {k}"))
                    })
                };
                Ok(WorkerRow {
                    worker_id: s("worker_id")?,
                    incarnation: s("incarnation")?,
                    state: s("state")?,
                    slots: n("slots")?,
                    free_slots: n("free_slots")?,
                    report_age_secs: r.get("report_age_secs").and_then(Value::as_u64),
                    reported_claims: string_array(r, "reported_claims"),
                })
            })
            .collect()
    }

    /// Workers the API proves idle: accepting, fresh, no claims, idle long enough.
    pub fn idle_workers(
        &self,
        agent_type: &str,
        idle_after_secs: u32,
        stale_after_secs: u32,
    ) -> Result<Vec<String>, ApiError> {
        let mut body = self.type_scope(agent_type);
        body["idle_after_secs"] = json!(idle_after_secs);
        body["stale_after_secs"] = json!(stale_after_secs);
        let v = self.call_json(OP_IDLE, body)?;
        Ok(string_array(&v, "workers"))
    }

    fn type_scope(&self, agent_type: &str) -> Value {
        json!({ "tenant": self.tenant, "agent_type": agent_type })
    }

    fn call_json(&self, op: &str, body: Value) -> Result<Value, ApiError> {
        let trace = TraceContext::new_root();
        let bytes = body.to_string().into_bytes();
        let reply = self
            .rpc
            .call_retrying(op, &trace, &bytes)
            .map_err(|e| ApiError::Transient(e.to_string()))?;
        if reply.status == 200 {
            serde_json::from_slice(&reply.body)
                .map_err(|e| ApiError::Rejected(format!("bad JSON response: {e}")))
        } else {
            Err(map_status_error(reply.status, &reply.body))
        }
    }
}

fn parse_claimed_task(v: &Value) -> Result<Option<Task>, ApiError> {
    let Some(t) = v.get("task") else {
        return Ok(None);
    };
    if t.is_null() {
        return Ok(None);
    }
    let str_col = |k: &str| -> Result<String, ApiError> {
        t.get(k)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| ApiError::Rejected(format!("missing task field {k}")))
    };
    let u32_col = |k: &str| -> Result<u32, ApiError> {
        t.get(k)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| ApiError::Rejected(format!("bad task numeric field {k}")))
    };
    Ok(Some(Task {
        id: str_col("id")?,
        job_type: str_col("job_type")?,
        payload: t.get("payload").cloned().unwrap_or(Value::Null),
        idempotency_key: str_col("idempotency_key")?,
        attempt: u32_col("attempt")?,
        max_attempts: u32_col("max_attempts")?,
        token: str_col("token")?,
        // Kept only when well formed: a malformed value is dropped and the task span starts a new trace.
        traceparent: t
            .get("traceparent")
            .and_then(Value::as_str)
            .and_then(TraceContext::parse)
            .map(|c| c.traceparent()),
    }))
}

fn string_array(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn map_status_error(status: u16, body: &[u8]) -> ApiError {
    let msg = serde_json::from_slice::<Value>(body)
        .ok()
        .map(|v| {
            let code = v.get("error").and_then(Value::as_str).unwrap_or("error");
            let m = v.get("message").and_then(Value::as_str).unwrap_or("");
            format!("{code}: {m}")
        })
        .unwrap_or_else(|| format!("status {status}"));
    let unsupported_op = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(Value::as_str)
                .map(|e| e == "unsupported_op")
        })
        .unwrap_or(false);
    match status {
        501 => ApiError::Unsupported(msg),
        404 if unsupported_op => ApiError::Unsupported(msg),
        500..=599 => ApiError::Transient(msg),
        _ => ApiError::Rejected(msg),
    }
}
