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
//! * A flow with a `run` or `wait` step is refused by step id before the log is read and before any model call. A
//!   product never runs a shell.
//! * A refusal by the model is a conclusion. It ends the flow as refused and the step is not retried.
//!
//! Flow versions, drafts and approval of a version stay with the product. The product's [`FlowSource`] returns the
//! approved flow for a task. The log is bound to that flow's digest, so a flow edited mid-run is refused, not folded.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use forge_flow::{Driver, DriverError, Ended, PortCall, PortReply, RunPort, Start};
use forge_flow_model::reduce::ExecState;
use forge_flow_model::spend::Budget;
use forge_flow_model::types::{Flow, StepKind};
use melt_inference::{parent_from_traceparent, InferenceClient};
use melt_worker::{current_trace, Handler, Outcome, Task};
use serde_json::json;

use crate::log_store::{AppOpLogStore, AppOps, LogRefusal};
use crate::prompt_port::{
    HeldBatches, InferencePromptPort, IntentStore, MemoryIntents, RequestBuilder,
};

/// The approved flow a task runs. An `Err` ends the task as terminal.
pub type FlowSource = dyn Fn(&Task) -> Result<Flow, String> + Send + Sync;

/// How long a parked task waits before the queue wakes it, unless the product sets another.
pub const DEFAULT_WAKE_AFTER: Duration = Duration::from_secs(30);

pub struct FlowHandler {
    ops: Arc<dyn AppOps>,
    client: Arc<InferenceClient>,
    flow: Arc<FlowSource>,
    requests: Arc<RequestBuilder>,
    wake_after: Duration,
    budget: Option<Budget>,
    held: HeldBatches,
    intents: Arc<dyn IntentStore>,
    /// One runtime for every task: the client's pooled connections stay on the runtime that made them.
    runtime: tokio::runtime::Runtime,
    last_state: Mutex<Option<ExecState>>,
    defeat_adopt: bool,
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
            held: Mutex::new(HashMap::new()),
            intents: Arc::new(MemoryIntents::default()),
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("a runtime for the model client"),
            last_state: Mutex::new(None),
            defeat_adopt: false,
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

    /// Where the port records an intent before it submits a batch. The default is in memory, which survives a new
    /// task and not a crash. A product that must never pay twice across a crash supplies a durable store.
    pub fn with_intents(mut self, intents: Arc<dyn IntentStore>) -> Self {
        self.intents = intents;
        self
    }

    /// Defeat runs only: the prompt port ignores the logged handle, so a reissued batch step submits again.
    pub fn defeat_adopt_for_test(mut self) -> Self {
        self.defeat_adopt = true;
        self
    }

    /// Defeat runs only: skip the refusal by step id, and give the driver a run port that refuses, so a prompt step
    /// before the run step still reaches the model.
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

    fn run(&self, task: &Task) -> Outcome {
        let flow = match (self.flow)(task) {
            Ok(flow) => flow,
            Err(why) => return Outcome::Terminal(format!("the flow could not be loaded: {why}")),
        };
        if !self.defeat_run_check {
            if let Some(why) = refuse_non_prompt(&flow) {
                return Outcome::Terminal(why);
            }
        }
        let traced = current_trace()
            .and_then(|trace| parent_from_traceparent(&trace.traceparent()))
            .map(|parent| self.client.with_parent(parent));
        let client: &InferenceClient = traced.as_ref().unwrap_or(&self.client);
        let mut port = InferencePromptPort::new(client, &*self.requests, &self.runtime, &self.held)
            .with_intents(&*self.intents);
        if self.defeat_adopt {
            port = port.without_adopt_for_test();
        }
        let mut log = AppOpLogStore::new(&*self.ops, task, &flow);
        let start = Start {
            exec_id: task.id.clone(),
            budget: self.budget,
            ..Start::default()
        };
        let mut refusing = NoRunPort;
        let run: Option<&mut dyn RunPort> = if self.defeat_run_check {
            Some(&mut refusing)
        } else {
            None
        };
        let result = Driver::new(&flow, &mut port, run, &mut log).run(&start);
        if let Ok(report) = &result {
            *self.last_state.lock().unwrap_or_else(|p| p.into_inner()) = Some(report.state.clone());
        }
        match result {
            Ok(report) => match report.ended {
                Ended::Done { outcome } => Outcome::Done(
                    json!({ "execution": task.id, "outcome": outcome })
                        .to_string()
                        .into_bytes(),
                ),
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
                Outcome::Retry(format!("step {step} aborted: {reason}"))
            }
        }
    }
}

impl Handler for FlowHandler {
    fn handle(&self, task: &Task) -> Outcome {
        self.run(task)
    }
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

/// A run port that declines every call. Only the run check's defeat run installs it.
struct NoRunPort;

impl RunPort for NoRunPort {
    fn run(&mut self, call: &PortCall<'_>) -> PortReply {
        PortReply::Refused {
            reason: format!("step {} needs a run port", call.step.id),
        }
    }
}
