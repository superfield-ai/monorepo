//! Executor adapters: the transport between Platform's dispatcher and the system that runs a service request's
//! operation (`platform/docs/architecture.md`, "Service request dispatch").
//!
//! An adapter only moves an operation and its state across one boundary. It holds no policy. It never decides
//! when to submit, when to retry, what a reply means for the request, or which operation ID to use. The
//! dispatcher (`dispatch.rs`) owns all of that. An adapter answers three questions about one operation ID:
//! submit it, look it up, and cancel it.
//!
//! **The HTTP adapter's contract.** It speaks JSON to the executor at `PLATFORM_EXECUTOR_URL`.
//! - `POST <url>/operations` with the [`Operation`]. `200`, `201`, or `202` mean the executor holds that operation
//!   ID now. `409` means it already held it. Both are [`Submit::Accepted`]. Any other `4xx` is a definite refusal.
//!   A `5xx`, a transport error, or a reply naming another operation ID leaves the outcome unknown.
//! - `GET <url>/operations/<operation_id>` answers the operation's [`Report`], or `404` when the executor never
//!   accepted that ID. Anything else is an error, and the dispatcher learns nothing from it.
//! - `POST <url>/operations/<operation_id>/cancel` asks the executor to stop that exact operation, end its
//!   children, and revoke its credential grants. A repeat is harmless. Any `2xx` or `404` is an answer. Platform
//!   learns whether the operation stopped only from a later lookup, never from this call.
//! - A report may carry an [`Inventory`]: the operation's children and credential grants that are still alive.
//!   Platform ends a canceled request only on a stopped report whose inventory lists both, empty
//!   (`cancellation.rs`).
//! - A CI operation's succeeded report carries `receipt`, the execution receipt protected flowd signed for it.
//!   The operation's `params` name the `workflow_digest` and the `sandbox` it must run under (`ci_runs.rs`).

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The largest reply the adapter reads from an executor. A report carries its artifacts inline.
const MAX_REPLY: u64 = 64 * 1024 * 1024;

/// One scoped executor operation. The dispatcher builds it from the durable dispatch record, so every field is
/// the same on every attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    /// The stable executor identity. Platform records it before any submission.
    pub operation_id: String,
    pub dispatch_id: String,
    pub request_id: String,
    pub tenant_id: String,
    pub project_id: Option<String>,
    pub kind: String,
    pub repository: String,
    /// The pinned source: the commit, its retained snapshot, and the snapshot's manifest digest.
    pub commit_sha: String,
    pub snapshot_id: String,
    pub manifest_digest: String,
    pub tool_version: String,
    pub policy_version: String,
    pub params: Value,
}

/// One artifact an executor reports, with its bytes inline.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub name: String,
    #[serde(default)]
    pub content_base64: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub mime_type: Option<String>,
}

/// What an executor says about one operation. A terminal report echoes the versions it ran, so the dispatcher can
/// refuse a result that ran under anything other than what the record pinned.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub operation_id: String,
    /// `queued`, `running`, `canceling`, `canceled`, `succeeded`, or `failed`.
    pub status: String,
    #[serde(default)]
    pub tool_version: Option<String>,
    #[serde(default)]
    pub policy_version: Option<String>,
    #[serde(default)]
    pub commit_sha: Option<String>,
    #[serde(default)]
    pub manifest_digest: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub logs: String,
    #[serde(default)]
    pub artifacts: Vec<Artifact>,
    /// What the executor says really ran the steps, and what each used. Platform keeps only the fields it knows
    /// (`ci_runs::facts_of`). It is an account, never evidence: no decision reads it.
    #[serde(default)]
    pub run: Option<serde_json::Value>,
    /// What a CI run asked of Sharp's trace, and the trace (`ci_runs::trace_of`). `None` when the executor reported
    /// none. It is an account, never evidence.
    #[serde(default)]
    pub selection: Option<serde_json::Value>,
    /// What of the operation is still alive. `None` when the executor said nothing about it.
    #[serde(default)]
    pub inventory: Option<Inventory>,
    /// A CI operation's signed flowd execution receipt, `{ "payload", "signature" }`. A succeeded CI report
    /// without one that Platform verifies fails its request (`ci_runs.rs`). Other kinds leave it out.
    #[serde(default)]
    pub receipt: Option<Value>,
}

