//! Drives a flow execution to completion, including nested executions
//! triggered when a step's prompt references another flow via `@skill:<id>`.
//!
//! A skill is just a flow, referenced by convention (see architecture.md and
//! `forge_core::types::RegisteredFlow`) — there is no separate skill type.
//! Resolving `@skill:<id>` therefore means *running* flow `<id>` to
//! completion and splicing in its output, not substituting static text. That
//! requires spawning a vendor (I/O), so this engine lives here rather than in
//! `forge-core`, which is deliberately zero-I/O.
//!
//! Nested/self-referential flows are allowed on purpose — there is no cycle
//! detection or depth limit as a product feature. The governance mechanisms
//! are a shared budget (`Database::flow_check_budget`/`flow_record_spend`,
//! charged against the *root* execution) and an optional model-judged
//! spin-check, not structural recursion limits.

use forge_core::{Database, FlowStep, HaltReason, Spend};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{capture_after_step, continue_before_step, pin_before_step, ContextSettings, StepCapture};
use crate::redact_secrets;
use crate::vendor_policy;

/// A hard failure that aborts the run. `CouldNotAdvance` is distinguished
/// from everything else because it means a step's reply simply didn't fit
/// what that step expects (bad JSON, etc.) — the execution's record is on disk
/// and nothing new happened, as opposed to `Other` (vendor spawn failure,
/// timeout, unknown vendor/flow, a halted nested reference) where the run
/// genuinely broke.
///
/// `NotSaved` is neither: the run itself did what it was told and the *record*
/// of it did not reach the disk. It is separate because it is the only one a
/// caller can do something about by simply trying again, and because the
/// engine used to have no way to say it at all — every `db.save` in here was
/// `let _ =`, so a lost halt, a lost advance and a clean step were the same
/// event to everyone upstream.
pub use forge_flow::FlowRunError as RunError;

/// A purely technical stack-safety valve, not a product-level cycle limit:
/// resolving a step's prompt (which may itself contain further `@skill:`
/// references) happens on the Rust call stack, so a flow that references
/// itself in a step whose prompt is *never* followed by an actual vendor call
/// would otherwise recurse forever with no spend ever accumulating for the
/// budget check to catch. This is far above any legitimate nesting depth.
const MAX_RESOLVE_DEPTH: u32 = 200;

/// The target flow bound into `{{target.*}}` placeholders when this run is a
/// rewrite (`--apply-to <flow-id>`) — mirrors `{{feature.*}}` in `workctl
/// work`, just computed once by the caller rather than re-read from `db` on
/// every step, since flow_engine's job is running steps, not answering "what
/// flow is this a rewrite of".
#[derive(Clone)]
pub struct TargetContext {
    pub id: String,
    pub raw_yaml: String,
    /// Pre-rendered bullet list of recorded feedback, or "(none)".
    pub feedback: String,
}

/// Settings for one flow run, shared by the root execution and everything it
/// nest-runs. `vendor_id` is the default; a flow's own `vendor` field (see
/// `RegisteredFlow`) overrides it for that flow's own steps.
#[derive(Clone, Default)]
pub struct RunConfig {
    pub vendor_id: String,
    /// Each vendor the run can reach under its own wrapper; `None` when the
    /// run is unconfined.
    pub sandbox: Option<vendor_policy::VendorSandboxes>,
    pub timeout: u64,
    pub verbose: bool,
    /// Per-execution step-count backstop — unchanged in spirit from the
    /// existing `--max-steps` runaway guard. NOT a cycle/depth limiter across
    /// nested executions: each execution gets its own budget of steps, same
    /// as a flat run always has.
    pub max_steps: u32,
    /// Directory the agent runs in, when sandboxed/worktree-bound work needs
    /// one. Nested "skill" executions inherit it unchanged — they're driven
    /// by the same agent in the same place as whatever referenced them.
    pub cwd: Option<PathBuf>,
    /// Set only on the root run of a rewrite (`--apply-to`); binds
    /// `{{target.*}}` placeholders into every prompt this execution builds.
    pub target: Option<TargetContext>,
    /// Set only by `flow auto --context-store`: each prompt step is pinned to
    /// its context before the agent runs and captured after it. `None` is off.
    pub context: Option<ContextSettings>,
}

/* Historical local helpers retained below only as migration notes. The
 * executable loop now lives in forge-flow. */
