//! The one impure loop of a flow: pop the next issued step, perform it through
//! a port, append the event, reduce again (`control-flow-design.md`, section 2).
//!
//! All transition logic is [`forge_flow_model::reduce::reduce`]'s. This loop
//! decides nothing about routing, retry, budget or conclusion. It performs
//! what the reduced state says is in flight, and records what came back.
//!
//! * It takes three ports and no database.
//! * On start it replays the log. A finished step is not issued again. A step
//!   issued with no reply is issued again under its original attempt key.
//! * `Refused` ends the run and is never retried.
//! * `Aborted` ends the run with an error that names the step and records
//!   nothing for it.
//! * `Pending` is logged as `StepPending`. The driver then runs whatever else is
//!   in flight, and returns [`Ended::Waiting`] when every command left is
//!   pending. On a later call it replays the log, issues a pending command
//!   again under its original key with the recorded handle, and the port
//!   adopts the work. A pending step whose budget is spent halts before its
//!   port is called.
//! * A `WaitUntil` timer is not set here. The driver never fires a timer event.
//!
//! The order is effect first, append second. A crash between the two leaves a
//! step issued with no reply, and the next driver issues it again under the same
//! key. See [`crate::ports`] for which ports can adopt work under a key.

use crate::ports::{LogStore, PortCall, PortReply, PromptPort, RunPort};
use forge_flow_model::bindings;
use forge_flow_model::event_log::{fold, record, LogRecord};
use forge_flow_model::reduce::{AttemptKey, Event, ExecState, Verdict};
use forge_flow_model::spend::{check_budget, Budget, Spend};
use forge_flow_model::strategy::Strategy;
use forge_flow_model::types::{Flow, HaltReason, StepConclusion, StepKind};
use std::cell::RefCell;
use std::collections::BTreeMap;

/// What a fresh execution starts with. Ignored when the log already holds a
/// started execution: the log's own `Started` event wins.
#[derive(Debug, Clone, Default)]
pub struct Start {
    pub exec_id: String,
    pub budget: Option<Budget>,
    pub strategies: BTreeMap<String, Strategy>,
}

/// Why a run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Ended {
    /// The flow ran off its last step. `outcome` is the named way it ended, if
    /// it has one.
    Done { outcome: Option<String> },
    /// A step was refused, by its port or before it started. A conclusion.
    Refused { step: String, reason: String },
    /// The budget was spent, or a judge found the flow stuck.
    Halted(HaltReason),
    /// The host's step limit was reached. The flow is not over.
    StepLimit { max: u32 },
    /// Every command left in flight is pending on outside work. The flow is
    /// not over. The host calls the driver again when it chooses to.
    Waiting { pending: Vec<PendingWork> },
}

/// Outside work a port started and has not finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingWork {
    pub step: String,
    pub handle: String,
}

#[derive(Debug, Clone)]
pub struct RunReport {
    pub state: ExecState,
    pub ended: Ended,
}

/// A run that could not end in a conclusion.
#[derive(Debug, Clone, PartialEq)]
pub enum DriverError {
    /// The log could not be read or appended.
    Log(String),
    /// Nothing is in flight and the flow is not over.
    Stalled(String),
    /// A port could not attempt `step`, or could not take its reply. Nothing
    /// was recorded, so a later driver issues the step again.
    Aborted { step: String, reason: String },
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriverError::Log(why) => write!(f, "event log: {why}"),
            DriverError::Stalled(why) => write!(f, "flow stalled: {why}"),
            DriverError::Aborted { step, reason } => write!(f, "step {step} aborted: {reason}"),
        }
    }
}

impl std::error::Error for DriverError {}

pub struct Driver<'a> {
    flow: &'a Flow,
    prompt: &'a mut dyn PromptPort,
    run: Option<&'a mut dyn RunPort>,
    log: &'a mut dyn LogStore,
    max_steps: Option<u32>,
    /// The records appended so far, as the store holds them.
    records: Vec<LogRecord>,
    state: ExecState,
    /// Commands performed by this driver. A replayed step is not counted.
    performed: u32,
    /// Commands whose port answered `Pending` during this driver's life. They
    /// are not called again until a later driver replays the log.
    waiting: Vec<AttemptKey>,
}

