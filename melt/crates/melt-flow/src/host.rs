//! The product worker host: one queue task runs one flow execution on the shared driver (`forge-flow`).
//!
//! A product registers a [`FlowHandler`] for a job type. It holds no transition logic. It supplies the driver's three
//! ports: an [`InferencePromptPort`] over `melt-inference`, the product's Postgres through the queue API
//! ([`AppOpLogStore`]), and no run port. The task is the execution, and its id is the execution id.
//!
//! * The driver replays the log, then performs the command in flight, appends the event, and reduces. Every event is
//!   durable before the next command is issued.
//! * A step that submits a model batch answers pending. The driver returns `Waiting`, and the handler ends the task
//!   with [`Outcome::Parked`]. The queue wakes it. The next claim replays the log and the port adopts the batch.
//! * Before the port submits a batch, the host appends a sending record to the execution's own log (a `StepPending`
//!   with a looking handle and the send time). A crash before the batch's handle is logged leaves that record, and
//!   the next claim finds the batch at the provider instead of submitting again. A product keeps no intent record of
//!   its own (`crate::prompt_port`, "Finding a batch the log never recorded").
//! * The key is loaded before that record, so a refused key adds none. A batch step on its first attempt, with no
//!   record on the log, has then sent nothing: the task ends [`Outcome::Retry`] with a text that starts
//!   `request_not_sent` ([`crate::prompt_port::RequestNotSent`]). Every other refused key, a single call's included,
//!   ends the retry with the client's own error (`crate::prompt_port`, "A request that was never sent").
//! * A flow with a `run` or `wait` step is refused by step id before any event is logged and before any model call. A
//!   product never runs a shell. A caller that supplies [`FlowHandler::with_command_jobs`] runs a `run` step as a job
//!   in a sandbox, through [`crate::run_port`]. A `wait` step is still refused.
//! * A refusal by the model is a conclusion. It ends the flow as refused and the step is not retried.
//!
//! Flow versions, drafts and approval of a version stay with the product. An execution runs under the flow it began
//! with. On each claim the host reads the log first. A task with no log asks the product's [`FlowSource`] for the
//! approved flow ([`FlowWanted::Approved`]). A task whose log holds events asks for the flow of the digest the log
//! was begun with ([`FlowWanted::Started`]), so a newer approved flow never ends an execution already in flight, and
//! a batch it parked on is adopted and used. The log stays bound to that digest, so no execution is ever folded over
//! another flow's log.
//!
//! A product that can no longer supply the started flow (or supplies a flow with another digest) ends the task with
//! [`FlowLoadError::StartedFlowUnavailable`], before any model call. A batch the execution parked on is then never
//! adopted by the host: it runs to its end at the provider and is paid for. Its handle stays on the log as the last
//! `StepPending` event, so the product can read it ([`crate::prompt_port::PendingHandle::parse`]) and fetch or cancel
//! the batch itself.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use forge_flow::event_log::{step_replies, LogRecord};
use forge_flow::{Driver, DriverError, Ended, LogStore, RunPort, Start};
#[cfg(any(test, feature = "defeat"))]
use forge_flow::{PortCall, PortReply};
use forge_flow_model::reduce::{ExecState, Verdict};
use forge_flow_model::spend::Budget;
use forge_flow_model::types::{Flow, StepKind};
// SCOUT(orphan-code-keep-or-delete-decisions) EDIT: decision pending: a melt-inference delete forces this use to change (see the melt-inference line in Cargo.toml).
use melt_inference::{parent_from_traceparent, InferenceClient};
// SCOUT(orphan-code-keep-or-delete-decisions) EDIT: decision pending: a melt-worker delete forces this use to change (see the melt-worker line in Cargo.toml).
use melt_worker::{current_trace, Handler, Outcome, Task};
use serde::{Deserialize, Serialize};

use crate::log_store::{flow_digest, AppOpLogStore, AppOps, LogRefusal};
use crate::prompt_port::{HeldBatches, InferencePromptPort, RequestBuilder, RequestNotSent};
use crate::run_port::{self, CommandJobError, CommandJobsSource, JobRunPort};

/// Which flow the host asks the product for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowWanted<'a> {
    /// The current approved flow. Asked for a task whose log is empty: a new execution.
    Approved,
    /// The flow whose [`flow_digest`] is this one: the flow the execution began with, read from its log. The product
    /// keeps every version an execution may still run under, approved or since replaced.
    Started(&'a str),
}