/*
/// The step `step_id` names, when it is a `run:` step.
///
/// `None` for a prompt step, which is what sends the loop down the vendor path.
/// Read off the *registered* flow rather than the YAML, because that is the
/// copy the execution is walking, and cloned because the loop needs `db`
/// mutably a few lines later.
fn run_step_at(db: &Database, flow_id: &str, step_id: &str) -> Option<FlowStep> {
    let step = db
        .flow_get(flow_id)?
        .steps
        .iter()
        .find(|s| s.id == step_id)?;
    match step.kind() {
        forge_core::StepKind::Run => Some(step.clone()),
        forge_core::StepKind::Prompt => None,
    }
}

/// Record a run step's outcome and get it onto disk.
///
/// Separate from the vendor path's version of the same two calls because the
/// two have different things to say when they fail: a run step cost no spend,
/// so there is nothing in memory that has to survive an advance that did not
/// happen, and nothing to save.
fn advance_run_step(
    db: &mut Database,
    db_path: &Path,
    exec_id: &str,
    step_number: u32,
    reply: &str,
) -> Result<(), RunError> {
    if let Err(e) = db.flow_advance(exec_id, reply) {
        return Err(RunError::CouldNotAdvance(format!(
            "[{}] could not advance: {}. A `run:` step's reply is its outcome object, so a step \
             written `expect: text` cannot take one.",
            exec_id, e
        )));
    }
    if let Err(save) = db.save(db_path) {
        return Err(RunError::NotSaved {
            message: format!(
                "[{}] step {} ran, but its result did not reach {}: {}. Re-running this \
                 execution would run the step's commands a second time.",
                exec_id,
                step_number,
                db_path.display(),
                save
            ),
            code: db.last_save_outcome().failure_exit_code(),
        });
    }
    Ok(())
}

*/
/// Drive one execution (root or nested) to completion or halt.
///
/// `root_exec_id` is whichever execution's budget/spend this run's vendor
/// calls are charged against — equal to `exec_id` itself for a root call.
/// Returns `Err` only for a hard failure (vendor spawn error, a reply the
/// step can't use, an unknown vendor/flow) that should abort the whole
/// containing run — mirrors `workctl flow auto`'s existing error handling.
/// A budget-exhausted or spin-judged-stalled execution is *not* an `Err`:
/// check `db.flow_executions[exec_id].halted` after a successful return.
pub fn run_flow_to_completion(
    db: &mut Database,
    db_path: &Path,
    exec_id: &str,
    root_exec_id: &str,
    cfg: &RunConfig,
) -> Result<(), RunError> {
    run_shared_at_depth(db, db_path, exec_id, root_exec_id, cfg, 0)
}

/// The only workctl-specific part of running a flow: produce a reply for a
/// step. The loop which budgets, records spend, routes, advances and saves is
/// `forge_flow::run_to_completion`.
struct WorkctlPromptExecutor<'a> {
    cfg: &'a RunConfig,
    depth: u32,
}

