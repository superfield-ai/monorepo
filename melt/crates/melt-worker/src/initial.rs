//! The first task a launch hands a worker (`melt-initial-task-payload-at-launch`, `docs/design/scheduler.md`,
//! "Initial task payload at launch").
//!
//! A scheduler launch may carry one task the API server pre-claimed for this replica. The launch puts it in the
//! environment variable `MELT_INITIAL_TASK`, a JSON object with the task, its claim token and its payload:
//!
//! ```text
//! {"v":1,
//!  "task":{"id","job_type","payload","idempotency_key","attempt","max_attempts","token","traceparent"},
//!  "payload":{"name","length","sha256","inline"?}}      inline = base64 of at most 65536 bytes
//! ```
//!
//! The worker registers as it always does, then runs that task with no `worker.claim` call. Heartbeat, complete
//! and fail are the unchanged ops under the same token, so the claim proof, the lease and the owner check hold as
//! for a claimed task. Every later task comes through the normal claim, wake and park path in the same process.
//! A variable that is absent means today's behaviour. A variable that is present and malformed is refused by name
//! (the worker would otherwise hold a pre-claimed task it never runs, until the lease expires).

use crate::worker::{hash_hex, Task};
use melt_core::Config;
use serde_json::Value;

/// The environment variable a launch hands the worker its first task in.
pub const ENV_INITIAL_TASK: &str = "MELT_INITIAL_TASK";

/// The most payload bytes a launch carries inline: 64 KiB. A larger payload is read with `worker.payload_read`.
pub const INITIAL_PAYLOAD_INLINE_MAX: usize = 65_536;

/// Why `MELT_INITIAL_TASK` was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitialTaskError {
    /// Not a bundle this worker understands. The text names the field and never holds the value.
    Malformed(&'static str),
    /// The inline bytes do not have the length or SHA-256 the bundle declares.
    HashMismatch,
}

impl std::fmt::Display for InitialTaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InitialTaskError::Malformed(m) => write!(f, "{ENV_INITIAL_TASK} is malformed: {m}"),
            InitialTaskError::HashMismatch => write!(
                f,
                "{ENV_INITIAL_TASK} inline payload does not match its declared length and sha256"
            ),
        }
    }
}

impl std::error::Error for InitialTaskError {}

/// The payload a launch names for the initial task: its name, the length and SHA-256 the API server declared, and
/// the bytes when they rode inline.
#[derive(Clone, PartialEq, Eq)]
pub struct InitialPayload {
    pub name: String,
    pub length: u64,
    pub sha256: String,
    bytes: Option<Vec<u8>>,
}

impl std::fmt::Debug for InitialPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InitialPayload")
            .field("name", &self.name)
            .field("length", &self.length)
            .field("sha256", &self.sha256)
            .field("inline", &self.bytes.is_some())
            .finish()
    }
}

impl InitialPayload {
    /// The inline bytes, checked against `sha256` and `length`. `None` when the payload was over
    /// [`INITIAL_PAYLOAD_INLINE_MAX`]: read it with [`crate::PayloadOut::read_initial_payload`].
    pub fn inline(&self) -> Option<&[u8]> {
        self.bytes.as_deref()
    }
}

/// The initial task of a launch: the pre-claimed task, with its claim token, and its payload.
#[derive(Clone, PartialEq)]
pub struct InitialTask {
    pub task: Task,
    pub payload: InitialPayload,
}

impl std::fmt::Debug for InitialTask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The claim token is a secret of the claim: it is never printed.
        f.debug_struct("InitialTask")
            .field("task", &self.task.id)
            .field("payload", &self.payload)
            .finish()
    }
}

impl InitialTask {
    /// Read `MELT_INITIAL_TASK`. `Ok(None)` when it is absent or empty: the worker registers and claims as it always
    /// has. A present value that cannot be read is an error, never silently dropped.
    pub fn from_config(c: &Config) -> Result<Option<InitialTask>, InitialTaskError> {
        match c.require(ENV_INITIAL_TASK) {
            Err(_) => Ok(None),
            Ok(v) if v.is_empty() => Ok(None),
            Ok(v) => InitialTask::parse(v).map(Some),
        }
    }

    /// Parse one bundle. The inline bytes are decoded and checked against the declared length and SHA-256.
    pub fn parse(text: &str) -> Result<InitialTask, InitialTaskError> {
        use InitialTaskError::Malformed;
        let v: Value = serde_json::from_str(text).map_err(|_| Malformed("not JSON"))?;
        if v.get("v").and_then(Value::as_u64) != Some(1) {
            return Err(Malformed("unknown version"));
        }
        let t = v.get("task").ok_or(Malformed("no task"))?;
        let text_of = |o: &Value, k: &'static str| -> Result<String, InitialTaskError> {
            o.get(k)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or(Malformed(k))
        };
        let num_of = |o: &Value, k: &'static str| -> Result<u32, InitialTaskError> {
            o.get(k)
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(Malformed(k))
        };
        let task = Task {
            id: text_of(t, "id")?,
            job_type: text_of(t, "job_type")?,
            payload: t.get("payload").cloned().ok_or(Malformed("payload"))?,
            idempotency_key: text_of(t, "idempotency_key")?,
            attempt: num_of(t, "attempt")?,
            max_attempts: num_of(t, "max_attempts")?,
            token: text_of(t, "token")?,
            traceparent: t
                .get("traceparent")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        let p = v.get("payload").ok_or(Malformed("no payload"))?;
        let name = text_of(p, "name")?;
        let sha256 = text_of(p, "sha256")?;
        let length = p
            .get("length")
            .and_then(Value::as_u64)
            .ok_or(Malformed("length"))?;
        let bytes = match p.get("inline") {
            None | Some(Value::Null) => None,
            Some(Value::String(b64)) => {
                use base64::Engine as _;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|_| Malformed("inline is not base64"))?;
                if bytes.len() > INITIAL_PAYLOAD_INLINE_MAX
                    || bytes.len() as u64 != length
                    || hash_hex(&bytes) != sha256
                {
                    return Err(InitialTaskError::HashMismatch);
                }
                Some(bytes)
            }
            Some(_) => return Err(Malformed("inline")),
        };
        Ok(InitialTask {
            task,
            payload: InitialPayload {
                name,
                length,
                sha256,
                bytes,
            },
        })
    }
}
