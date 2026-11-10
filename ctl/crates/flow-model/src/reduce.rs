//! The one pure transition function of a flow.
//!
//! [`reduce`] takes the flow, the state so far and one [`Event`], and returns
//! the new state with the [`Command`]s to perform. It reads no clock, draws no
//! randomness and does no I/O: everything it needs is in its arguments, the
//! time a step finished arrives inside the event. That is what lets a recorded
//! event log replay to the same state (see [`crate::event_log::fold`]).
//!
//! Every host calls this and none keeps its own transition logic. The doing
//! (spawning a vendor, running a command, waiting on a clock) is the host's:
//! it performs a command, appends the event that results, and reduces again.
//!
//! The rules it owns:
//!
//! * A `RunStep` for a prompt step is issued only after the budget check in
//!   [`issue`] passes. A spent budget issues `Halt` with `BudgetExhausted`.
//! * A step that concludes `Refused` ends its strategy and is never issued
//!   again, under `Retry` or any other strategy.
//! * Every command carries an [`AttemptKey`]: execution id, step id and an
//!   attempt number that only rises. Replay reissues under the same key.
//! * A reply for a key that is not in flight (a duplicate, or one that lost a
//!   race with a timer) changes nothing.
//! * A halted execution accepts no further events.

use crate::spend::{check_budget, Budget, Spend};
use crate::strategy::Strategy;
use crate::transitions::{evaluate_branches_on_outcome, ready_to_run, route_skipping};
use crate::types::{
    Flow, FlowExecutedStep, FlowExpect, FlowState, FlowStep, FlowVariable, HaltReason,
    StepConclusion, StepKind, StepOutcome, StepStatus,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

/// Ceiling on a single recorded step's persisted `response`/`parsed`, in
/// characters. Every step of every execution appends one, and a long flow
/// would otherwise grow without limit.
pub const MAX_PERSISTED_STEP_RESPONSE_CHARS: usize = 4000;

/// Truncate to `max` characters, counted in characters and not bytes so a
/// multi-byte character near the cut cannot panic the slice.
pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let kept: String = s.chars().take(max).collect();
    format!("{}...", kept)
}

/// Names one attempt at one step of one execution. It is the idempotency key
/// of the work: a port that sees a key twice adopts, it never starts twice.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AttemptKey {
    pub exec_id: String,
    pub step_id: String,
    /// Starts at 1 and rises with every issue of the step, across visits.
    pub attempt: u32,
}

/// How a port answered a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The step produced a reply. What it concludes is read from the reply.
    Finished,
    /// The step ran and failed.
    Failed,
    /// The step was declined on principle. Never reissued.
    Refused,
}

/// What happened. Appended to the log by the host, in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The execution begins. `strategies` overrides the strategy a step's
    /// shape would give it, which is how `Retry` is reached from Rust.
    Started {
        exec_id: String,
        #[serde(default)]
        budget: Option<Budget>,
        #[serde(default)]
        strategies: BTreeMap<String, Strategy>,
        #[serde(default)]
        now: u64,
    },
    /// A command was answered.
    StepFinished {
        key: AttemptKey,
        verdict: Verdict,
        reply: String,
        #[serde(default)]
        spend: Spend,
        #[serde(default)]
        node: Option<String>,
        #[serde(default)]
        now: u64,
    },
    /// A timer set by `SetTimer` fired.
    Timer {
        key: AttemptKey,
        #[serde(default)]
        now: u64,
    },
    /// A started child ended. Recorded only: nesting is a later feature.
    ChildFinished { key: AttemptKey, outcome: String },
    /// Human feedback arrived. Recorded only: steering is a later feature.
    Feedback { note: String },
    /// A judge outside the engine (the spin check) concluded the execution is
    /// stuck. The execution halts with `JudgedStalled` and issues nothing more.
    Judged { reason: String },
    /// A port started outside work for the in-flight command under `key` and
    /// has no answer yet. `handle` is the port's opaque name for that work.
    /// The step stays in flight and nothing is issued. A reissue after a
    /// restart carries the handle, and the port adopts the work.
    StepPending { key: AttemptKey, handle: String },
}

/// A handle recorded for an in-flight command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingStep {
    pub key: AttemptKey,
    pub handle: String,
}

