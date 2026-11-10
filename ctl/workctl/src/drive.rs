//! The one place a workctl execution advances.
//!
//! `workctl flow auto`, `work`, `loop`, `loop --parallel` and `run` all call
//! [`drive`] or, for the parallel batch, [`with_driver`]. Both build the same
//! `forge_flow::Driver` over three ports and hold no transition logic of their
//! own (`ctl/docs/technical/control-flow-design.md`, section 3 and step 8):
//!
//! * [`AgentPort`] is the `PromptPort`: the vendor policy walk, feature and
//!   target placeholders, step output binding, carry-forward, the json verdict
//!   re-ask, secret redaction, the reply store and the sandbox import.
//! * [`ToolPort`] is the `RunPort`: a `run:` or `wait:` step through `tool_step`.
//! * [`RowLog`] is the `LogStore`: the execution's `flow_executions` row.
//!
//! # Executions recorded before the driver
//!
//! The row stays the record of an execution. It is not copied into an event
//! log, so an execution that was in flight when this build started is not
//! migrated and does not finish on a second loop. [`RowLog::seed`] hands the
//! driver the state the row describes (`ExecState::adopt`, the call the
//! `flow_advance` parity tests use), with the current step in flight under the
//! next attempt number. The driver appends no `Started` event for it. Every
//! step is then advanced by the driver and written back to the same row, so the
//! step in flight is neither stranded nor advanced twice. The reasons are in
//! `ctl/docs/technical/store-formats.md`, decision 6.
//!
//! # The attempt key
//!
//! The vendor CLI port and the run executor port do not honour the attempt key.
//! A SIGKILL between a vendor call and the row save leaves the step in flight,
//! and the next run issues it again. The vendor policy walk recovers a reply it
//! already recorded for the step, and `tool_step` reuses a run outcome it
//! already recorded. Nothing more is claimed here.

use crate::flow_engine::{self, RunConfig, RunError};
use crate::vendor_policy::{self, ResolvedPolicy, StepCall};
use crate::{
    bind_step_outputs, capture_after_step, continue_before_step, interpolate_feature, pin_before_step,
    redact_secrets, reply_store, round_outcome, tool_step, PromptContext, StepCapture,
};
use forge_core::{Database, Feature, FlowExpect, HaltReason, Spend, StepKind};
use forge_flow::reduce::ExecState;
use forge_flow::spend::check_budget;
use forge_flow::{
    Driver, DriverError, Ended, LogStore, PortCall, PortReply, PromptPort, RunPort, Start,
};
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::time::Duration;

/// How a loop talks to the person at the terminal. The wording of every line is
/// the one the loop had before it moved onto the driver.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    /// `flow auto` and the executions it nests.
    Plain,
    /// `workctl work`: a feature is bound.
    Feature,
    /// One item of the parallel batch.
    Batch,
}