/// The command the driver would perform next.
#[derive(Debug, Clone)]
pub struct Current {
    pub key: AttemptKey,
    pub kind: StepKind,
}

impl<'a> Driver<'a> {
    /// A host with no run executor passes `None`. A flow with a `run` or `wait`
    /// step is then refused by step name before anything is performed.
    pub fn new(
        flow: &'a Flow,
        prompt: &'a mut dyn PromptPort,
        run: Option<&'a mut dyn RunPort>,
        log: &'a mut dyn LogStore,
    ) -> Self {
        Driver {
            flow,
            prompt,
            run,
            log,
            max_steps: None,
            records: Vec::new(),
            state: ExecState::new(),
            performed: 0,
            waiting: Vec::new(),
        }
    }

    /// End the run with [`Ended::StepLimit`] once this driver has performed
    /// `max` commands. A host's runaway guard: the driver decides nothing else
    /// from it.
    pub fn with_max_steps(mut self, max: u32) -> Self {
        self.max_steps = Some(max);
        self
    }

    /// The state after the last event this driver appended.
    pub fn state(&self) -> &ExecState {
        &self.state
    }

    /// Drive the flow until it ends. Safe to call again over the same log.
    pub fn run(&mut self, start: &Start) -> Result<RunReport, DriverError> {
        let mut ended = self.begin(start)?;
        while ended.is_none() {
            ended = self.step()?;
        }
        Ok(RunReport {
            state: self.state.clone(),
            ended: ended.expect("the loop ends with a conclusion"),
        })
    }

    /// Replay the log, or take the store's snapshot, and start a new execution
    /// if there is neither. `Some` when the run is over before any step.
    ///
    /// `run` is `begin` and then `step` until it returns a conclusion. A host
    /// that runs several executions at once calls the two itself.
    pub fn begin(&mut self, start: &Start) -> Result<Option<Ended>, DriverError> {
        if self.run.is_none() {
            if let Some(step) = self
                .flow
                .steps
                .iter()
                .find(|s| s.kind() != StepKind::Prompt)
            {
                self.state = ExecState::new();
                return Ok(Some(Ended::Refused {
                    step: step.id.clone(),
                    reason: format!("step {} needs a run port, and this host has none", step.id),
                }));
            }
        }
        self.records = self.log.replay().map_err(DriverError::Log)?;
        self.state = fold(self.flow, &self.records);
        if !self.state.started && self.records.is_empty() {
            if let Some(seeded) = self.log.seed() {
                self.state = seeded;
            }
        }
        if !self.state.started {
            self.append(Event::Started {
                exec_id: start.exec_id.clone(),
                budget: start.budget,
                strategies: start.strategies.clone(),
                now: now_secs(),
            })?;
        }
        self.halt_pending_over_budget();
        self.log
            .observe(&mut self.state)
            .map_err(DriverError::Log)?;
        Ok(ended_of(&self.state))
    }

    /// A resume with spent budget halts before it calls a port for a pending
    /// step. The halt is derived from the replayed spend each time, like the
    /// halt a seeded row gets, so it needs no record of its own.
    fn halt_pending_over_budget(&mut self) {
        if self.state.halted.is_some() || self.state.pending.is_empty() {
            return;
        }
        if check_budget(self.state.budget.as_ref(), &self.state.spend).is_err() {
            self.state.halted = Some(HaltReason::BudgetExhausted);
        }
    }

    /// The command in flight that this driver would call a port for next. A
    /// command that answered pending in this driver's life is skipped.
    fn next_key(&self) -> Option<&AttemptKey> {
        self.state
            .in_flight
            .iter()
            .find(|k| !self.waiting.contains(k))
    }