impl forge_flow::StepRunner for WorkctlPromptExecutor<'_> {
    fn run_step(
        &mut self,
        context: forge_flow::StepContext<'_>,
        step: &FlowStep,
        raw_prompt: &str,
    ) -> Result<forge_flow::StepReply, RunError> {
        let forge_flow::StepContext { db, db_path, exec_id, root_exec_id, step_number } = context;
        // The exactly-once ordinal: how many steps this execution has already
        // recorded, which survives a restart where the loop's own
        // `step_number` starts over at one.
        let visit = db.flow_executions.get(exec_id).map(|e| e.state.executed.len() as u32 + 1).unwrap_or(step_number);
        if step.kind() != forge_core::StepKind::Prompt {
            // `run:` and `wait:` steps are tool actions, executed once and
            // recorded before the flow advances (`tool_step`). A `wait:` step
            // here has no feature to watch and says so.
            let ctx = crate::tool_step::ToolCtx {
                exec_id,
                visit,
                cwd: self.cfg.cwd.as_deref(),
                feature: None,
                verbose: self.cfg.verbose,
                poll: crate::tool_step::WAIT_POLL,
                stop: &|| forge_agent::current_runtime_cancel().is_some_and(|c| c.is_requested()),
            };
            let reply = crate::tool_step::execute(db, db_path, step, &ctx).map_err(RunError::Other)?;
            return Ok(forge_flow::StepReply {
                reply,
                spend: Spend::default(),
                advance_error: "A `run:` or `wait:` step's reply is its outcome object, so a step written `expect: text` cannot take one.".to_string(),
                rerun_warning: "Its outcome is recorded, so re-running this execution reuses it rather than running the commands a second time.".to_string(),
                spin_check: false,
            });
        }
        let flow_id = db.flow_executions.get(exec_id).map(|e| e.flow_id.clone()).unwrap_or_default();
        let spec = db.flow_get(&flow_id).and_then(|f| f.vendor.clone()).unwrap_or_else(|| self.cfg.vendor_id.clone());
        // A flow that declares `worktree: read-only` is an independent review:
        // each of its vendors runs under the read-only wrapper prepared for it,
        // never under the author's writable one, and never unconfined.
        let read_only = crate::independent_review::flow_is_read_only(db, &flow_id);
        let sandboxes = if read_only {
            Some(crate::independent_review::read_only_view(self.cfg.sandbox.as_ref()))
        } else {
            self.cfg.sandbox.clone()
        };
        let resolved = vendor_policy::resolve_policy(db, &spec)
            .map_err(|e| RunError::Other(format!("{} (flow {})", e, flow_id)))?
            .with_sandboxes(sandboxes);
        let mut reviewed_sha = None;
        if read_only {
            let cwd = self.cfg.cwd.as_deref().ok_or_else(|| RunError::Other(format!(
                "[{}] step {}: flow {} is read-only and needs the feature worktree to review; run it with `workctl work`", exec_id, step.id, flow_id
            )))?;
            for vendor in resolved.policy.vendor_ids() {
                let wrapper = vendor_policy::sandbox_of(resolved.sandboxes.as_ref(), vendor).map_err(|_| RunError::Other(format!(
                    "[{}] step {}: flow {} is read-only, and vendor {} has no read-only sandbox prepared for this run. A review never runs under a writable or missing sandbox.", exec_id, step.id, flow_id, vendor
                )))?;
                if !wrapper.as_deref().is_some_and(|argv| crate::mounts_worktree_read_only(argv, cwd)) {
                    return Err(RunError::Other(format!(
                        "[{}] step {}: flow {} is read-only, but vendor {}'s sandbox does not mount the worktree read-only. Refusing to run the review.", exec_id, step.id, flow_id, vendor
                    )));
                }
            }
            reviewed_sha = Some(crate::independent_review::head_of(cwd).map_err(RunError::Other)?);
            crate::begin_read_only_run(cwd).map_err(|e| RunError::Other(format!("[{}] step {}: {}", exec_id, step.id, e)))?;
        }
        // Pinned before the agent runs. A pin or a continuation that cannot be
        // taken refuses the step, so the agent never runs on context it was not
        // shown. The workspace is the one the agent works in: its `cwd`, else
        // this process's. The continuation is what the earlier captures hold
        // that no checkpoint covers yet, handed on and then checkpointed.
        let context = match &self.cfg.context {
            Some(settings) => {
                let root = match &self.cfg.cwd {
                    Some(cwd) => cwd.clone(),
                    None => std::env::current_dir().map_err(|e| RunError::Other(format!("[{}] step {}: no workspace to pin: {}", exec_id, step.id, e)))?,
                };
                let pinned = pin_before_step(settings, &root, &step.id).map_err(|e| RunError::Other(format!(
                    "[{}] step {}: its context could not be pinned, so the step was not run: {}", exec_id, step.id, e
                )))?;
                let continuation = continue_before_step(settings, &root).map_err(|e| RunError::Other(format!(
                    "[{}] step {}: its continuation could not be composed, so the step was not run: {}", exec_id, step.id, e
                )))?;
                Some((settings, root, pinned, continuation))
            }
            None => None,
        };
        let prompt = resolve_flow_references_at_depth(db, db_path, raw_prompt, root_exec_id, self.cfg, self.depth)?;
        let prompt = interpolate_target(&prompt, self.cfg.target.as_ref())?;
        let prompt = crate::bind_step_outputs(db, exec_id, &prompt).map_err(RunError::Other)?;
        // Handed in front of the prompt, redacted like a reply: a session log
        // may hold a secret the vendor never printed. Limits are printed, never
        // folded into the text.
        let prompt = match context.as_ref().and_then(|(_, _, _, continuation)| continuation.as_ref()) {
            Some(continuation) => {
                for limit in &continuation.limits { println!("[{}] context limit: {}", exec_id, limit); }
                if continuation.text.is_empty() { prompt } else {
                    format!("{}\n\n{}", redact_secrets(&continuation.text, &db.sandbox.env), prompt)
                }
            }
            None => prompt,
        };
        if self.cfg.verbose { println!("\n=== [{}] step {}: {} ===\n--- prompt ---\n{}\n", exec_id, step_number, step.id, prompt); }
        else { println!("\n=== [{}] step {}: {} ===", exec_id, step_number, step.id); }
        // The policy above carries the per-vendor sandboxes, so the step's own
        // options leave the sandbox unset.
        let opts = forge_agent::InvokeOptions { timeout: Duration::from_secs(self.cfg.timeout), cwd: self.cfg.cwd.clone(), sandbox: None };
        let request = forge_agent::policy::FailoverRequest {
            exec_id: exec_id.to_string(),
            step_id: step.id.clone(),
            step_number: visit,
            prompt,
            required_capabilities: vendor_policy::required_capabilities(step),
        };
        let call = vendor_policy::invoke_step(db_path, &resolved, &opts, &request);
        let call = vendor_policy::json_verdict_reask(&resolved, &opts, matches!(step.expect, forge_core::FlowExpect::Json), call);
        let (reply, cost_usd, tokens, duration, vendor_id, recovered) = match call {
            vendor_policy::StepCall::Reply { reply, cost_usd, tokens, vendor_id, recovered, duration, .. } => {
                if recovered { println!("[{}] reply recovered from the invocation record ({}), not re-asked", exec_id, vendor_id); }
                (reply, cost_usd, tokens, duration, vendor_id, recovered)
            }
            vendor_policy::StepCall::Exhausted { message, .. } => {
                return Err(RunError::Other(format!("[{}] {} Resume with `workctl flow auto {} --vendor {}`", exec_id, message, exec_id, spec)));
            }
            vendor_policy::StepCall::Engineering { message } => {
                return Err(RunError::Other(format!("[{}] vendor error: {} (fix the vendor and resume with `workctl flow auto {} --vendor {}`)", exec_id, message, exec_id, spec)));
            }
        };
        let reply = redact_secrets(&reply, &db.sandbox.env);
        if let (Some(sha), Some(cwd)) = (reviewed_sha.as_deref(), self.cfg.cwd.as_deref()) {
            let attempts = crate::take_read_only_audit(cwd);
            let kept = crate::independent_review::record(db_path, root_exec_id, &flow_id, &step.id, sha, &reply, attempts)
                .map_err(|e| RunError::Other(format!("[{}] step {}: the review could not be recorded: {}", exec_id, step.id, e)))?;
            println!(
                "[{}] independent review of {} recorded ({} write attempt(s))",
                exec_id, &sha[..sha.len().min(12)], kept.write_attempts.len()
            );
        }
        // Captured after redaction, so a secret the vendor echoed never reaches
        // the context store.
        if let Some((settings, root, pinned, handed)) = &context {
            let outcome = format!("reply; recovered={}; duration_ms={}", recovered, duration.as_millis());
            let limits = capture_after_step(settings, root, &StepCapture { vendor: &vendor_id, step_id: &step.id, pinned, handed: handed.as_ref(), reply: &reply, outcome: &outcome }).map_err(|e| RunError::Other(format!(
                "[{}] step {}: its context could not be captured: {}", exec_id, step.id, e
            )))?;
            // Coverage limits are printed, never folded into the reply: a cut or
            // unreadable log is visible to whoever reads the run.
            for limit in &limits { println!("[{}] context limit: {}", exec_id, limit); }
        }
        let stored = crate::reply_store::store_current(db, db_path, crate::reply_store::ReplyOwner::Flow(&flow_id), exec_id, &reply, None);
        if self.cfg.verbose { println!("--- reply ({:.1}s){} ---\n{}", duration.as_secs_f64(), stored, reply); }
        else { println!("reply ({:.1}s): {}{}", duration.as_secs_f64(), crate::first_line(&reply, 100), stored); }
        // The advance reads only the JSON object of an `expect: json` reply, so
        // say what else the vendor wrote rather than dropping it silently.
        if matches!(step.expect, forge_core::FlowExpect::Json) {
            if let Ok(parsed) = forge_flow::json_reply::parse_json_reply(&reply) {
                if !parsed.surrounding.is_empty() {
                    println!("[{}] step {}: text outside the JSON object, not used: {}", exec_id, step.id, crate::first_line(&parsed.surrounding, 100));
                }
            }
        }
        Ok(forge_flow::StepReply {
            reply,
            spend: Spend { tokens, usd: cost_usd },
            advance_error: "The vendor's reply may not match what the step expects (e.g. non-JSON for an `expect: json` step). Inspect it with --verbose.".to_string(),
            rerun_warning: "Re-running this execution would repeat the step and pay for it twice.".to_string(),
            spin_check: true,
        })
    }

    fn after_advance(&mut self, db: &mut Database, db_path: &Path, exec_id: &str) -> Result<(), RunError> {
        maybe_spin_check(db, db_path, exec_id, self.cfg)
    }

    fn max_steps_reached(&mut self, exec_id: &str, max_steps: u32) {
        println!("[{}] stopped at the --max-steps limit of {}. Resume with:", exec_id, max_steps);
        println!("  workctl flow auto {} --vendor {}", exec_id, self.cfg.vendor_id);
    }
}