/// Why a run ended without a conclusion.
#[derive(Debug)]
pub enum Failure {
    /// An error ready to report as it is, including a prompt that could not be
    /// built.
    Error(RunError),
    /// The record did not reach the store. `raw` is the store's own error.
    NotSaved { raw: String, message: String, code: i32 },
    /// A `run:` or `wait:` step failed to run.
    Tool(String),
    /// Every vendor of the policy is out.
    Exhausted { message: String, spec: String },
    /// The vendor call broke for a reason that is not a vendor outage.
    Engineering { message: String, spec: String },
    /// The agent's sandboxed work did not come back to the checkout.
    Import(String),
    /// The reply is not what the step expects, so the flow cannot advance on it.
    NoAdvance { error: String, hint: &'static str },
}

impl Failure {
    /// The error `flow auto` reports for this failure.
    pub fn into_run_error(self, db: &Database, db_path: &Path, exec_id: &str) -> RunError {
        match self {
            Failure::Error(e) => e,
            Failure::NotSaved { message, code, .. } => RunError::NotSaved { message, code },
            Failure::Tool(e) | Failure::Import(e) => RunError::Other(e),
            Failure::Exhausted { message, spec } => RunError::Other(format!(
                "[{}] {} Resume with `workctl flow auto {} --vendor {}`",
                exec_id, message, exec_id, spec
            )),
            Failure::Engineering { message, spec } => RunError::Other(format!(
                "[{}] vendor error: {} (fix the vendor and resume with `workctl flow auto {} --vendor {}`)",
                exec_id, message, exec_id, spec
            )),
            Failure::NoAdvance { error, hint, .. } => match db.save(db_path) {
                Err(save) => RunError::NotSaved {
                    message: format!(
                        "[{}] could not advance: {} — and the spend it cost did not reach {}: {}",
                        exec_id,
                        error,
                        db_path.display(),
                        save
                    ),
                    code: db.last_save_outcome().failure_exit_code(),
                },
                Ok(()) => RunError::CouldNotAdvance(format!(
                    "[{}] could not advance: {}. {}",
                    exec_id, error, hint
                )),
            },
        }
    }
}

const PROMPT_HINT: &str = "The vendor's reply may not match what the step expects (e.g. non-JSON for an `expect: json` step). Inspect it with --verbose.";

/// What one `drive` call is asked to do.
pub struct Job<'a> {
    pub db_path: &'a Path,
    pub cfg: &'a RunConfig,
    pub exec_id: &'a str,
    /// Whose budget and spend this run is charged against: `exec_id` for a
    /// root, the root's id for an execution a prompt nested.
    pub root_exec_id: &'a str,
    pub depth: u32,
    pub feature: Option<&'a Feature>,
    pub style: Style,
    /// Save the plan store after every recorded change. The batch saves once
    /// per round instead.
    pub save: bool,
    /// Set when a feature-bound reply held no JSON object even after the
    /// follow-up.
    pub unanswered: Option<&'a Cell<bool>>,
}

/// How a driven execution ended.
pub enum Driven {
    Over(Ended),
    Failed(Failure),
}

/// What the three ports share for the duration of one run.
#[derive(Clone, Copy)]
struct Shared<'a, 'b> {
    db: &'a RefCell<&'b mut Database>,
    job: &'a Job<'a>,
    failure: &'a RefCell<Option<Failure>>,
    calls: &'a Cell<u32>,
}

impl Shared<'_, '_> {
    fn fail(&self, failure: Failure) -> PortReply {
        let reason = format!("{failure:?}");
        self.failure.replace(Some(failure));
        PortReply::Aborted { reason }
    }
}

// --- LogStore ---

/// The execution's `flow_executions` row as the driver's log. See the module
/// documentation for why it is a snapshot and not an event log.
pub struct RowLog<'a, 'b> {
    s: Shared<'a, 'b>,
    last_spend: Spend,
}

impl LogStore for RowLog<'_, '_> {
    fn replay(&mut self) -> Result<Vec<forge_flow::event_log::LogRecord>, String> {
        Ok(Vec::new())
    }

    fn append(&mut self, _records: &[forge_flow::event_log::LogRecord]) -> Result<(), String> {
        Ok(())
    }

    fn seed(&mut self) -> Option<ExecState> {
        let db = self.s.db.borrow();
        let exec = db.flow_executions.get(self.s.job.exec_id)?;
        let mut state = ExecState::adopt(self.s.job.exec_id, exec.state.clone());
        let wallet = db.flow_executions.get(self.s.job.root_exec_id).unwrap_or(exec);
        state.budget = wallet.budget;
        state.spend = wallet.spend;
        self.last_spend = wallet.spend;
        state.halted = exec.halted.clone();
        // A resumed execution already over its budget halts before it pays for
        // another step, whatever step it stands at.
        if state.halted.is_none()
            && !state.flow.done
            && check_budget(state.budget.as_ref(), &state.spend).is_err()
        {
            state.halted = Some(HaltReason::BudgetExhausted);
        }
        Some(state)
    }

    fn refresh(&mut self, state: &mut ExecState) {
        if let Some(wallet) = self.s.db.borrow().flow_executions.get(self.s.job.root_exec_id) {
            state.spend = wallet.spend;
            self.last_spend = wallet.spend;
        }
    }