/// The flow a task runs, as the product supplies it. An `Err` ends the task as terminal: for
/// [`FlowWanted::Started`] with [`FlowLoadError::StartedFlowUnavailable`].
pub type FlowSource = dyn Fn(&Task, FlowWanted<'_>) -> Result<Flow, String> + Send + Sync;

/// Why the host could not load the flow a task runs. Each ends the task as terminal, and the message starts with the
/// error's [`code`](FlowLoadError::code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowLoadError {
    /// The product could not supply the approved flow for a new execution.
    ApprovedFlowUnavailable { why: String },
    /// The product could not supply the flow the execution began with, or supplied one with another digest.
    StartedFlowUnavailable { digest: String, why: String },
}

impl FlowLoadError {
    /// The stable name of the error.
    pub fn code(&self) -> &'static str {
        match self {
            FlowLoadError::ApprovedFlowUnavailable { .. } => "approved_flow_unavailable",
            FlowLoadError::StartedFlowUnavailable { .. } => "started_flow_unavailable",
        }
    }
}

impl std::fmt::Display for FlowLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FlowLoadError::ApprovedFlowUnavailable { why } => {
                write!(f, "{}: the flow could not be loaded: {why}", self.code())
            }
            FlowLoadError::StartedFlowUnavailable { digest, why } => write!(
                f,
                "{}: the flow this execution began with (digest {digest}) could not be loaded, so the execution \
                 ends and a batch it waits on is not adopted: {why}",
                self.code()
            ),
        }
    }
}

impl std::error::Error for FlowLoadError {}

/// How long a parked task waits before the queue wakes it, unless the product sets another.
pub const DEFAULT_WAKE_AFTER: Duration = Duration::from_secs(30);

pub struct FlowHandler {
    ops: Arc<dyn AppOps>,
    client: Arc<InferenceClient>,
    flow: Arc<FlowSource>,
    requests: Arc<RequestBuilder>,
    wake_after: Duration,
    budget: Option<Budget>,
    command_jobs: Option<Arc<CommandJobsSource>>,
    held: HeldBatches,
    /// One runtime for every task: the client's pooled connections stay on the runtime that made them.
    runtime: tokio::runtime::Runtime,
    last_state: Mutex<Option<ExecState>>,
    #[cfg(any(test, feature = "defeat"))]
    defeat_adopt: bool,
    #[cfg(any(test, feature = "defeat"))]
    defeat_run_check: bool,
}

impl FlowHandler {
    pub fn new(
        ops: Arc<dyn AppOps>,
        client: Arc<InferenceClient>,
        flow: Arc<FlowSource>,
        requests: Arc<RequestBuilder>,
    ) -> Self {
        FlowHandler {
            ops,
            client,
            flow,
            requests,
            wake_after: DEFAULT_WAKE_AFTER,
            budget: None,
            command_jobs: None,
            held: Mutex::new(HashMap::new()),
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("a runtime for the model client"),
            last_state: Mutex::new(None),
            #[cfg(any(test, feature = "defeat"))]
            defeat_adopt: false,
            #[cfg(any(test, feature = "defeat"))]
            defeat_run_check: false,
        }
    }

    /// How long a parked task waits before the queue wakes it.
    pub fn with_wake_after(mut self, wake_after: Duration) -> Self {
        self.wake_after = wake_after;
        self
    }

    /// The budget a new execution starts with.
    pub fn with_budget(mut self, budget: Budget) -> Self {
        self.budget = Some(budget);
        self
    }

    /// Run each `run` step as a job of the host `source` gives. Without this call a flow with a `run` step is refused
    /// before any step starts.
    pub fn with_command_jobs(mut self, source: Arc<CommandJobsSource>) -> Self {
        self.command_jobs = Some(source);
        self
    }

    // Defeat switches: compiled only under cfg(test) or the `defeat` feature, so no release build exports them.
    /// Defeat runs only: the prompt port ignores the logged handle, so a reissued batch step submits again.
    #[cfg(any(test, feature = "defeat"))]
    pub fn defeat_adopt_for_test(mut self) -> Self {
        self.defeat_adopt = true;
        self
    }

    /// Defeat runs only: skip the refusal by step id, and give the driver a run port that refuses, so a prompt step
    /// before the run step still reaches the model.
    #[cfg(any(test, feature = "defeat"))]
    pub fn defeat_run_check_for_test(mut self) -> Self {
        self.defeat_run_check = true;
        self
    }