fn run_shared_at_depth(
    db: &mut Database, db_path: &Path, exec_id: &str, root_exec_id: &str, cfg: &RunConfig, depth: u32,
) -> Result<(), RunError> {
    let mut runner = WorkctlPromptExecutor { cfg, depth };
    forge_flow::run_to_completion(db, db_path, exec_id, root_exec_id, cfg.max_steps, &mut runner)
}

/* Retired local execution loop (kept only in history by the source-level
 * diff; it is intentionally absent from the compiled module). */
/*
    let mut steps: u32 = 0;
    loop {
        let (done, flow_id, step_name) = {
            let exec = db
                .flow_executions
                .get(exec_id)
                .ok_or_else(|| format!("execution {} not found", exec_id))?;
            (
                exec.state.done || exec.halted.is_some(),
                exec.flow_id.clone(),
                exec.state.current_step.clone(),
            )
        };
        if done {
            break;
        }
        if steps >= cfg.max_steps {
            println!(
                "[{}] stopped at the --max-steps limit of {}. Resume with:",
                exec_id, cfg.max_steps
            );
            println!("  workctl flow auto {} --vendor {}", exec_id, cfg.vendor_id);
            break;
        }
        if let Err(e) = db.flow_check_budget(root_exec_id) {
            println!("[{}] halted: {}", exec_id, e);
            db.flow_set_halted(exec_id, HaltReason::BudgetExhausted);
            // The halt marker is the only record that the budget stopped this
            // run. Discarding the save left the execution looking merely
            // paused, so the next `flow auto` picked it straight back up and
            // spent past a budget it had already exhausted.
            if let Err(save) = db.save(db_path) {
                return Err(RunError::NotSaved {
                    message: format!(
                        "[{}] halted on budget, but the halt did not reach {}: {}. \
                         Until it does, resuming this execution will spend past its budget.",
                        exec_id,
                        db_path.display(),
                        save
                    ),
                    code: db.last_save_outcome().failure_exit_code(),
                });
            }
            break;
        }
        steps += 1;

        // A `run:` step is deterministic and needs no model, so it is answered
        // here and the vendor below is never resolved for it. This is workctl's
        // half of the boundary in `docs/architecture.md`: forgectl executes
        // this kind and refuses the other, and workctl executes both by
        // composing that same executor with the vendor call. `StepExecutor::
        // execute` is what decides, so neither binary carries a second opinion
        // about which kinds it runs.
        if let Some(step) = run_step_at(db, &flow_id, &step_name) {
            println!(
                "\n=== [{}] step {}: {} (run) ===",
                exec_id, steps, step_name
            );
            let outcome = RunExecutor
                .execute(&StepRequest::new(&step).in_dir(cfg.cwd.as_deref()))
                .map_err(RunError::Other)?;
            let reply = serde_json::to_string(&outcome.value).map_err(|e| {
                RunError::Other(format!(
                    "[{}] step {}: its outcome would not serialise: {}",
                    exec_id, step_name, e
                ))
            })?;
            if cfg.verbose {
                println!("--- outcome ---\n{}", reply);
            } else {
                println!("outcome: {}", crate::first_line(&reply, 100));
            }
            advance_run_step(db, db_path, exec_id, steps, &reply)?;
            // Past the spin check on purpose: it spends a model call to judge
            // whether an execution is progressing, and a step whose commands
            // just ran and were recorded is not the case it exists to catch.
            continue;
        }

        let vendor_id = db
            .flow_get(&flow_id)
            .and_then(|f| f.vendor.clone())
            .unwrap_or_else(|| cfg.vendor_id.clone());
        let Some(vendor) = db.vendor_get(&vendor_id).cloned() else {
            return Err(RunError::Other(format!(
                "vendor not found: {} (flow {})",
                vendor_id, flow_id
            )));
        };

        let raw_prompt = db.flow_current_prompt(exec_id)?;
        let prompt =
            resolve_flow_references_at_depth(db, db_path, &raw_prompt, root_exec_id, cfg, depth)?;
        let prompt = interpolate_target(&prompt, cfg.target.as_ref())?;

        if cfg.verbose {
            println!(
                "\n=== [{}] step {}: {} ===\n--- prompt ---\n{}\n",
                exec_id, steps, step_name, prompt
            );
        } else {
            println!("\n=== [{}] step {}: {} ===", exec_id, steps, step_name);
        }

        // The sandbox of the vendor that runs this step, which the flow's own
        // `vendor:` field may have chosen rather than the command line.
        let sandbox = vendor_policy::sandbox_of(cfg.sandbox.as_ref(), &vendor_id)
            .map_err(|e| RunError::Other(format!("[{}] {}", exec_id, e)))?;
        let invoke_opts = forge_agent::InvokeOptions {
            timeout: Duration::from_secs(cfg.timeout),
            cwd: cfg.cwd.clone(),
            sandbox,
        };
        let run = forge_agent::invoke(&vendor, &prompt, &invoke_opts);
        // Even on a vendor error or a timeout: the container may still have
        // committed before it died, and those objects only exist in its own
        // scratch store until they are fetched out of it.
        let imported = crate::import_after_sandboxed_run(&invoke_opts);
        let run = run
            .map_err(|e| RunError::Other(format!("[{}] vendor error: {} (fix the vendor and resume with `workctl flow auto {} --vendor {}`)", exec_id, e, exec_id, vendor_id)))?;
        if run.timed_out {
            return Err(RunError::Other(format!("[{}] vendor timed out after {}s and was killed. Resume with `workctl flow auto {} --vendor {}`", exec_id, cfg.timeout, exec_id, vendor_id)));
        }
        // Checked after the vendor's own verdict, because a vendor that died
        // explains an import that found nothing usable. On its own, though, a
        // refused import ends the run: the commits the agent made are in a
        // scratch directory the next sandboxed run rebuilds over the top of,
        // the worktree does not contain them, and every step after this one
        // would be prompted against work that is not there.
        imported.map_err(|e| {
            RunError::Other(format!(
                "[{}] the sandbox's work did not come back: {}. Nothing after this step \
                 would have seen it.",
                exec_id, e
            ))
        })?;

        let redact_names = db.sandbox.env.clone();
        let reply = redact_secrets(&run.reply, &redact_names);
        if cfg.verbose {
            println!(
                "--- reply ({:.1}s) ---\n{}",
                run.duration.as_secs_f64(),
                reply
            );
        } else {
            println!(
                "reply ({:.1}s): {}",
                run.duration.as_secs_f64(),
                crate::first_line(&reply, 100)
            );
        }

        let delta = Spend {
            tokens: run.tokens_used.unwrap_or(0),
            usd: run.cost_usd.unwrap_or(0.0),
        };
        if delta.tokens > 0 || delta.usd > 0.0 {
            db.flow_record_spend(root_exec_id, delta);
        }

        if let Err(e) = db.flow_advance(exec_id, &reply) {
            // The step did not advance, but the spend it cost was recorded a
            // few lines above and has to survive. Saying "could not advance"
            // while that record is still only in memory is the claim this
            // arm's own documentation makes and could not back.
            if let Err(save) = db.save(db_path) {
                return Err(RunError::NotSaved {
                    message: format!(
                        "[{}] could not advance: {} — and the spend it cost did not reach {}: {}",
                        exec_id,
                        e,
                        db_path.display(),
                        save
                    ),
                    code: db.last_save_outcome().failure_exit_code(),
                });
            }
            return Err(RunError::CouldNotAdvance(format!(
                "[{}] could not advance: {}. The vendor's reply may not match what the step expects \
                 (e.g. non-JSON for an `expect: json` step). Inspect it with --verbose.", exec_id, e)));
        }
        // Every step is paid for whether or not its record survives, so a save
        // that failed here ends the run rather than buying the next step on
        // top of a transcript nobody can resume from.
        if let Err(save) = db.save(db_path) {
            return Err(RunError::NotSaved {
                message: format!(
                    "[{}] step {} ran, but its result did not reach {}: {}. \
                     Re-running this execution would repeat the step and pay for it twice.",
                    exec_id,
                    steps,
                    db_path.display(),
                    save
                ),
                code: db.last_save_outcome().failure_exit_code(),
            });
        }

        // Only judge a still-running execution. Checking after the advance
        // that finishes it would ask the judge to read a now-static,
        // completed transcript — a plausible "not progressing" verdict on a
        // run that actually succeeded, retroactively marking it halted.
        let still_running = db
            .flow_executions
            .get(exec_id)
            .map(|e| !e.state.done)
            .unwrap_or(false);
        if still_running {
            maybe_spin_check(db, db_path, exec_id, cfg)?;
        }
    }
    Ok(())
*/