    fn observe(&mut self, state: &mut ExecState) -> Result<(), String> {
        let job = self.s.job;
        let mut guard = self.s.db.borrow_mut();
        let db: &mut Database = &mut guard;
        let mut changed = false;
        let delta = Spend {
            tokens: state.spend.tokens.saturating_sub(self.last_spend.tokens),
            usd: (state.spend.usd - self.last_spend.usd).max(0.0),
        };
        if delta.tokens > 0 || delta.usd > 0.0 {
            db.flow_record_spend(job.root_exec_id, delta);
            changed = true;
        }
        if let Some(wallet) = db.flow_executions.get(job.root_exec_id) {
            state.spend = wallet.spend;
            self.last_spend = wallet.spend;
        }
        let Some(exec) = db.flow_executions.get_mut(job.exec_id) else {
            return Ok(());
        };
        let step_recorded = exec.state.executed.len() != state.flow.executed.len();
        #[cfg(test)]
        count_recorded(job, state.flow.executed.len().saturating_sub(exec.state.executed.len()));
        if exec.state != state.flow {
            exec.state = state.flow.clone();
            changed = true;
        }
        let newly_halted = exec.halted != state.halted;
        if newly_halted {
            exec.halted = state.halted.clone();
            changed = true;
        }
        if !(changed && job.save) {
            return Ok(());
        }
        let Err(raw) = db.save(job.db_path) else {
            return Ok(());
        };
        let path = job.db_path.display();
        let message = match (&state.halted, step_recorded) {
            (Some(HaltReason::BudgetExhausted), _) if newly_halted => format!(
                "[{}] halted on budget, but the halt did not reach {}: {}. Until it does, resuming this execution will spend past its budget.",
                job.exec_id, path, raw
            ),
            (Some(HaltReason::JudgedStalled { .. }), false) => format!(
                "[{}] halted by the spin-check, but the halt did not reach {}: {}. Until it does, the next run resumes an execution already judged stuck.",
                job.exec_id, path, raw
            ),
            _ => {
                let warning = if state.flow.executed.last().is_some_and(|e| {
                    db.flow_executions
                        .get(job.exec_id)
                        .and_then(|x| db.flow_get(&x.flow_id))
                        .and_then(|f| f.steps.iter().find(|s| s.id == e.step_id))
                        .is_some_and(|s| s.kind() != StepKind::Prompt)
                }) {
                    "Its outcome is recorded, so re-running this execution reuses it rather than running the commands a second time."
                } else {
                    "Re-running this execution would repeat the step and pay for it twice."
                };
                format!(
                    "[{}] step {} ran, but its result did not reach {}: {}. {}",
                    job.exec_id,
                    self.s.calls.get(),
                    path,
                    raw,
                    warning
                )
            }
        };
        let code = db.last_save_outcome().failure_exit_code();
        self.s.failure.replace(Some(Failure::NotSaved {
            raw,
            message: message.clone(),
            code,
        }));
        Err(message)
    }
}

/// Test hook: how many steps each execution was recorded through this driver.
/// `one_driver.rs` compares it with the steps the execution holds, so a loop
/// that advances an execution anywhere else is caught.
#[cfg(test)]
static COUNTED: std::sync::Mutex<Vec<(String, usize)>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn count_recorded(job: &Job<'_>, steps: usize) {
    if steps == 0 {
        return;
    }
    let key = format!("{}#{}", job.db_path.display(), job.exec_id);
    let mut counted = COUNTED.lock().unwrap();
    match counted.iter_mut().find(|(k, _)| *k == key) {
        Some((_, n)) => *n += steps,
        None => counted.push((key, steps)),
    }
}

/// The steps the driver recorded for `exec_id` of the store at `db_path`.
#[cfg(test)]
pub fn counted(db_path: &Path, exec_id: &str) -> usize {
    let key = format!("{}#{}", db_path.display(), exec_id);
    COUNTED.lock().unwrap().iter().find(|(k, _)| *k == key).map_or(0, |(_, n)| *n)
}

// --- RunPort ---

/// A `run:` or `wait:` step through `tool_step`.
pub struct ToolPort<'a, 'b> {
    s: Shared<'a, 'b>,
}