    /// The execution state after the most recent run that reached a conclusion or a wait. For the host's own
    /// inspection: the log is the authority, and its fold equals this.
    pub fn last_state(&self) -> Option<ExecState> {
        self.last_state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// The flow for this claim: the approved one for a new execution, else the one the log was begun with.
    fn load_flow(&self, task: &Task, started: Option<&str>) -> Result<Flow, FlowLoadError> {
        let Some(digest) = started else {
            return (self.flow)(task, FlowWanted::Approved)
                .map_err(|why| FlowLoadError::ApprovedFlowUnavailable { why });
        };
        let unavailable = |why| FlowLoadError::StartedFlowUnavailable {
            digest: digest.to_string(),
            why,
        };
        let flow = (self.flow)(task, FlowWanted::Started(digest)).map_err(unavailable)?;
        let supplied = flow_digest(&flow);
        if supplied != digest {
            return Err(unavailable(format!(
                "the product supplied a flow with digest {supplied}"
            )));
        }
        Ok(flow)
    }

    fn run(&self, task: &Task) -> Outcome {
        let mut log = AppOpLogStore::unbound(&*self.ops, task);
        let started = match log.started_digest() {
            Ok(started) => started,
            Err(why) => return Outcome::Retry(format!("event log: {why}")),
        };
        let flow = match self.load_flow(task, started.as_deref()) {
            Ok(flow) => flow,
            Err(why) => return Outcome::Terminal(why.to_string()),
        };
        log.bind(&flow);
        #[cfg(any(test, feature = "defeat"))]
        let skip_run_check = self.defeat_run_check;
        #[cfg(not(any(test, feature = "defeat")))]
        let skip_run_check = false;
        if !skip_run_check {
            let refused = match self.command_jobs {
                None => refuse_non_prompt(&flow),
                Some(_) => refuse_unserved(&flow),
            };
            if let Some(why) = refused {
                return Outcome::Terminal(why);
            }
        }
        let mut commands = match &self.command_jobs {
            Some(source) if flow.steps.iter().any(|s| s.kind() == StepKind::Run) => {
                match source(task) {
                    Ok(jobs) => Some(JobRunPort::new(jobs)),
                    Err(CommandJobError::Unsupported(why)) => {
                        return Outcome::Terminal(format!("no job host for this flow: {why}"))
                    }
                    Err(CommandJobError::Unknown(why) | CommandJobError::Unavailable(why)) => {
                        return Outcome::Retry(format!("no job host answered: {why}"))
                    }
                }
            }
            _ => None,
        };
        let traced = current_trace()
            .and_then(|trace| parent_from_traceparent(&trace.traceparent()))
            .map(|parent| self.client.with_parent(parent));
        let client: &InferenceClient = traced.as_ref().unwrap_or(&self.client);
        #[cfg_attr(not(any(test, feature = "defeat")), allow(unused_mut))]
        let mut port = InferencePromptPort::new(client, &*self.requests, &self.runtime, &self.held);
        #[cfg(any(test, feature = "defeat"))]
        if self.defeat_adopt {
            port = port.without_adopt_for_test();
        }
        let start = Start {
            exec_id: task.id.clone(),
            budget: self.budget,
            ..Start::default()
        };
        #[cfg(any(test, feature = "defeat"))]
        let mut refusing = NoRunPort;
        #[cfg(any(test, feature = "defeat"))]
        let run: Option<&mut dyn RunPort> = if self.defeat_run_check {
            Some(&mut refusing)
        } else {
            commands.as_mut().map(|p| p as &mut dyn RunPort)
        };
        #[cfg(not(any(test, feature = "defeat")))]
        let run: Option<&mut dyn RunPort> = commands.as_mut().map(|p| p as &mut dyn RunPort);
        let result = Driver::new(&flow, &mut port, run, &mut log).run(&start);
        if let Ok(report) = &result {
            *self.last_state.lock().unwrap_or_else(|p| p.into_inner()) = Some(report.state.clone());
        }
        match result {
            Ok(report) => match report.ended {
                Ended::Done { outcome } => match log.replay() {
                    Ok(records) => {
                        Outcome::Done(DonePayload::from_log(&task.id, &outcome, &records).encode())
                    }
                    Err(why) => Outcome::Retry(format!("event log: {why}")),
                },
                Ended::Refused { step, reason } => {
                    Outcome::Terminal(format!("flow refused at step {step}: {reason}"))
                }
                Ended::Halted(reason) => Outcome::Terminal(format!("flow halted: {reason:?}")),
                Ended::StepLimit { max } => {
                    Outcome::Retry(format!("the step limit of {max} was reached"))
                }
                Ended::Waiting { .. } => Outcome::Parked {
                    wake_after: self.wake_after,
                },
            },
            Err(DriverError::Log(why)) => match log.refusal() {
                Some(LogRefusal::FlowChanged) => Outcome::Terminal(
                    "the flow changed since this execution began, so its log is refused".into(),
                ),
                _ => Outcome::Retry(format!("event log: {why}")),
            },
            Err(DriverError::Stalled(why)) => Outcome::Terminal(format!("flow stalled: {why}")),
            Err(DriverError::Aborted { step, reason }) => {
                // A step that sent nothing names itself, and its code stays first so a caller can match it.
                if RequestNotSent::matches(&reason) {
                    Outcome::Retry(reason)
                } else {
                    Outcome::Retry(format!("step {step} aborted: {reason}"))
                }
            }
        }
    }
}

impl Handler for FlowHandler {
    fn handle(&self, task: &Task) -> Outcome {
        self.run(task)
    }
}

/// The payload of a finished task, as `Outcome::Done` carries it: `{execution, outcome, replies}`. `replies` holds
/// every answered step in log order, each response whole. The persisted `ExecState` caps its copy at
/// `MAX_PERSISTED_STEP_RESPONSE_CHARS`. The log event does not, so the cap and the event format are untouched.
///
/// A product decodes the task's result with one call: [`DonePayload::decode`]. The fields are declared in key order,
/// so the bytes equal the untyped payload this type replaced (the golden test holds them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DonePayload {
    /// The execution id, which is the task id.
    pub execution: String,
    /// The flow's conclusion, if it named one.
    pub outcome: Option<String>,
    /// Every answered step in log order. A retried step appears once per attempt.
    pub replies: Vec<DoneReply>,
}