/// Scan `prompt` for `@skill:<id>` tokens and, for each, run flow `<id>` to
/// completion and splice in its output. Recursive: the nested flow's own
/// steps go through this same resolver, so `A` referencing `B` referencing
/// `A` is just... running, not a special case.
///
/// Exposed for manual-mode CLI commands (`flow prompt`/`start`/`advance`
/// with `--vendor`) that preview one prompt without driving a whole
/// execution loop; `root_exec_id` should be a real, already-existing
/// execution (its own budget, if any, is what governs nested calls).
pub fn resolve_flow_references(
    db: &mut Database,
    db_path: &Path,
    prompt: &str,
    root_exec_id: &str,
    cfg: &RunConfig,
) -> Result<String, RunError> {
    resolve_flow_references_at_depth(db, db_path, prompt, root_exec_id, cfg, 0)
}

fn resolve_flow_references_at_depth(
    db: &mut Database,
    db_path: &Path,
    prompt: &str,
    root_exec_id: &str,
    cfg: &RunConfig,
    depth: u32,
) -> Result<String, RunError> {
    // The shared executor adds stack frames compared with the former local
    // loop. Move the remainder of exceptionally deep, no-vendor recursion to
    // one larger stack without changing the documented 200-level valve.
    if depth == 32 {
        return std::thread::scope(|scope| {
            let handle = std::thread::Builder::new()
                .name("workctl-flow-reference".to_string())
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(scope, || {
                    resolve_flow_references_at_depth(
                        db,
                        db_path,
                        prompt,
                        root_exec_id,
                        cfg,
                        depth + 1,
                    )
                })
                .map_err(|e| RunError::Other(format!("could not grow stack for nested flow: {}", e)))?;
            handle.join().map_err(|_| RunError::Other(
                "nested flow resolver panicked on its dedicated stack".to_string(),
            ))?
        });
    }
    let ids = db.referenced_flow_ids(prompt);
    if ids.is_empty() {
        return Ok(prompt.to_string());
    }
    if depth >= MAX_RESOLVE_DEPTH {
        return Err(RunError::Other(format!(
            "@skill: nesting exceeded {} levels without any vendor call completing — likely a flow \
             referencing itself with no step that actually calls a vendor in between", MAX_RESOLVE_DEPTH)));
    }

    let mut outputs: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for id in ids {
        let nested_exec = db.flow_start(&id).map_err(|e| {
            RunError::Other(format!("could not start referenced flow {}: {}", id, e))
        })?;
        run_shared_at_depth(db, db_path, &nested_exec, root_exec_id, cfg, depth + 1)?;

        let exec = db
            .flow_executions
            .get(&nested_exec)
            .ok_or_else(|| RunError::Other(format!("nested execution {} vanished", nested_exec)))?;
        if let Some(outcome) = &exec.state.outcome {
            return Err(RunError::Other(format!(
                "referenced flow {} (execution {}) ended with '{}' before finishing", id, nested_exec, outcome
            )));
        }
        if let Some(reason) = &exec.halted {
            // A stalled/budget-exhausted sub-flow's half-finished output must
            // not be silently spliced in as if it were a real answer.
            return Err(RunError::Other(format!(
                "referenced flow {} (execution {}) halted before finishing: {:?}",
                id, nested_exec, reason
            )));
        }
        let output = exec
            .state
            .executed
            .last()
            .map(|s| {
                s.variables
                    .first()
                    .map(|v| v.value.clone())
                    .unwrap_or_else(|| s.response.clone())
            })
            .unwrap_or_default();
        outputs.insert(id, output);
    }
    Ok(substitute_skill_tokens(prompt, &outputs))
}