impl RunPort for ToolPort<'_, '_> {
    fn run(&mut self, call: &PortCall<'_>) -> PortReply {
        let job = self.s.job;
        self.s.calls.set(self.s.calls.get() + 1);
        let db = self.s.db.borrow();
        let visit = db
            .flow_executions
            .get(job.exec_id)
            .map(|e| e.state.executed.len() as u32 + 1)
            .unwrap_or(self.s.calls.get());
        let ctx = tool_step::ToolCtx {
            exec_id: job.exec_id,
            visit,
            cwd: job.cfg.cwd.as_deref(),
            feature: job.feature,
            verbose: job.cfg.verbose,
            poll: tool_step::WAIT_POLL,
            stop: &|| forge_agent::current_runtime_cancel().is_some_and(|c| c.is_requested()),
            allow_unconfined: job.cfg.allow_unconfined,
        };
        match tool_step::execute(&db, job.db_path, call.step, &ctx) {
            Ok(reply) => {
                drop(db);
                self.s.checked(call.step, reply, Spend::default(), "A `run:` or `wait:` step's reply is its outcome object, so a step written `expect: text` cannot take one.")
            }
            Err(e) => {
                drop(db);
                self.s.fail(Failure::Tool(e))
            }
        }
    }
}

impl Shared<'_, '_> {
    /// The reply, once the step can take it. A reply that is not the JSON an
    /// `expect: json` step needs is refused before anything is recorded, as
    /// `flow_advance` refuses it: the spend it cost is still charged.
    fn checked(&self, step: &forge_core::FlowStep, reply: String, spend: Spend, hint: &'static str) -> PortReply {
        if matches!(step.expect, FlowExpect::Json) {
            if let Err(error) = forge_flow::json_reply::parse_json_reply(&reply) {
                if spend.tokens > 0 || spend.usd > 0.0 {
                    self.db.borrow_mut().flow_record_spend(self.job.root_exec_id, spend);
                }
                if forge_flow::json_reply::holds_no_json_object(&reply) && self.job.feature.is_some() {
                    if let Some(flag) = self.job.unanswered {
                        flag.set(true);
                    }
                }
                return self.fail(Failure::NoAdvance { error, hint });
            }
        }
        PortReply::Finished { reply, spend, node: None }
    }
}

// --- PromptPort ---

/// What the batch host and the prompt port pass between them. The port builds a
/// request, the host runs the model calls of a round at the same time, and the
/// port finishes each reply on its own turn.
#[derive(Default)]
pub struct BatchSlot {
    pub phase: Phase,
    prepared: Option<Prepared>,
    call: Option<StepCall>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    /// Build the request and call the vendor.
    #[default]
    Direct,
    /// Build the request and stop: the step is left unperformed and the host
    /// calls the vendor.
    Collect,
    /// Finish the reply the host fetched.
    Apply,
}

impl BatchSlot {
    /// What the host sends to a thread: the vendor call without the database.
    pub fn job(&self) -> Option<InvokeJob> {
        self.prepared.as_ref().map(|p| p.invoke.clone())
    }

    pub fn set_call(&mut self, call: StepCall) {
        self.call = Some(call);
        self.phase = Phase::Apply;
    }

    pub fn has_request(&self) -> bool {
        self.prepared.is_some()
    }
}

/// The part of a prompt step that needs no database.
#[derive(Clone)]
pub struct InvokeJob {
    pub resolved: ResolvedPolicy,
    pub opts: forge_agent::InvokeOptions,
    pub request: forge_agent::policy::FailoverRequest,
}

struct Prepared {
    invoke: InvokeJob,
    step: forge_core::FlowStep,
    flow_id: String,
    spec: String,
    read_only: bool,
    context: Option<(std::path::PathBuf, contextctl::workctl::Pinned, Option<contextctl::workctl::Continuation>)>,
}

pub struct AgentPort<'a, 'b> {
    s: Shared<'a, 'b>,
    slot: Option<&'a RefCell<BatchSlot>>,
}

impl PromptPort for AgentPort<'_, '_> {
    fn binds_late(&self) -> bool {
        true
    }

    fn judge(&mut self, _state: &ExecState) -> Option<String> {
        let db = self.s.db.borrow();
        flow_engine::spin_verdict(&db, self.s.job.exec_id, self.s.job.cfg)
    }