/// One answered step of a [`DonePayload`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoneReply {
    pub attempt: u32,
    /// The step's whole reply.
    pub response: String,
    /// The step id.
    pub step: String,
    pub verdict: Verdict,
}

impl DonePayload {
    /// The payload of an execution that concluded with `outcome`, read from its log.
    pub fn from_log(execution: &str, outcome: &Option<String>, log: &[LogRecord]) -> Self {
        let replies = step_replies(log)
            .into_iter()
            .map(|r| DoneReply {
                attempt: r.attempt,
                response: r.reply,
                step: r.step_id,
                verdict: r.verdict,
            })
            .collect();
        DonePayload {
            execution: execution.to_string(),
            outcome: outcome.clone(),
            replies,
        }
    }

    /// The bytes `Outcome::Done` carries.
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a done payload serializes")
    }

    /// Read the bytes of a finished task's `Outcome::Done`.
    pub fn decode(bytes: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(bytes)
    }
}

/// The payload of a finished task as JSON text. See [`DonePayload`].
pub fn done_payload(execution: &str, outcome: &Option<String>, log: &[LogRecord]) -> String {
    serde_json::to_string(&DonePayload::from_log(execution, outcome, log))
        .expect("a done payload serializes")
}

/// The first step a product worker cannot perform, as a refusal that names it.
fn refuse_non_prompt(flow: &Flow) -> Option<String> {
    flow.steps.iter().find_map(|step| {
        let kind = match step.kind() {
            StepKind::Prompt => return None,
            StepKind::Run => "run",
            StepKind::Wait => "wait",
        };
        Some(format!(
            "step {} is a {kind} step, and a product worker has no run port: the flow is refused before any step starts",
            step.id
        ))
    })
}

/// The first step a product worker with a job host cannot perform. A `wait` step has no host here at all.
fn refuse_unserved(flow: &Flow) -> Option<String> {
    let why = flow.steps.iter().find_map(|step| match step.kind() {
        StepKind::Prompt => None,
        StepKind::Run => run_port::unserved(step),
        StepKind::Wait => Some(format!(
            "step {} is a wait step, and a product worker waits on no event",
            step.id
        )),
    })?;
    Some(format!("{why}: the flow is refused before any step starts"))
}

// Compiled only under cfg(test) or the `defeat` feature: only `defeat_run_check_for_test` installs it.
#[cfg(any(test, feature = "defeat"))]
/// A run port that declines every call. Only the run check's defeat run installs it.
struct NoRunPort;