/// The parts of one operation that are still alive, as its executor reports them. A list the executor left out is
/// `None`, which is not the same as empty: Platform never reads a missing list as "nothing survives".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    /// Child processes, VMs, or sessions the operation started that have not ended.
    #[serde(default)]
    pub children: Option<Vec<Value>>,
    /// Credential grants issued for the operation that are not yet revoked.
    #[serde(default)]
    pub credential_grants: Option<Vec<Value>>,
}

impl Inventory {
    /// The inventory of an operation that holds nothing: no child and no credential grant.
    pub fn empty() -> Inventory {
        Inventory {
            children: Some(Vec::new()),
            credential_grants: Some(Vec::new()),
        }
    }

    /// True only when both lists are present and empty.
    pub fn is_clean(&self) -> bool {
        matches!((&self.children, &self.credential_grants), (Some(c), Some(g)) if c.is_empty() && g.is_empty())
    }
}

/// The outcome of one submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Submit {
    /// The executor holds the operation ID, from this call or an earlier one.
    Accepted,
    /// The executor refused the operation for good.
    Refused { status: u16, detail: String },
    /// Nobody knows whether the executor holds it. Only a lookup of the same ID can tell.
    Unknown { detail: String },
}

/// The answer to a lookup that reached the executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    Found(Box<Report>),
    /// The executor never accepted this operation ID.
    Absent,
}

/// The transport to one executor. Every method names the operation by its stable ID.
pub trait Executor: Send + Sync {
    /// The adapter's name, recorded with each dispatch.
    fn name(&self) -> &'static str;
    fn submit(&self, op: &Operation) -> Submit;
    /// `Err` means the lookup did not reach a definite answer.
    fn query(&self, operation_id: &str) -> Result<Lookup, String>;
    fn cancel(&self, operation_id: &str) -> Result<(), String>;
}

/// An executor and its per-call timeout.
pub type Configured = (Arc<dyn Executor>, Duration);

/// The executor from `PLATFORM_EXECUTOR_URL`, and its per-call timeout from `PLATFORM_EXECUTOR_TIMEOUT_SECS`
/// (default 10), or `None` when no executor is configured. A bad setting is an error, so the worker refuses to
/// start rather than run without one.
pub fn from_env() -> Result<Option<Configured>, String> {
    let Ok(url) = std::env::var("PLATFORM_EXECUTOR_URL") else {
        return Ok(None);
    };
    let url = url.trim().trim_end_matches('/').to_string();
    if !(url.starts_with("http://") || url.starts_with("https://"))
        || url.contains(char::is_whitespace)
    {
        return Err("PLATFORM_EXECUTOR_URL must be an http or https URL".into());
    }
    let timeout = match std::env::var("PLATFORM_EXECUTOR_TIMEOUT_SECS") {
        Err(_) => 10,
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if (1..=600).contains(&n) => n,
            _ => {
                return Err(
                    "PLATFORM_EXECUTOR_TIMEOUT_SECS must be a whole number from 1 to 600".into(),
                )
            }
        },
    };
    let timeout = Duration::from_secs(timeout);
    Ok(Some((Arc::new(HttpExecutor::new(url, timeout)), timeout)))
}

/// The HTTP adapter. Its contract is in the module comment.
pub struct HttpExecutor {
    base: String,
    client: ureq::Agent,
}

impl HttpExecutor {
    pub fn new(base: String, timeout: Duration) -> Self {
        let client = ureq::AgentBuilder::new()
            .timeout(timeout)
            .redirects(0)
            .build();
        Self { base, client }
    }