    fn prompt(&mut self, call: &PortCall<'_>) -> PortReply {
        let phase = self.slot.map_or(Phase::Direct, |s| s.borrow().phase);
        if phase == Phase::Apply {
            let (prepared, vendor_call) = {
                let mut slot = self.slot.expect("apply has a slot").borrow_mut();
                (slot.prepared.take(), slot.call.take())
            };
            let (Some(prepared), Some(vendor_call)) = (prepared, vendor_call) else {
                return self.s.fail(Failure::Error(RunError::Other(
                    "the batch asked to finish a step it never prepared".to_string(),
                )));
            };
            return self.finish(prepared, vendor_call, true);
        }
        self.s.calls.set(self.s.calls.get() + 1);
        let prepared = match self.prepare(call) {
            Ok(p) => p,
            Err(failure) => return self.s.fail(failure),
        };
        if phase == Phase::Collect {
            self.slot.expect("collect has a slot").borrow_mut().prepared = Some(prepared);
            return PortReply::Pending {
                handle: "batch".to_string(),
            };
        }
        let vendor_call = vendor_policy::invoke_step(
            self.s.job.db_path,
            &prepared.invoke.resolved,
            &prepared.invoke.opts,
            &prepared.invoke.request,
        );
        self.finish(prepared, vendor_call, false)
    }
}