#[cfg(any(test, feature = "defeat"))]
impl RunPort for NoRunPort {
    fn run(&mut self, call: &PortCall<'_>) -> PortReply {
        PortReply::Refused {
            reason: format!("step {} needs a run port", call.step.id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_flow_model::event_log::Entry;
    use forge_flow_model::reduce::{AttemptKey, Event, MAX_PERSISTED_STEP_RESPONSE_CHARS};
    use forge_flow_model::spend::Spend;

    fn finished(seq: u64, step: &str, reply: &str) -> LogRecord {
        LogRecord {
            seq,
            entry: Entry::Event(Event::StepFinished {
                key: AttemptKey {
                    exec_id: "x".into(),
                    step_id: step.into(),
                    attempt: 1,
                },
                verdict: Verdict::Finished,
                reply: reply.into(),
                spend: Spend::default(),
                node: None,
                now: 0,
            }),
        }
    }

    #[test]
    fn the_done_payload_carries_every_reply_whole() {
        let long = "y".repeat(MAX_PERSISTED_STEP_RESPONSE_CHARS * 3);
        let log = [finished(0, "a", "short"), finished(1, "b", &long)];
        let payload: serde_json::Value =
            serde_json::from_str(&done_payload("x", &Some("ok".into()), &log)).unwrap();
        assert_eq!(payload["execution"], "x");
        assert_eq!(payload["outcome"], "ok");
        let replies = payload["replies"].as_array().unwrap();
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0]["step"], "a");
        assert_eq!(replies[1]["response"].as_str().unwrap(), long);
        assert_eq!(replies[1]["verdict"], "finished");
    }

    /// Golden: the done payload's bytes. Keys sort, because the workspace never turns on serde_json's
    /// `preserve_order`.
    #[test]
    fn the_done_payload_bytes_are_unchanged() {
        let log = [finished(0, "a", "short"), finished(1, "b", "two\nlines")];
        assert_eq!(
            done_payload("x", &Some("ok".into()), &log),
            r#"{"execution":"x","outcome":"ok","replies":[{"attempt":1,"response":"short","step":"a","verdict":"finished"},{"attempt":1,"response":"two\nlines","step":"b","verdict":"finished"}]}"#
        );
        assert_eq!(
            done_payload("x", &None, &[]),
            r#"{"execution":"x","outcome":null,"replies":[]}"#
        );
    }

    /// A prompt port that answers each step with its own text, so every reply is told apart.
    struct Echo;

    impl forge_flow::PromptPort for Echo {
        fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
            PortReply::Finished {
                reply: format!("reply of {}", call.key.step_id),
                spend: Spend::default(),
                node: None,
            }
        }
    }

    /// A finished three-step flow: `Outcome::Done`'s bytes decode with one call to the typed payload, every reply in
    /// log order. The defeat run (dropping one reply in `DonePayload::from_log`) fails this test.
    #[test]
    fn a_finished_multi_step_flow_decodes_to_the_typed_payload_with_every_reply() {
        let flow = forge_flow::parse_flow_yaml(
            "name: three\nsteps:\n  - id: s1\n    prompt: one\n    default: s2\n  - id: s2\n    prompt: two\n    default: s3\n  - id: s3\n    prompt: three\n",
        )
        .expect("the fixture parses");
        let mut log = forge_flow::MemLog::default();
        let start = Start {
            exec_id: "exec-1".into(),
            ..Start::default()
        };
        let report = Driver::new(&flow, &mut Echo, None, &mut log)
            .run(&start)
            .expect("the flow runs");
        let Ended::Done { outcome } = report.ended else {
            panic!("the flow did not finish: {:?}", report.ended);
        };
        let bytes = DonePayload::from_log("exec-1", &outcome, &log.replay().unwrap()).encode();

        let payload = DonePayload::decode(&bytes).expect("the done bytes decode");
        assert_eq!(payload.execution, "exec-1");
        assert_eq!(payload.outcome, outcome);
        let want: Vec<DoneReply> = ["s1", "s2", "s3"]
            .iter()
            .map(|step| DoneReply {
                attempt: 1,
                response: format!("reply of {step}"),
                step: step.to_string(),
                verdict: Verdict::Finished,
            })
            .collect();
        assert_eq!(payload.replies, want);
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            done_payload("exec-1", &outcome, &log.replay().unwrap())
        );
    }

    /// Defeat run: a payload built from a capped copy would lose the tail, so the equality above would fail.
    #[test]
    fn defeat_run_a_capped_reply_is_not_the_whole_reply() {
        let long = "y".repeat(MAX_PERSISTED_STEP_RESPONSE_CHARS + 1);
        let capped =
            forge_flow_model::reduce::truncate_chars(&long, MAX_PERSISTED_STEP_RESPONSE_CHARS);
        assert_ne!(capped, long);
    }
}
