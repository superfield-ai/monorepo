//! The closed set of strategies. Each is Rust here, never a flow-file key: a
//! new one is a plan feature (R2).
//!
//! A strategy decides how a step is issued and what its conclusion does:
//!
//! * `Once`: issued once per visit. Whatever concludes it is the conclusion.
//! * `Retry { max_attempts }`: a step that concludes `Failure` is issued again
//!   under the next attempt number until `max_attempts` have been used. A
//!   `Refused` step is never issued again.
//! * `FanOut`: the step belongs to a scheduled wave. Every ready step of a
//!   scheduled flow is issued at once, sorted by step id.
//! * `WaitUntil`: the step's command is issued with a timer. A `Timer` event
//!   before the reply concludes it `TimedOut`.
//!
//! No flow-file key selects a strategy yet. [`Strategy::derive`] reads it off
//! existing fields, and a caller may override it from Rust through
//! `Event::Started`.

use crate::types::{Flow, FlowStep, StepKind};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "strategy", rename_all = "snake_case")]
pub enum Strategy {
    Once,
    Retry { max_attempts: u32 },
    FanOut,
    WaitUntil,
}

impl Strategy {
    /// The strategy a step's shape implies: `needs:` gives `FanOut`, a `wait:`
    /// step with a `timeout-minutes` gives `WaitUntil`, all else `Once`.
    pub fn derive(flow: &Flow, step: &FlowStep) -> Strategy {
        if step.kind() == StepKind::Wait && step.timeout_minutes.is_some() {
            Strategy::WaitUntil
        } else if flow.is_scheduled() {
            Strategy::FanOut
        } else {
            Strategy::Once
        }
    }

    /// Whether this strategy issues the step again after `attempts` attempts
    /// in this visit, when the step concluded as it did.
    pub fn reissues(&self, attempts: u32, concluded_failure: bool) -> bool {
        match self {
            Strategy::Retry { max_attempts } => concluded_failure && attempts < *max_attempts,
            _ => false,
        }
    }
}