impl AgentPort<'_, '_> {
    /// Everything up to the vendor call.
    fn prepare(&self, call: &PortCall<'_>) -> Result<Prepared, Failure> {
        let job = self.s.job;
        let cfg = job.cfg;
        let exec_id = job.exec_id;
        let step = call.step;
        let other = |m: String| Failure::Error(RunError::Other(m));
        let mut guard = self.s.db.borrow_mut();
        let db: &mut Database = &mut guard;
        let visit = db
            .flow_executions
            .get(exec_id)
            .map(|e| e.state.executed.len() as u32 + 1)
            .unwrap_or(self.s.calls.get());
        let flow_id = db.flow_executions.get(exec_id).map(|e| e.flow_id.clone()).unwrap_or_default();
        let spec = vendor_policy::effective_spec(db, &flow_id, &cfg.vendor_id);
        // A flow that declares `worktree: read-only`: each of its vendors runs
        // under the read-only wrapper prepared for it, never under the author's
        // writable one, and never unconfined. A feature's own flow is covered by
        // the sandboxes its loop prepared.
        let read_only = job.feature.is_none() && crate::read_only_flow::flow_is_read_only(db, &flow_id);
        let sandboxes = if read_only {
            Some(crate::read_only_flow::read_only_view(cfg.sandbox.as_ref()))
        } else {
            cfg.sandbox.clone()
        };
        let resolved = vendor_policy::resolve_policy(db, &spec)
            .map_err(|e| other(format!("{} (flow {})", e, flow_id)))?
            .with_sandboxes(sandboxes);
        if read_only {
            let cwd = cfg.cwd.as_deref().ok_or_else(|| other(format!(
                "[{}] step {}: flow {} is read-only and needs the feature worktree; run it with `workctl work`", exec_id, step.id, flow_id
            )))?;
            for vendor in resolved.policy.vendor_ids() {
                let wrapper = vendor_policy::sandbox_of(resolved.sandboxes.as_ref(), vendor).map_err(|_| other(format!(
                    "[{}] step {}: flow {} is read-only, and vendor {} has no read-only sandbox prepared for this run. A read-only flow never runs under a writable or missing sandbox.", exec_id, step.id, flow_id, vendor
                )))?;
                if !wrapper.as_deref().is_some_and(|argv| crate::mounts_worktree_read_only(argv, cwd)) {
                    return Err(other(format!(
                        "[{}] step {}: flow {} is read-only, but vendor {}'s sandbox does not mount the worktree read-only. Refusing to run the flow.", exec_id, step.id, flow_id, vendor
                    )));
                }
            }
            crate::begin_read_only_run(cwd).map_err(|e| other(format!("[{}] step {}: {}", exec_id, step.id, e)))?;
        }
        // Pinned before the agent runs. A pin or a continuation that cannot be
        // taken refuses the step, so the agent never runs on context it was not
        // shown.
        let context = match &cfg.context {
            Some(settings) => {
                let root = match &cfg.cwd {
                    Some(cwd) => cwd.clone(),
                    None => std::env::current_dir().map_err(|e| other(format!("[{}] step {}: no workspace to pin: {}", exec_id, step.id, e)))?,
                };
                let pinned = pin_before_step(settings, &root, &step.id).map_err(|e| other(format!(
                    "[{}] step {}: its context could not be pinned, so the step was not run: {}", exec_id, step.id, e
                )))?;
                let continuation = continue_before_step(settings, &root).map_err(|e| other(format!(
                    "[{}] step {}: its continuation could not be composed, so the step was not run: {}", exec_id, step.id, e
                )))?;
                Some((root, pinned, continuation))
            }
            None => None,
        };
        // The prompt arrives with its variables replaced and its step outputs
        // unbound. Outputs are bound last, so a log or a verdict holding `{{` or
        // `@skill:` reaches the agent as text.
        let prompt = flow_engine::resolve_flow_references_at_depth(db, job.db_path, call.prompt, job.root_exec_id, cfg, job.depth)
            .map_err(Failure::Error)?;
        let prompt = match job.feature {
            Some(feature) => {
                let ctx = PromptContext::new(db, job.db_path, feature);
                interpolate_feature(&prompt, Some(&ctx)).map_err(other)?
            }
            None => flow_engine::interpolate_target(&prompt, cfg.target.as_ref()).map_err(Failure::Error)?,
        };
        let prompt = bind_step_outputs(db, exec_id, &prompt).map_err(other)?;
        let prompt = match job.feature {
            Some(feature) => round_outcome::with_carry_forward(db, job.db_path, exec_id, feature, prompt),
            None => prompt,
        };
        // Handed in front of the prompt, redacted like a reply.
        let prompt = match context.as_ref().and_then(|(_, _, continuation)| continuation.as_ref()) {
            Some(continuation) => {
                for limit in &continuation.limits {
                    println!("[{}] context limit: {}", exec_id, limit);
                }
                if continuation.text.is_empty() {
                    prompt
                } else {
                    format!("{}\n\n{}", redact_secrets(&continuation.text, &db.sandbox.env), prompt)
                }
            }
            None => prompt,
        };
        let n = self.s.calls.get();
        match job.style {
            Style::Plain if cfg.verbose => println!("\n=== [{}] step {}: {} ===\n--- prompt ---\n{}\n", exec_id, n, step.id, prompt),
            Style::Plain => println!("\n=== [{}] step {}: {} ===", exec_id, n, step.id),
            Style::Feature => {
                println!("\n=== step {}: {} ===", n, step.id);
                if cfg.verbose {
                    println!("--- prompt ---\n{}\n", prompt);
                }
            }
            Style::Batch => {
                if cfg.verbose {
                    println!("[batch] --- prompt for {} ---\n{}\n", job.feature.map_or("", |f| f.id.as_str()), prompt);
                }
            }
        }
        Ok(Prepared {
            invoke: InvokeJob {
                resolved,
                // The policy carries the per-vendor sandboxes, so the step's own
                // options leave the sandbox unset.
                opts: forge_agent::InvokeOptions {
                    timeout: Duration::from_secs(cfg.timeout),
                    cwd: cfg.cwd.clone(),
                    sandbox: None,
                },
                request: forge_agent::policy::FailoverRequest {
                    exec_id: exec_id.to_string(),
                    step_id: step.id.clone(),
                    step_number: visit,
                    prompt,
                    required_capabilities: vendor_policy::required_capabilities(step),
                },
            },
            step: step.clone(),
            flow_id,
            spec,
            read_only,
            context,
        })
    }

