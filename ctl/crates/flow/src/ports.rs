//! The three ports the driver talks through (`control-flow-design.md`, section 2).
//!
//! * [`PromptPort`] performs a `prompt` step.
//! * [`RunPort`] performs a `run` or `wait` step.
//! * [`LogStore`] appends and replays the event log.
//!
//! A host implements them. The driver names no database, no vendor and no
//! process, so this file names no persistence item either.
//!
//! # Honouring the attempt key
//!
//! Every [`PortCall`] carries an [`AttemptKey`]. After a crash between a port's
//! effect and the log append, the driver reissues the call under the same key.
//! A port that can recognise a key it has already served adopts that work and
//! never starts it twice. Which ports can:
//!
//! | Port | Honours the key | Why |
//! |---|---|---|
//! | [`crate::file_log::FileLog`] | yes | An append of a record whose `seq` is already durable is a no-op, and a differing record under that `seq` is refused. |
//! | A port that keeps a reply journal keyed by the attempt key | yes | It answers a seen key from the journal. The driver tests use one. |
//! | workctl's vendor CLI prompt port | no | A vendor process has no idempotency key. A crash while it runs leaves an unknown outcome, and the reissue starts it again. |
//! | workctl's run executor port | no, in `flow run --once` | The executor's exactly-once record is a sidecar of the plan store, and `flow run --once` writes nothing there. A crash after the commands ran and before the append runs them again. |
//!
//! A port that cannot honour the key must say so in its own documentation. It
//! must never claim an adoption it cannot prove.

use forge_flow_model::event_log::LogRecord;
use forge_flow_model::reduce::AttemptKey;
use forge_flow_model::spend::Spend;
use forge_flow_model::types::FlowStep;

/// What the driver asks a port to perform.
#[derive(Debug, Clone, Copy)]
pub struct PortCall<'a> {
    /// The idempotency key of this attempt. A reissue after a crash carries the
    /// key the first issue carried.
    pub key: &'a AttemptKey,
    pub step: &'a FlowStep,
    /// The prompt with its variables and step outputs bound. Empty for a `run`
    /// or `wait` step.
    pub prompt: &'a str,
}

/// How a port answered a call.
#[derive(Debug, Clone, PartialEq)]
pub enum PortReply {
    /// The step produced a reply. What it concludes is read from the reply.
    Finished {
        reply: String,
        spend: Spend,
        node: Option<String>,
    },
    /// The step was declined on principle. It is a conclusion and is never
    /// retried.
    Refused { reason: String },
    /// The step ran and failed.
    Failed { reason: String },
    /// The work started and has no answer yet. `wake_after` is the port's hint
    /// for when to look again. The driver does not wait: it ends the run with
    /// an error that names the step (waiting is design step 9).
    Pending {
        handle: String,
        wake_after: Option<u64>,
    },
}

/// Performs a `prompt` step.
pub trait PromptPort {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply;
}

/// Performs a `run` or `wait` step.
pub trait RunPort {
    fn run(&mut self, call: &PortCall<'_>) -> PortReply;
}

/// Holds the event log of one execution.
pub trait LogStore {
    /// Every record appended so far, in order.
    fn replay(&mut self) -> Result<Vec<LogRecord>, String>;
    /// Make `records` durable. Each record's `seq` is its position in the log.
    fn append(&mut self, records: &[LogRecord]) -> Result<(), String>;
}