    /// The command in flight, if the run is not over.
    pub fn current(&self) -> Option<Current> {
        if ended_of(&self.state).is_some() {
            return None;
        }
        let key = self.next_key()?.clone();
        let kind = self.flow.steps.iter().find(|s| s.id == key.step_id)?.kind();
        Some(Current { key, kind })
    }

    /// Perform the command in flight, record what came back, and report
    /// whether the run is over. This is the one place a step is advanced.
    pub fn step(&mut self) -> Result<Option<Ended>, DriverError> {
        if let Some(ended) = ended_of(&self.state) {
            return Ok(Some(ended));
        }
        if let Some(max) = self.max_steps {
            if self.performed >= max {
                return Ok(Some(Ended::StepLimit { max }));
            }
        }
        let Some(key) = self.next_key().cloned() else {
            if self.state.in_flight.is_empty() {
                return Err(DriverError::Stalled(
                    "no step is in flight and the flow is not over".to_string(),
                ));
            }
            return Ok(Some(self.waiting_report()));
        };
        let reply = self.perform(&key)?;
        let (verdict, text, spend, node) = match reply {
            PortReply::Finished { reply, spend, node } => (Verdict::Finished, reply, spend, node),
            PortReply::Failed { reason } => (Verdict::Failed, reason, Spend::default(), None),
            PortReply::Refused { reason } => (Verdict::Refused, reason, Spend::default(), None),
            PortReply::Pending { handle } => {
                self.performed += 1;
                // Append before anything else. A handle already on the log is
                // not appended again.
                if self.state.handle_of(&key) != Some(handle.as_str()) {
                    self.append(Event::StepPending {
                        key: key.clone(),
                        handle,
                    })?;
                    self.log
                        .observe(&mut self.state)
                        .map_err(DriverError::Log)?;
                }
                self.waiting.push(key);
                return Ok(if self.next_key().is_none() {
                    Some(self.waiting_report())
                } else {
                    None
                });
            }
            PortReply::Aborted { reason } => {
                return Err(DriverError::Aborted {
                    step: key.step_id,
                    reason,
                })
            }
        };
        self.performed += 1;
        self.log.refresh(&mut self.state);
        self.append(Event::StepFinished {
            key,
            verdict,
            reply: text,
            spend,
            node,
            now: now_secs(),
        })?;
        self.log
            .observe(&mut self.state)
            .map_err(DriverError::Log)?;
        if ended_of(&self.state).is_none() && self.last_was_prompt() {
            if let Some(reason) = self.prompt.judge(&self.state) {
                self.append(Event::Judged { reason })?;
                self.log
                    .observe(&mut self.state)
                    .map_err(DriverError::Log)?;
            }
        }
        Ok(ended_of(&self.state))
    }

    fn waiting_report(&self) -> Ended {
        Ended::Waiting {
            pending: self
                .state
                .pending
                .iter()
                .map(|p| PendingWork {
                    step: p.key.step_id.clone(),
                    handle: p.handle.clone(),
                })
                .collect(),
        }
    }

    /// Whether the step just recorded was a prompt step: a deterministic `run`
    /// step is never judged.
    fn last_was_prompt(&self) -> bool {
        self.state
            .flow
            .executed
            .last()
            .and_then(|e| self.flow.steps.iter().find(|s| s.id == e.step_id))
            .is_some_and(|s| s.kind() == StepKind::Prompt)
    }

    /// Reduce `event`, then make the records it produced durable.
    fn append(&mut self, event: Event) -> Result<(), DriverError> {
        let before = self.records.len();
        let state = std::mem::replace(&mut self.state, ExecState::new());
        self.state = record(self.flow, state, &mut self.records, event);
        self.log
            .append(&self.records[before..])
            .map_err(DriverError::Log)
    }