    /// Everything after the vendor call, up to handing the reply to the driver.
    fn finish(&self, p: Prepared, vendor_call: StepCall, imported_here: bool) -> PortReply {
        let job = self.s.job;
        let cfg = job.cfg;
        let exec_id = job.exec_id;
        let step = &p.step;
        let other = |m: String| Failure::Error(RunError::Other(m));
        let label = job.feature.map_or("", |f| f.id.as_str());
        // Serial on purpose, unlike the agent calls: the import writes packs and
        // moves refs in one shared repository. This is where the batch does its
        // shared-state work. Everywhere else the vendor call imports for itself.
        if imported_here && vendor_policy::any_sandboxed(p.invoke.resolved.sandboxes.as_ref()) {
            if let Some(cwd) = cfg.cwd.as_deref() {
                if let Err(e) = crate::import_sandbox_work(cwd) {
                    // The work never left the container, so advancing would
                    // prompt the next step against a worktree that lacks it.
                    eprintln!("[batch] {} sandbox work did not come back: {}", label, e);
                    return self.s.fail(Failure::Import(e));
                }
            }
        }
        let expect_json = matches!(step.expect, FlowExpect::Json);
        let vendor_call = vendor_policy::json_verdict_reask(&p.invoke.resolved, &p.invoke.opts, expect_json, vendor_call);
        let (reply, duration, cost_usd, tokens, vendor_id, recovered) = match vendor_call {
            StepCall::Reply { reply, duration, recovered, vendor_id, cost_usd, tokens, .. } => {
                if recovered {
                    match job.style {
                        Style::Batch => println!("[batch] {} reply recovered from the invocation record ({}), not re-asked", label, vendor_id),
                        _ => println!("[{}] reply recovered from the invocation record ({}), not re-asked", exec_id, vendor_id),
                    }
                }
                (reply, duration, cost_usd, tokens, vendor_id, recovered)
            }
            StepCall::Exhausted { message, .. } => return self.s.fail(Failure::Exhausted { message, spec: p.spec }),
            StepCall::Engineering { message } => return self.s.fail(Failure::Engineering { message, spec: p.spec }),
        };
        let (reply, stored) = {
            let db = self.s.db.borrow();
            // Redact before printing or persisting: the execution log keeps
            // replies verbatim, so an echoed credential would be stored in plaintext.
            let reply = redact_secrets(&reply, &db.sandbox.env);
            if p.read_only {
                if let Some(cwd) = cfg.cwd.as_deref() {
                    let attempts = crate::take_read_only_audit(cwd);
                    if !attempts.is_empty() {
                        println!("[{}] read-only flow {}: {} write attempt(s) discarded", exec_id, p.flow_id, attempts.len());
                    }
                }
            }
            // Captured after redaction, so a secret the vendor echoed never
            // reaches the context store.
            if let (Some(settings), Some((root, pinned, handed))) = (&cfg.context, &p.context) {
                let outcome = format!("reply; recovered={}; duration_ms={}", recovered, duration.as_millis());
                let limits = capture_after_step(settings, root, &StepCapture { vendor: &vendor_id, step_id: &step.id, pinned, handed: handed.as_ref(), reply: &reply, outcome: &outcome }).map_err(|e| other(format!(
                    "[{}] step {}: its context could not be captured: {}", exec_id, step.id, e
                )));
                match limits {
                    Ok(limits) => {
                        // Coverage limits are printed, never folded into the reply.
                        for limit in &limits {
                            println!("[{}] context limit: {}", exec_id, limit);
                        }
                    }
                    Err(failure) => {
                        drop(db);
                        return self.s.fail(failure);
                    }
                }
            }
            let stored = match job.feature {
                Some(feature) => reply_store::store_current(&db, job.db_path, reply_store::ReplyOwner::Feature(&feature.id), exec_id, &reply, Some((cost_usd, tokens, duration))),
                None => reply_store::store_current(&db, job.db_path, reply_store::ReplyOwner::Flow(&p.flow_id), exec_id, &reply, None),
            };
            (reply, stored)
        };
        let first = |max| crate::first_line(&reply, max);
        match job.style {
            Style::Plain if cfg.verbose => println!("--- reply ({:.1}s){} ---\n{}", duration.as_secs_f64(), stored, reply),
            Style::Plain => println!("reply ({:.1}s): {}{}", duration.as_secs_f64(), first(100), stored),
            Style::Feature if cfg.verbose => println!("--- reply ({:.1}s){} ---\n{}", duration.as_secs_f64(), stored, reply),
            Style::Feature => println!("reply ({:.1}s): {}{}", duration.as_secs_f64(), first(100), stored),
            Style::Batch if cfg.verbose => println!("[batch] --- reply from {} ({:.1}s){} ---\n{}", label, duration.as_secs_f64(), stored, reply),
            Style::Batch => println!("[batch] {} ({:.1}s): {}{}", label, duration.as_secs_f64(), first(80), stored),
        }
        // The advance reads only the JSON object of an `expect: json` reply, so
        // say what else the vendor wrote rather than dropping it silently.
        if job.style == Style::Plain && expect_json {
            if let Ok(parsed) = forge_flow::json_reply::parse_json_reply(&reply) {
                if !parsed.surrounding.is_empty() {
                    println!("[{}] step {}: text outside the JSON object, not used: {}", exec_id, step.id, crate::first_line(&parsed.surrounding, 100));
                }
            }
        }
        self.s.checked(step, reply, Spend { tokens, usd: cost_usd }, PROMPT_HINT)
    }
}

