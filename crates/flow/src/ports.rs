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
//!
//! # Adopting pending work
//!
//! A port that answers [`PortReply::Pending`] takes on a duty. The driver
//! appends `StepPending` after the port returns, so a crash in between leaves
//! the command in flight with no handle. Then the reissue carries the key and
//! `handle: None`, and the port must find the work it started under that key.
//! After the append the reissue carries the key and the handle. In both cases
//! the port starts no second piece of outside work and spends nothing a second
//! time. A port that cannot look up work by key must not answer `Pending`.
//!
//! # Logging a send before it happens
//!
//! Some outside work gets its name only in the reply that starts it, so a crash
//! between that reply and the `StepPending` append leaves nothing on the log to
//! find it by. Such a port calls [`PortCall::log_sending`] with a handle of its
//! own before it starts the work. The driver appends that handle as a
//! `StepPending` event and returns only once it is durable. A reissue after a
//! crash then carries that handle, and the port looks for the work it may have
//! started. The record is an ordinary `StepPending`, so a log that holds one
//! replays on every build that reads `StepPending`, and the reducer is
//! unchanged.

use forge_flow_model::event_log::LogRecord;
use forge_flow_model::reduce::{AttemptKey, ExecState};
use forge_flow_model::spend::Spend;
use forge_flow_model::types::FlowStep;

/// Makes a handle durable as the command's `StepPending` event. Returns only
/// once the record is durable. See "Logging a send before it happens" in the
/// module documentation.
pub type SendingLog<'a> = dyn Fn(&str) -> Result<(), String> + 'a;

/// What the driver asks a port to perform.
#[derive(Clone, Copy)]
pub struct PortCall<'a> {
    /// The idempotency key of this attempt. A reissue after a crash carries the
    /// key the first issue carried.
    pub key: &'a AttemptKey,
    pub step: &'a FlowStep,
    /// The handle this port gave when it last answered `Pending` for this key.
    /// `None` on a first issue, and on a reissue of a command whose pending
    /// answer was never logged. See "Adopting pending work" in the module
    /// documentation.
    pub handle: Option<&'a str>,
    /// The prompt with its variables and step outputs bound. Empty for a `run`
    /// or `wait` step.
    pub prompt: &'a str,
    /// Where the port logs a handle before it starts outside work. The driver
    /// always supplies it. `None` only from a caller that keeps no log, which
    /// then cannot close the window between a send and its `StepPending`.
    pub sending: Option<&'a SendingLog<'a>>,
}

impl PortCall<'_> {
    /// Append `handle` as this command's `StepPending` event before the port
    /// starts outside work, and wait until it is durable. `Ok(false)` when the
    /// caller keeps no log, so nothing was recorded.
    pub fn log_sending(&self, handle: &str) -> Result<bool, String> {
        match self.sending {
            Some(log) => log(handle).map(|()| true),
            None => Ok(false),
        }
    }
}

impl std::fmt::Debug for PortCall<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PortCall")
            .field("key", self.key)
            .field("step", self.step)
            .field("handle", &self.handle)
            .field("prompt", &self.prompt)
            .field("sending", &self.sending.is_some())
            .finish()
    }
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
    /// The work started and has no answer yet. `handle` is the port's opaque
    /// name for that work. The driver logs it, runs whatever else can run, and
    /// returns [`crate::Ended::Waiting`] to its host. The host chooses when to
    /// call the driver again, so there is no wake time. The next call issues
    /// the command again under the same key with the handle, and the port
    /// answers `Finished`, `Refused`, `Failed`, or `Pending` again.
    Pending { handle: String },
    /// The step could not be attempted, or its reply cannot be taken. Nothing
    /// is recorded for it, so the execution stays at the step and a later run
    /// issues it again. The run ends with [`crate::DriverError::Aborted`]. A
    /// host that must report its own error keeps it and reads it back.
    Aborted { reason: String },
}

/// Performs a `prompt` step.
pub trait PromptPort {
    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply;

    /// Whether the port binds `{{steps.<id>.output}}` itself, last. A port that
    /// resolves other placeholders first (`@skill:`, `{{feature.*}}`) must bind
    /// step outputs after them, so that an output holding `{{` or `@skill:`
    /// reaches the agent as text. The driver then hands over the prompt with
    /// its `${name}` variables replaced and its step outputs still unbound.
    fn binds_late(&self) -> bool {
        false
    }

    /// A judge that runs after a prompt step was recorded and the flow is still
    /// running (workctl's spin check). `Some(reason)` halts the execution as
    /// `JudgedStalled`. The default never judges.
    fn judge(&mut self, _state: &ExecState) -> Option<String> {
        None
    }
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

    /// The state of an execution this store keeps as a snapshot and not as a
    /// log. Asked only when [`LogStore::replay`] returned no records. `Some`
    /// seeds the driver with that state and no `Started` event is appended, so
    /// an execution recorded before the log existed finishes from where its
    /// record says it stands. The default is `None`: an empty log is a new run.
    fn seed(&mut self) -> Option<ExecState> {
        None
    }

    /// Called before the driver reduces a reply, so a store that shares a
    /// wallet between executions can bring `state.spend` up to date.
    fn refresh(&mut self, _state: &mut ExecState) {}

    /// Called after each durable change, with the state it produced. A store
    /// that keeps a snapshot writes it here. An error ends the run.
    fn observe(&mut self, _state: &mut ExecState) -> Result<(), String> {
        Ok(())
    }
}
