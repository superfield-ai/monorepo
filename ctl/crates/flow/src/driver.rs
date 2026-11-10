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
//! * `Pending` ends the run with an error that names the step. Waiting on a
//!   handle is a later design step.
//! * A `WaitUntil` timer is not set here. The driver never fires a timer event.
//!
//! The order is effect first, append second. A crash between the two leaves a
//! step issued with no reply, and the next driver issues it again under the same
//! key. See [`crate::ports`] for which ports can adopt work under a key.

use crate::ports::{LogStore, PortCall, PortReply, PromptPort, RunPort};
use forge_flow_model::bindings;
use forge_flow_model::event_log::{fold, record, LogRecord};
use forge_flow_model::reduce::{AttemptKey, Event, ExecState, Verdict};
use forge_flow_model::spend::{Budget, Spend};
use forge_flow_model::strategy::Strategy;
use forge_flow_model::types::{Flow, HaltReason, StepConclusion, StepKind};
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
    /// The budget was spent.
    Halted(HaltReason),
}

#[derive(Debug, Clone)]
pub struct RunReport {
    pub state: ExecState,
    pub ended: Ended,
}

/// A run that could not end in a conclusion.
#[derive(Debug, Clone, PartialEq)]
pub enum DriverError {
    /// A port answered `Pending` for `step`. The log holds no finished event
    /// for it, so a later driver issues it again under the same key.
    Pending {
        step: String,
        handle: String,
        wake_after: Option<u64>,
    },
    /// The log could not be read or appended.
    Log(String),
    /// Nothing is in flight and the flow is not over.
    Stalled(String),
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriverError::Pending { step, handle, .. } => write!(
                f,
                "step {step} is pending on handle {handle}, and this driver does not wait"
            ),
            DriverError::Log(why) => write!(f, "event log: {why}"),
            DriverError::Stalled(why) => write!(f, "flow stalled: {why}"),
        }
    }
}

impl std::error::Error for DriverError {}

pub struct Driver<'a> {
    flow: &'a Flow,
    prompt: &'a mut dyn PromptPort,
    run: Option<&'a mut dyn RunPort>,
    log: &'a mut dyn LogStore,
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
        }
    }

    /// Drive the flow until it ends. Safe to call again over the same log.
    pub fn run(&mut self, start: &Start) -> Result<RunReport, DriverError> {
        if self.run.is_none() {
            if let Some(step) = self
                .flow
                .steps
                .iter()
                .find(|s| s.kind() != StepKind::Prompt)
            {
                return Ok(RunReport {
                    state: ExecState::new(),
                    ended: Ended::Refused {
                        step: step.id.clone(),
                        reason: format!(
                            "step {} needs a run port, and this host has none",
                            step.id
                        ),
                    },
                });
            }
        }
        let mut log = self.log.replay().map_err(DriverError::Log)?;
        let mut state = fold(self.flow, &log);
        if !state.started {
            state = self.append(
                &mut log,
                state,
                Event::Started {
                    exec_id: start.exec_id.clone(),
                    budget: start.budget,
                    strategies: start.strategies.clone(),
                    now: now_secs(),
                },
            )?;
        }
        loop {
            if let Some(ended) = ended_of(&state) {
                return Ok(RunReport { state, ended });
            }
            let Some(key) = state.in_flight.first().cloned() else {
                return Err(DriverError::Stalled(
                    "no step is in flight and the flow is not over".to_string(),
                ));
            };
            let reply = self.perform(&state, &key);
            let (verdict, text, spend, node) = match reply {
                PortReply::Finished { reply, spend, node } => {
                    (Verdict::Finished, reply, spend, node)
                }
                PortReply::Failed { reason } => (Verdict::Failed, reason, Spend::default(), None),
                PortReply::Refused { reason } => (Verdict::Refused, reason, Spend::default(), None),
                PortReply::Pending { handle, wake_after } => {
                    return Err(DriverError::Pending {
                        step: key.step_id,
                        handle,
                        wake_after,
                    })
                }
            };
            state = self.append(
                &mut log,
                state,
                Event::StepFinished {
                    key,
                    verdict,
                    reply: text,
                    spend,
                    node,
                    now: now_secs(),
                },
            )?;
        }
    }

    /// Reduce `event`, then make the records it produced durable.
    fn append(
        &mut self,
        log: &mut Vec<LogRecord>,
        state: ExecState,
        event: Event,
    ) -> Result<ExecState, DriverError> {
        let before = log.len();
        let state = record(self.flow, state, log, event);
        self.log.append(&log[before..]).map_err(DriverError::Log)?;
        Ok(state)
    }

    fn perform(&mut self, state: &ExecState, key: &AttemptKey) -> PortReply {
        let Some(step) = self.flow.steps.iter().find(|s| s.id == key.step_id) else {
            return PortReply::Refused {
                reason: format!("step {} is not in the flow", key.step_id),
            };
        };
        match step.kind() {
            StepKind::Prompt => {
                let prompt = match render(&step.prompt, state) {
                    Ok(prompt) => prompt,
                    Err(why) => {
                        return PortReply::Refused {
                            reason: format!(
                                "step {}: its prompt could not be built: {why}",
                                step.id
                            ),
                        }
                    }
                };
                self.prompt.prompt(&PortCall {
                    key,
                    step,
                    prompt: &prompt,
                })
            }
            StepKind::Run | StepKind::Wait => match self.run.as_mut() {
                Some(port) => port.run(&PortCall {
                    key,
                    step,
                    prompt: "",
                }),
                None => PortReply::Refused {
                    reason: format!("step {} needs a run port, and this host has none", step.id),
                },
            },
        }
    }
}

/// The prompt with `${name}` variables replaced, then `{{steps.<id>.output}}`
/// bound.
fn render(prompt: &str, state: &ExecState) -> Result<String, String> {
    let mut text = prompt.to_string();
    for (name, value) in &state.flow.variables {
        text = text.replace(&format!("${{{name}}}"), value);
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