// --- The hosts' entry points ---

/// Build the three ports and the driver for `job` and hand the driver to `f`.
/// `slot` switches the prompt port to the batch's two-phase mode.
pub fn with_driver<R>(
    cell: &RefCell<&mut Database>,
    job: &Job<'_>,
    slot: Option<&RefCell<BatchSlot>>,
    f: impl FnOnce(&mut Driver<'_>, &RefCell<Option<Failure>>) -> R,
) -> Result<R, String> {
    let flow = {
        let db = cell.borrow();
        let exec = db
            .flow_executions
            .get(job.exec_id)
            .ok_or_else(|| format!("execution {} not found", job.exec_id))?;
        let registered = db
            .flow_get(&exec.flow_id)
            .ok_or_else(|| format!("flow {} not found", exec.flow_id))?;
        forge_core::flow_of(registered)
    };
    let failure = RefCell::new(None);
    let calls = Cell::new(0);
    let s = Shared { db: cell, job, failure: &failure, calls: &calls };
    let mut agent = AgentPort { s, slot };
    let mut tool = ToolPort { s };
    let mut log = RowLog { s, last_spend: Spend::default() };
    let mut driver = Driver::new(&flow, &mut agent, Some(&mut tool), &mut log);
    if slot.is_none() {
        driver = driver.with_max_steps(job.cfg.max_steps);
    }
    Ok(f(&mut driver, &failure))
}

/// The message of a host that does not wait. No workctl port answers pending
/// outside the batch's collect phase, which handles its own `Waiting`.
pub fn refuse_waiting(ended: &Ended) -> String {
    match ended {
        Ended::Waiting { pending } => {
            let names: Vec<String> = pending
                .iter()
                .map(|p| format!("{} (handle {})", p.step, p.handle))
                .collect();
            format!("steps pending: {}; this host does not wait", names.join(", "))
        }
        other => format!("unexpected end: {other:?}"),
    }
}

/// Why a driver call returned an error, as a failure the host can report.
pub fn failure_of(error: DriverError, failure: &RefCell<Option<Failure>>) -> Failure {
    failure
        .borrow_mut()
        .take()
        .unwrap_or_else(|| Failure::Error(RunError::Other(error.to_string())))
}

/// Drive one execution until it ends. Used by `flow auto`, `work`, and every
/// execution a prompt nests.
pub fn drive(db: &mut Database, job: &Job<'_>) -> Driven {
    let cell = RefCell::new(db);
    let start = Start {
        exec_id: job.exec_id.to_string(),
        ..Start::default()
    };
    let driven = with_driver(&cell, job, None, |driver, failure| {
        let mut ended = match driver.begin(&start) {
            Ok(ended) => ended,
            Err(e) => return Driven::Failed(failure_of(e, failure)),
        };
        while ended.is_none() {
            match driver.step() {
                Ok(Some(waiting @ Ended::Waiting { .. })) => {
                    return Driven::Failed(Failure::Error(RunError::Other(refuse_waiting(&waiting))))
                }
                Ok(over) => {
                    if job.style == Style::Feature {
                        let flow = &driver.state().flow;
                        if flow.done {
                            println!("-> done");
                        } else {
                            println!("-> {}", flow.current_step);
                        }
                    }
                    ended = over;
                }
                Err(e) => return Driven::Failed(failure_of(e, failure)),
            }
        }
        Driven::Over(ended.expect("the loop ends with a conclusion"))
    });
    match driven {
        Ok(driven) => driven,
        Err(why) => Driven::Failed(Failure::Error(RunError::Other(why))),
    }
}