/// Why [`reduce_checked`] refused an event, by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReduceError {
    /// `StepPending` named a step that has nothing in flight.
    PendingNotInFlight { step_id: String },
    /// `StepPending` named a step that is in flight under another attempt key.
    PendingKeyMismatch {
        given: AttemptKey,
        in_flight: Vec<AttemptKey>,
    },
}

impl std::fmt::Display for ReduceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReduceError::PendingNotInFlight { step_id } => {
                write!(f, "StepPending refused: step {step_id} is not in flight")
            }
            ReduceError::PendingKeyMismatch { given, .. } => write!(
                f,
                "StepPending refused: step {} is in flight, but not as attempt {}",
                given.step_id, given.attempt
            ),
        }
    }
}

impl std::error::Error for ReduceError {}

/// What the host is asked to do. Each one that can cost money, or that names
/// work, carries the attempt key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    RunStep {
        key: AttemptKey,
    },
    /// Stop the work under `key`. Issued when its timer wins the race.
    Kill {
        key: AttemptKey,
    },
    /// Start a nested flow. Defined for a stable log format; reduce never
    /// issues it yet.
    StartChild {
        key: AttemptKey,
        flow_id: String,
    },
    SetTimer {
        key: AttemptKey,
        minutes: u64,
    },
    Halt {
        reason: HaltReason,
    },
    Done {
        #[serde(default)]
        outcome: Option<String>,
    },
}

/// The state of one execution. `flow` is the projection `forge-core` stores;
/// the rest is what the engine needs to decide what comes next.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecState {
    pub exec_id: String,
    pub started: bool,
    pub flow: FlowState,
    pub budget: Option<Budget>,
    pub spend: Spend,
    pub strategies: BTreeMap<String, Strategy>,
    /// How many times each step has been issued. Only rises.
    pub issued: BTreeMap<String, u32>,
    /// Attempts used in the current visit of each step. Cleared when the visit
    /// is recorded.
    pub tries: BTreeMap<String, u32>,
    /// Issued commands with no reply yet, sorted by key.
    pub in_flight: Vec<AttemptKey>,
    pub halted: Option<HaltReason>,
    /// `Done` has been issued.
    pub closed: bool,
    /// Events recorded with no behaviour yet (`ChildFinished`, `Feedback`).
    pub recorded: Vec<Event>,
    /// Handles of in-flight commands whose port answered pending, sorted by
    /// key. An entry leaves when its command concludes.
    #[serde(default)]
    pub pending: Vec<PendingStep>,
}

impl Default for ExecState {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecState {
    /// The state before `Event::Started`.
    pub fn new() -> Self {
        ExecState {
            exec_id: String::new(),
            started: false,
            flow: FlowState {
                current_step: String::new(),
                variables: Default::default(),
                executed: Vec::new(),
                done: false,
                outcome: None,
            },
            budget: None,
            spend: Spend::default(),
            strategies: BTreeMap::new(),
            issued: BTreeMap::new(),
            tries: BTreeMap::new(),
            in_flight: Vec::new(),
            halted: None,
            closed: false,
            recorded: Vec::new(),
            pending: Vec::new(),
        }
    }

    /// The handle recorded for the in-flight command under `key`, if any.
    pub fn handle_of(&self, key: &AttemptKey) -> Option<&str> {
        self.pending
            .iter()
            .find(|p| &p.key == key)
            .map(|p| p.handle.as_str())
    }

    /// The state of an execution that a snapshot (`FlowState`) describes: its
    /// current step is in flight under the next attempt number. This is how a
    /// caller that keeps only the snapshot feeds a reply to [`reduce`].
    pub fn adopt(exec_id: &str, flow: FlowState) -> Self {
        let mut state = ExecState::new();
        state.exec_id = exec_id.to_string();
        state.started = true;
        if !flow.done && !flow.current_step.is_empty() {
            let step = flow.current_step.clone();
            let ran = flow.executed.iter().filter(|e| e.step_id == step).count() as u32;
            state.issued.insert(step.clone(), ran + 1);
            state.tries.insert(step.clone(), 1);
            state.in_flight.push(AttemptKey {
                exec_id: exec_id.to_string(),
                step_id: step,
                attempt: ran + 1,
            });
        } else {
            state.closed = flow.done;
        }
        state.flow = flow;
        state
    }