    /// Call the port for the command under `key`. The port may log a handle
    /// before it starts outside work ([`PortCall::log_sending`]): that append
    /// goes through the same store as every other event, and a failed append
    /// ends the run as a log error whatever the port answered.
    fn perform(&mut self, key: &AttemptKey) -> Result<PortReply, DriverError> {
        let flow = self.flow;
        let Some(step) = flow.steps.iter().find(|s| s.id == key.step_id) else {
            return Ok(PortReply::Refused {
                reason: format!("step {} is not in the flow", key.step_id),
            });
        };
        // defeat-anchor: reissue-handle
        let handle = self.state.handle_of(key).map(str::to_string);
        let prompt = match step.kind() {
            StepKind::Prompt => {
                let late = self.prompt.binds_late();
                match render(&step.prompt, &self.state, late) {
                    Ok(prompt) => prompt,
                    Err(why) => {
                        return Ok(PortReply::Refused {
                            reason: format!(
                                "step {}: its prompt could not be built: {why}",
                                step.id
                            ),
                        })
                    }
                }
            }
            StepKind::Run | StepKind::Wait => String::new(),
        };
        let sink = RefCell::new(Sending {
            flow,
            key,
            state: &mut self.state,
            records: &mut self.records,
            log: &mut *self.log,
            failed: None,
        });
        let reply = {
            let sending = |handle: &str| sink.borrow_mut().append(handle);
            let call = PortCall {
                key,
                step,
                handle: handle.as_deref(),
                prompt: &prompt,
                sending: Some(&sending),
            };
            match step.kind() {
                StepKind::Prompt => self.prompt.prompt(&call),
                StepKind::Run | StepKind::Wait => match self.run.as_mut() {
                    Some(port) => port.run(&call),
                    None => PortReply::Refused {
                        reason: format!(
                            "step {} needs a run port, and this host has none",
                            step.id
                        ),
                    },
                },
            }
        };
        match sink.into_inner().failed {
            Some(why) => Err(DriverError::Log(why)),
            None => Ok(reply),
        }
    }
}

/// The driver's half of [`PortCall::log_sending`]: appends a handle as the
/// command's `StepPending`, as [`Driver::step`] appends a pending answer.
struct Sending<'d> {
    flow: &'d Flow,
    key: &'d AttemptKey,
    state: &'d mut ExecState,
    records: &'d mut Vec<LogRecord>,
    log: &'d mut dyn LogStore,
    failed: Option<String>,
}

impl Sending<'_> {
    fn append(&mut self, handle: &str) -> Result<(), String> {
        if let Some(why) = &self.failed {
            return Err(why.clone());
        }
        if self.state.handle_of(self.key) == Some(handle) {
            return Ok(());
        }
        let before = self.records.len();
        let state = std::mem::replace(&mut *self.state, ExecState::new());
        *self.state = record(
            self.flow,
            state,
            self.records,
            Event::StepPending {
                key: self.key.clone(),
                handle: handle.to_string(),
            },
        );
        let durable = self
            .log
            .append(&self.records[before..])
            .and_then(|()| self.log.observe(self.state));
        if let Err(why) = &durable {
            self.failed = Some(why.clone());
        }
        durable
    }
}

/// The prompt with `${name}` variables replaced, then `{{steps.<id>.output}}`
/// bound.
fn render(prompt: &str, state: &ExecState, late: bool) -> Result<String, String> {
    let mut text = prompt.to_string();
    for (name, value) in &state.flow.variables {
        text = text.replace(&format!("${{{name}}}"), value);
    }
    if late {
        return Ok(text);
    }
    bindings::bind(&text, &state.flow.variables)
}

/// Whether the state is a conclusion. A refusal wins over everything: a
/// refused step ends the run even when the flow could route past it.
fn ended_of(state: &ExecState) -> Option<Ended> {
    if let Some(refused) = state
        .flow
        .executed
        .iter()
        .find(|e| e.conclusion == StepConclusion::Refused)
    {
        return Some(Ended::Refused {
            step: refused.step_id.clone(),
            reason: refused.response.clone(),
        });
    }
    if let Some(reason) = &state.halted {
        return Some(Ended::Halted(reason.clone()));
    }
    state.closed.then(|| Ended::Done {
        outcome: state.flow.outcome.clone(),
    })
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