/// Replace `@skill:<id>` tokens in `text` with `outputs[id]`, using the same
/// token boundary as `Database::referenced_flow_ids` (a maximal run of
/// alphanumeric/`-`/`_` after the prefix). A plain `str::replace` on
/// `@skill:<id>` would also rewrite the id as a substring of a longer one
/// (`@skill:review` inside `@skill:review-v2`) — this only ever replaces a
/// whole token, and only one present in `outputs`; anything else (an
/// unregistered id, whose token never made it into `outputs`) is left as
/// literal text.
fn substitute_skill_tokens(
    text: &str,
    outputs: &std::collections::HashMap<String, String>,
) -> String {
    const PREFIX: &str = "@skill:";
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(PREFIX) {
        result.push_str(&rest[..pos]);
        let after = &rest[pos + PREFIX.len()..];
        let end = after
            .find(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(after.len());
        let id = &after[..end];
        match outputs.get(id) {
            Some(output) => result.push_str(output),
            None => {
                result.push_str(PREFIX);
                result.push_str(id);
            }
        }
        rest = &after[end..];
    }
    result.push_str(rest);
    result
}

/// Substitute `{{target.*}}` placeholders — the rewrite-only counterpart of
/// `{{feature.*}}` in `workctl work`. An unbound `{{target.*}}` reference is a
/// hard error before the agent is spawned, same rule as feature placeholders:
/// a literal `{{target.raw_yaml}}` reaching a vendor would silently produce
/// nonsense work.
fn interpolate_target(prompt: &str, target: Option<&TargetContext>) -> Result<String, RunError> {
    if !prompt.contains("{{target.") {
        return Ok(prompt.to_string());
    }
    let Some(t) = target else {
        return Err(RunError::Other(
            "prompt uses {{target.*}} but no target flow is bound — pass --apply-to <flow-id>"
                .to_string(),
        ));
    };

    // Scan every {{target.*}} occurrence and reject an unrecognized key, same
    // rule `resolve_feature_key` already enforces for {{feature.*}} — three
    // blind `.replace()` calls would otherwise ship a typo'd placeholder
    // (e.g. {{target.name}}) to the agent as literal text instead of erroring.
    let mut out = String::with_capacity(prompt.len());
    let mut rest = prompt;
    while let Some(start) = rest.find("{{target.") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let key = after[..end].trim();
        let value = match key {
            "target.id" => t.id.clone(),
            "target.raw_yaml" => t.raw_yaml.clone(),
            "target.feedback" => t.feedback.clone(),
            other => return Err(RunError::Other(format!(
                "unknown placeholder {{{{{}}}}}. Known: target.id, target.raw_yaml, target.feedback", other))),
        };
        out.push_str(&value);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// A model-judged, deliberately soft signal — not a structural check. Reuses
/// the ordinary vendor mechanism: the judge can be an LLM, a cheap
/// classifier, or any other registered vendor. A broken/unreachable judge
/// must not be able to kill otherwise-healthy work, so any failure of the
/// *judge* just logs and returns `Ok`.
///
/// The one thing it does report is a halt it could not write down. That is not
/// the judge failing softly, it is this function having decided to stop the
/// run and then not managing to record the decision — and an unrecorded halt
/// is picked straight back up by the next `flow auto`.
/// `pub(crate)` for the test beside it: the one thing this function reports is
/// a halt it could not write down, and the only way to reach that from
/// `run_flow_to_completion` is a store that accepts the step save and then
/// refuses the halt save a moment later.
pub(crate) fn maybe_spin_check(
    db: &mut Database,
    db_path: &Path,
    exec_id: &str,
    cfg: &RunConfig,
) -> Result<(), RunError> {
    let Some(exec) = db.flow_executions.get(exec_id) else {
        return Ok(());
    };
    let Some(spin) = exec.spin_check.clone() else {
        return Ok(());
    };
    if spin.every_n_steps == 0 {
        return Ok(());
    }
    let done_steps = exec.state.executed.len() as u32;
    if done_steps == 0 || !done_steps.is_multiple_of(spin.every_n_steps) {
        return Ok(());
    }
    let Some(vendor) = db.vendor_get(&spin.vendor_id).cloned() else {
        println!(
            "[{}] spin-check vendor {} not found; skipping check",
            exec_id, spin.vendor_id
        );
        return Ok(());
    };

    let window_start = exec.state.executed.len().saturating_sub(5);
    let transcript: String = exec.state.executed[window_start..]
        .iter()
        .map(|s| {
            format!(
                "- step {}: {}",
                s.step_id,
                crate::first_line(&s.response, 200)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let prompt =
        format!(
        "Given this transcript of recent steps in an automated task, is it making progress, or is \
         it stuck/repeating without progress? Reply with ONLY JSON: {{\"progressing\": true|false, \
         \"reason\": \"...\"}}\n\n{}", transcript);

    let opts = forge_agent::InvokeOptions::with_timeout(Duration::from_secs(cfg.timeout));
    let run = match forge_agent::invoke(&vendor, &prompt, &opts) {
        Ok(run) if !run.timed_out => run,
        Ok(_) => {
            println!("[{}] spin-check vendor timed out; continuing", exec_id);
            return Ok(());
        }
        Err(e) => {
            println!("[{}] spin-check vendor error ({}); continuing", exec_id, e);
            return Ok(());
        }
    };
    let Ok(verdict) = serde_json::from_str::<serde_json::Value>(run.reply.trim()) else {
        println!(
            "[{}] spin-check reply was not valid JSON; continuing",
            exec_id
        );
        return Ok(());
    };
    let progressing = verdict
        .get("progressing")
        .and_then(|p| p.as_bool())
        .unwrap_or(true);
    if !progressing {
        let reason = verdict
            .get("reason")
            .and_then(|r| r.as_str())
            .unwrap_or("judged not progressing")
            .to_string();
        println!("[{}] halted by spin-check: {}", exec_id, reason);
        db.flow_set_halted(exec_id, HaltReason::JudgedStalled { reason });
        if let Err(save) = db.save(db_path) {
            return Err(RunError::NotSaved {
                message: format!(
                    "[{}] halted by the spin-check, but the halt did not reach {}: {}. \
                     Until it does, the next run resumes an execution already judged stuck.",
                    exec_id,
                    db_path.display(),
                    save
                ),
                code: db.last_save_outcome().failure_exit_code(),
            });
        }
    }
    Ok(())
}