    /// The state as JSON with every object's keys sorted, so two equal states
    /// compare equal as text whatever order a hash map iterated in.
    pub fn canonical_json(&self) -> String {
        let value = serde_json::to_value(self).expect("ExecState serialises");
        canonical(&value).to_string()
    }
}

fn canonical(value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::new();
            for k in keys {
                out.insert(k.clone(), canonical(&map[k]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// Advance `state` by one `event`. Pure: the same arguments always give the
/// same result.
pub fn reduce(flow: &Flow, mut state: ExecState, event: Event) -> (ExecState, Vec<Command>) {
    let mut cmds = Vec::new();
    if state.halted.is_some() {
        return (state, cmds);
    }
    match event {
        Event::Started {
            exec_id,
            budget,
            strategies,
            now,
        } => {
            if state.started {
                return (state, cmds);
            }
            state.exec_id = exec_id;
            state.started = true;
            state.budget = budget;
            state.strategies = strategies;
            let first = start(flow, &mut state, now);
            cmds.extend(issue(flow, &mut state, &first));
        }
        Event::StepFinished {
            key,
            verdict,
            reply,
            spend,
            node,
            now,
        } if state.started => {
            cmds.extend(conclude(
                flow,
                &mut state,
                &key,
                How::Reply(verdict, reply),
                spend,
                node.as_deref(),
                now,
            ));
        }
        Event::Timer { key, now } if state.started => {
            cmds.extend(conclude(
                flow,
                &mut state,
                &key,
                How::TimedOut,
                Spend::default(),
                None,
                now,
            ));
        }
        event @ (Event::ChildFinished { .. } | Event::Feedback { .. }) if state.started => {
            state.recorded.push(event);
        }
        Event::Judged { reason } if state.started && !state.flow.done => {
            let reason = HaltReason::JudgedStalled { reason };
            state.halted = Some(reason.clone());
            cmds.push(Command::Halt { reason });
        }
        Event::StepPending { key, handle } if state.in_flight.contains(&key) => {
            state.pending.retain(|p| p.key != key);
            let at = state
                .pending
                .binary_search_by(|p| p.key.cmp(&key))
                .unwrap_or_else(|e| e);
            state.pending.insert(at, PendingStep { key, handle });
        }
        _ => {}
    }
    close(&mut state, &mut cmds);
    (state, cmds)
}

/// [`reduce`], except that a `StepPending` it would ignore is refused by name.
/// [`reduce`] stays total: it changes nothing for such an event. A host that
/// wants to know why asks here.
pub fn reduce_checked(
    flow: &Flow,
    state: ExecState,
    event: Event,
) -> Result<(ExecState, Vec<Command>), ReduceError> {
    if let Event::StepPending { key, .. } = &event {
        if !state.in_flight.contains(key) {
            let in_flight: Vec<AttemptKey> = state
                .in_flight
                .iter()
                .filter(|k| k.step_id == key.step_id)
                .cloned()
                .collect();
            return Err(if in_flight.is_empty() {
                ReduceError::PendingNotInFlight {
                    step_id: key.step_id.clone(),
                }
            } else {
                ReduceError::PendingKeyMismatch {
                    given: key.clone(),
                    in_flight,
                }
            });
        }
    }
    Ok(reduce(flow, state, event))
}

/// Emit `Done` once, when the flow is over and nothing is still in flight.
fn close(state: &mut ExecState, cmds: &mut Vec<Command>) {
    if state.flow.done && !state.closed && state.in_flight.is_empty() {
        state.closed = true;
        cmds.push(Command::Done {
            outcome: state.flow.outcome.clone(),
        });
    }
}

fn step_of<'a>(flow: &'a Flow, id: &str) -> Option<&'a FlowStep> {
    flow.steps.iter().find(|s| s.id == id)
}

fn strategy_of(flow: &Flow, state: &ExecState, step: &FlowStep) -> Strategy {
    state
        .strategies
        .get(&step.id)
        .copied()
        .unwrap_or_else(|| Strategy::derive(flow, step))
}

fn budget_open(state: &ExecState) -> bool {
    check_budget(state.budget.as_ref(), &state.spend).is_ok()
}

/// Land on the first step(s). Returns the step ids to issue.
fn start(flow: &Flow, state: &mut ExecState, now: u64) -> Vec<String> {
    let upstream = StepOutcome::success(serde_json::json!({}));
    if flow.is_scheduled() {
        let wave = ready_to_run(
            &mut state.flow,
            &flow.steps,
            &upstream,
            None,
            now,
            &HashSet::new(),
        );
        match wave.first() {
            Some(first) => state.flow.current_step = first.clone(),
            None => state.flow.done = true,
        }
        wave
    } else {
        let first = flow.steps.first().map(|s| s.id.clone());
        match route_skipping(&mut state.flow, &flow.steps, first, &upstream, None, now) {
            Some(next) => vec![next],
            None => {
                state.flow.done = true;
                Vec::new()
            }
        }
    }
}

/// Issue `RunStep` for each step id, in the order given. A prompt step is
/// issued only when the budget has headroom.
fn issue(flow: &Flow, state: &mut ExecState, ids: &[String]) -> Vec<Command> {
    let mut cmds = Vec::new();
    for id in ids {
        let Some(step) = step_of(flow, id) else {
            continue;
        };
        if step.kind() == StepKind::Prompt && !budget_open(state) {
            state.halted = Some(HaltReason::BudgetExhausted);
            cmds.push(Command::Halt {
                reason: HaltReason::BudgetExhausted,
            });
            break;
        }
        let attempt = {
            let n = state.issued.entry(id.clone()).or_insert(0);
            *n += 1;
            *n
        };
        *state.tries.entry(id.clone()).or_insert(0) += 1;
        let key = AttemptKey {
            exec_id: state.exec_id.clone(),
            step_id: id.clone(),
            attempt,
        };
        let at = state.in_flight.binary_search(&key).unwrap_or_else(|e| e);
        state.in_flight.insert(at, key.clone());
        cmds.push(Command::RunStep { key: key.clone() });
        if strategy_of(flow, state, step) == Strategy::WaitUntil {
            if let Some(minutes) = step.timeout_minutes {
                cmds.push(Command::SetTimer { key, minutes });
            }
        }
    }
    cmds
}

enum How {
    Reply(Verdict, String),
    TimedOut,
}

/// A command concluded, by a reply or by its timer: record the step and move on.
fn conclude(
    flow: &Flow,
    state: &mut ExecState,
    key: &AttemptKey,
    how: How,
    spend: Spend,
    node: Option<&str>,
    now: u64,
) -> Vec<Command> {
    let Some(at) = state.in_flight.iter().position(|k| k == key) else {
        return Vec::new();
    };
    state.in_flight.remove(at);
    state.pending.retain(|p| &p.key != key);
    state.spend = state.spend.plus(spend);
    let Some(step) = step_of(flow, &key.step_id) else {
        return Vec::new();
    };
    let mut cmds = Vec::new();

    // What came back, as the routing reads it.
    let (response, parsed, conclusion, usable) = match how {
        How::TimedOut => {
            cmds.push(Command::Kill { key: key.clone() });
            (String::new(), None, StepConclusion::TimedOut, false)
        }
        How::Reply(Verdict::Refused, reply) => (reply, None, StepConclusion::Refused, false),
        How::Reply(Verdict::Failed, reply) => (reply, None, StepConclusion::Failure, false),
        How::Reply(Verdict::Finished, reply) => match step.expect {
            FlowExpect::Json => match crate::json_reply::parse_json_reply(&reply) {
                Ok(found) => {
                    let conclusion = conclusion_of(step, Some(&found.value), &reply);
                    (reply, Some(found.value), conclusion, true)
                }
                // A reply that is not the JSON the step expects is a failed
                // step, not a crash of the engine.
                Err(_) => (reply, None, StepConclusion::Failure, false),
            },
            FlowExpect::Text => {
                let conclusion = conclusion_of(step, None, &reply);
                (reply, None, conclusion, true)
            }
        },
    };
    let outcome = outcome_of(step, parsed.as_ref(), &response, usable, &conclusion);

    // A retry reissues the step under the next attempt number and records
    // nothing: the visit is not over. `Refused` is a different conclusion from
    // `Failure`, which is the whole of the rule that a refusal is final.
    let tries = state.tries.get(&step.id).copied().unwrap_or(0);
    let concluded_failure = matches!(conclusion, StepConclusion::Failure);
    if strategy_of(flow, state, step).reissues(tries, concluded_failure) {
        cmds.extend(issue(flow, state, std::slice::from_ref(&step.id)));
        return cmds;
    }
    state.tries.remove(&step.id);

    let mut variables = Vec::new();
    if usable {
        if let Some(ref output_name) = step.output {
            let value = if let Some(ref json) = parsed {
                json.as_str().map(|s| s.to_string()).unwrap_or_else(|| {
                    serde_json::to_string(json).unwrap_or_else(|_| response.clone())
                })
            } else {
                response.clone()
            };
            state
                .flow
                .variables
                .insert(output_name.clone(), value.clone());
            variables.push(FlowVariable {
                name: output_name.clone(),
                value,
            });
        }
        // `{{steps.<id>.output}}`: kept whole for any step a prompt of this
        // flow reads, because the persisted reply below is truncated.
        if flow
            .steps
            .iter()
            .any(|s| crate::bindings::references(&s.prompt).is_ok_and(|ids| ids.contains(&step.id)))
        {
            state.flow.variables.insert(
                crate::bindings::output_key(&step.id),
                crate::bindings::output_of(step.kind(), parsed.as_ref(), &response),
            );
        }
    }

    // A step became current when the step before it finished, so that is its
    // start: `None` for the first step, whose start nothing observed.
    let started_at = state.flow.executed.last().and_then(|e| e.finished_at);
    state.flow.executed.push(FlowExecutedStep {
        step_id: step.id.clone(),
        response: truncate_chars(&response, MAX_PERSISTED_STEP_RESPONSE_CHARS),
        parsed: parsed
            .as_ref()
            .map(|v| truncate_chars(&v.to_string(), MAX_PERSISTED_STEP_RESPONSE_CHARS)),
        variables,
        status: StepStatus::Completed,
        conclusion: conclusion.clone(),
        started_at,
        finished_at: (now > 0).then_some(now),
        node: node.map(|n| n.to_string()),
    });

    // Route. A scheduled flow issues every ready step at once, a routed flow
    // follows `branches:`/`default:`.
    if flow.is_scheduled() {
        let flying: HashSet<String> = state.in_flight.iter().map(|k| k.step_id.clone()).collect();
        let wave = ready_to_run(&mut state.flow, &flow.steps, &outcome, node, now, &flying);
        if let Some(first) = wave.first() {
            state.flow.current_step = first.clone();
        } else if let Some(other) = state.in_flight.first() {
            state.flow.current_step = other.step_id.clone();
        } else {
            state.flow.done = true;
        }
        cmds.extend(issue(flow, state, &wave));
    } else {
        // `default` is the fallthrough for a routed step whose branches all
        // declined; a text step has no value to compare and so takes
        // `default`, then its first branch.
        let reads_outcome = parsed.is_some() || !usable;
        let next_id = if reads_outcome {
            evaluate_branches_on_outcome(&outcome, &step.branches)
                .or_else(|| step.default.as_ref().cloned())
        } else {
            step.default
                .as_ref()
                .cloned()
                .or_else(|| step.branches.first().map(|b| b.goto.clone()))
        };
        match route_skipping(&mut state.flow, &flow.steps, next_id, &outcome, node, now) {
            Some(next) => cmds.extend(issue(flow, state, &[next])),
            None => state.flow.done = true,
        }
    }
    cmds
}

/// What a usable reply concludes. A prompt step concludes on having answered,
/// a run or wait step on the verdict inside its reply.
fn conclusion_of(
    step: &FlowStep,
    parsed: Option<&serde_json::Value>,
    _reply: &str,
) -> StepConclusion {
    match (step.kind(), parsed) {
        (StepKind::Run | StepKind::Wait, Some(json)) => StepOutcome::run(json.clone()).conclusion,
        _ => StepConclusion::Success,
    }
}

/// The object routing reads. A prompt step's outcome *is* its parsed reply; a
/// text step gets `{text}`; a step that did not produce a usable reply gets
/// `{text}` with the conclusion it ended in.
fn outcome_of(
    step: &FlowStep,
    parsed: Option<&serde_json::Value>,
    response: &str,
    usable: bool,
    conclusion: &StepConclusion,
) -> StepOutcome {
    if !usable {
        return StepOutcome {
            value: serde_json::json!({ "text": response }),
            conclusion: conclusion.clone(),
        };
    }
    match (step.kind(), parsed) {
        (StepKind::Run | StepKind::Wait, Some(json)) => StepOutcome::run(json.clone()),
        (_, Some(json)) => StepOutcome::success(json.clone()),
        (_, None) => StepOutcome::text(response),
    }
}