    fn operation_url(&self, operation_id: &str) -> Result<String, String> {
        if operation_id.is_empty()
            || !operation_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("invalid_operation_id".into());
        }
        Ok(format!("{}/operations/{operation_id}", self.base))
    }
}

fn read_json(res: ureq::Response) -> Result<Value, String> {
    let mut buf = Vec::new();
    res.into_reader()
        .take(MAX_REPLY)
        .read_to_end(&mut buf)
        .map_err(|e| format!("executor_reply_unreadable: {e}"))?;
    serde_json::from_slice(&buf).map_err(|e| format!("executor_reply_not_json: {e}"))
}

impl Executor for HttpExecutor {
    fn name(&self) -> &'static str {
        "http"
    }

    fn submit(&self, op: &Operation) -> Submit {
        let body = match serde_json::to_string(op) {
            Ok(b) => b,
            Err(e) => {
                return Submit::Unknown {
                    detail: format!("encode: {e}"),
                }
            }
        };
        let res = self
            .client
            .post(&format!("{}/operations", self.base))
            .set("Content-Type", "application/json")
            .send_string(&body);
        match res {
            Ok(r) => {
                let status = r.status();
                // An accepting executor names the ID it holds. A reply naming another ID proves nothing.
                match read_json(r) {
                    Ok(doc)
                        if doc["operation_id"].as_str().is_none()
                            || doc["operation_id"].as_str() == Some(&op.operation_id) =>
                    {
                        Submit::Accepted
                    }
                    Ok(_) => Submit::Unknown {
                        detail: format!("executor_named_another_operation (status {status})"),
                    },
                    // The executor answered success but the body was lost: it may hold the operation.
                    Err(e) => Submit::Unknown { detail: e },
                }
            }
            Err(ureq::Error::Status(409, _)) => Submit::Accepted,
            Err(ureq::Error::Status(status, r)) if (400..500).contains(&status) => {
                let detail = read_json(r)
                    .ok()
                    .and_then(|d| d["error"].as_str().map(str::to_string))
                    .unwrap_or_else(|| format!("executor_refused_{status}"));
                Submit::Refused { status, detail }
            }
            Err(ureq::Error::Status(status, _)) => Submit::Unknown {
                detail: format!("executor_status_{status}"),
            },
            Err(e) => Submit::Unknown {
                detail: format!("executor_transport: {e}"),
            },
        }
    }

    fn query(&self, operation_id: &str) -> Result<Lookup, String> {
        let url = self.operation_url(operation_id)?;
        match self.client.get(&url).call() {
            Ok(r) => {
                let doc = read_json(r)?;
                let report: Report = serde_json::from_value(doc)
                    .map_err(|e| format!("executor_report_malformed: {e}"))?;
                Ok(Lookup::Found(Box::new(report)))
            }
            Err(ureq::Error::Status(404, _)) => Ok(Lookup::Absent),
            Err(ureq::Error::Status(status, _)) => Err(format!("executor_status_{status}")),
            Err(e) => Err(format!("executor_transport: {e}")),
        }
    }

    fn cancel(&self, operation_id: &str) -> Result<(), String> {
        let url = format!("{}/cancel", self.operation_url(operation_id)?);
        match self.client.post(&url).call() {
            Ok(_) | Err(ureq::Error::Status(404, _)) => Ok(()),
            Err(e) => Err(format!("executor_cancel: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_operation_id_outside_the_safe_alphabet_never_reaches_a_url() {
        let ex = HttpExecutor::new("http://127.0.0.1:9".into(), Duration::from_secs(1));
        assert!(ex.operation_url("op-1234").is_ok());
        assert!(ex.operation_url("../admin").is_err());
        assert!(ex.operation_url("op/1").is_err());
        assert!(ex.operation_url("").is_err());
    }
}
