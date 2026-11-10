//! Executes the steps that are not a model call: `run:` and `wait:`.
//!
//! One implementation for every loop that drives a flow. `flow auto`
//! (`flow_engine`), `workctl work` (`feature_flow`) and the parallel batch
//! (`governance`) each walk an execution step by step, and each used to decide
//! alone what a non-prompt step meant. Only `flow_engine` ran a `run:` step, so
//! `workctl work` handed a precheck's empty prompt to the agent. They now ask
//! [`execute`], which returns the step's reply for the caller to advance on.
//!
//! Both kinds are exactly-once. The reply is recorded under the step's
//! invocation key before the flow advances, and a later visit of the same
//! ordinal reuses it instead of running the commands or waiting again.

use crate::{round_outcome, vendor_policy};
use forge_ci::exec::RunExecutor;
use forge_core::step::{StepExecutor, StepRequest};
use forge_core::{Database, Feature, FlowStep, StepKind};
use std::path::Path;
use std::time::Duration;

/// How often a `wait:` step reads the plan store for the CI result.
pub const WAIT_POLL: Duration = Duration::from_secs(15);

/// What one non-prompt step needs from the loop that reached it.
pub struct ToolCtx<'a> {
    pub exec_id: &'a str,
    /// The step's ordinal in the execution: how many steps are recorded, plus
    /// one. It survives a restart, which is why it keys the recorded reply.
    pub visit: u32,
    pub cwd: Option<&'a Path>,
    /// The feature a `wait: ci` step watches. `None` outside `workctl work`.
    pub feature: Option<&'a Feature>,
    pub verbose: bool,
    pub poll: Duration,
    /// Asked between polls: true ends the wait without a result.
    pub stop: &'a dyn Fn() -> bool,
    /// The unconfined permit: a `run:` step with no container may run on the
    /// host. False unless the person at the terminal passed the hidden
    /// `--debug-no-sandbox` to `work`, `loop`, or `flow auto`.
    pub allow_unconfined: bool,
}

/// Run a `run:` or `wait:` step and return its reply, the outcome object as JSON.
pub fn execute(db: &Database, db_path: &Path, step: &FlowStep, ctx: &ToolCtx) -> Result<String, String> {
    match step.kind() {
        StepKind::Run => run_commands(db, db_path, step, ctx),
        StepKind::Wait => wait_for_ci(db_path, step, ctx),
        StepKind::Prompt => Err(format!("step {} is a prompt step, not a tool step", step.id)),
    }
}

fn run_commands(db: &Database, db_path: &Path, step: &FlowStep, ctx: &ToolCtx) -> Result<String, String> {
    println!("\n=== [{}] step {} (run) ===", ctx.exec_id, step.id);
    // If this visit's commands already ran and the record outlived whatever
    // stopped the flow from advancing on it, the recorded outcome is reused,
    // never the commands.
    let request = vendor_policy::run_step_request(ctx.exec_id, step, ctx.visit);
    if let Some(reply) = vendor_policy::recover_run_step(db_path, &request) {
        match unconfined_refusal_in(&reply) {
            // A refused step stays refused: it is not run on a second visit.
            // Only the permit lets a later run past a recorded refusal, and
            // then the step runs and its outcome replaces the refusal.
            Some(refusal) if !ctx.allow_unconfined => {
                println!("outcome (recovered, refused, not re-run): {}", crate::first_line(&refusal, 100));
                return Err(format!("[{}] {}", ctx.exec_id, refusal));
            }
            Some(_) => {}
            None => {
                println!("outcome (recovered, not re-run): {}", crate::first_line(&reply, 100));
                return Ok(reply);
            }
        }
    }
    // Where this node's flowd listens. A step with no `container:` never
    // touches flowd: the executor refuses it before any socket is opened,
    // unless the permit is set (`crates/ci/src/exec.rs`'s module doc).
    let flowd_socket = db.config().flowd_socket.value.clone();
    let outcome = RunExecutor.execute(
        &StepRequest::new(step).in_dir(ctx.cwd).with_flowd_socket(&flowd_socket).allow_unconfined(ctx.allow_unconfined),
    )?;
    let reply = serde_json::to_string(&outcome.value)
        .map_err(|e| format!("[{}] step {}: its outcome would not serialise: {}", ctx.exec_id, step.id, e))?;
    if ctx.verbose {
        println!("--- outcome ---\n{}", reply);
    } else {
        println!("outcome: {}", crate::first_line(&reply, 100));
    }
    // Recorded before the loop advances and saves: the commands have run, so
    // from here on the only acceptable failure is "recorded but not advanced".
    vendor_policy::record_run_step(db_path, &request, &reply, crate::now_secs()).map_err(|e| {
        format!("[{}] step {} ran, but its outcome could not be recorded for exactly-once recovery: {}", ctx.exec_id, step.id, e)
    })?;
    // A refusal is a conclusion (R8), recorded above so it is not retried. It
    // also ends the run with an error, so the flow does not route on it and the
    // process exits non-zero.
    if let Some(refusal) = unconfined_refusal_in(&reply) {
        return Err(format!("[{}] {}", ctx.exec_id, refusal));
    }
    Ok(reply)
}

/// The unconfined refusal text inside a recorded `run:` outcome, if that is
/// what the outcome is.
fn unconfined_refusal_in(reply: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(reply).ok()?;
    let stderr = value.get("stderr")?.as_str()?;
    (value.get("success") == Some(&serde_json::Value::Bool(false)) && forge_ci::exec::is_unconfined_refusal(stderr))
        .then(|| stderr.to_string())
}

/// The CI verdict a feature carries for `sha`, if there is one to read.
///
/// `None` while no run has recorded a verdict for exactly that sha, and while a
/// run for it is still executing. `interrupted` is its own word: a run killed
/// before it could report is neither green nor red.
pub fn ci_result(feature: &Feature, sha: &str) -> Option<&'static str> {
    if feature.ci_head_sha.as_deref() != Some(sha) || feature.ci_run_active() {
        return None;
    }
    Some(if feature.ci_interrupted {
        "interrupted"
    } else if feature.ci_checks_green {
        "green"
    } else {
        "red"
    })
}

/// Block until the plan store records a CI result for the feature's branch
/// head, or the step's `timeout-minutes` pass.
///
/// The wait reads the store, not this process's memory: `forgectl run-ci`
/// writes the verdict from another process, and a restarted workctl reads the
/// same file. The wait's start is recorded under the step's invocation key
/// before the first poll, so a restart resumes the original deadline and does
/// not grant a fresh one. The reply is
/// `{result, success, sha, waited_seconds, ci_output}` with `result` one of
/// `green`, `red`, `interrupted`, `timeout`. Only `green` is `success`.
fn wait_for_ci(db_path: &Path, step: &FlowStep, ctx: &ToolCtx) -> Result<String, String> {
    println!("\n=== [{}] step {} (wait: ci) ===", ctx.exec_id, step.id);
    let request = vendor_policy::run_step_request(ctx.exec_id, step, ctx.visit);
    if let Some(reply) = vendor_policy::recover_run_step(db_path, &request) {
        println!("outcome (recovered, not waited for again): {}", crate::first_line(&reply, 100));
        return Ok(reply);
    }
    let feature = ctx.feature.ok_or_else(|| {
        format!("[{}] step {}: wait: ci needs a feature to watch — run the flow with `workctl work --feature <id>`", ctx.exec_id, step.id)
    })?;
    let sha = round_outcome::branch_head(ctx.cwd, &feature.branch_name).ok_or_else(|| {
        format!("[{}] step {}: no branch '{}' at the worktree, so there is no sha to wait for", ctx.exec_id, step.id, feature.branch_name)
    })?;
    let timeout = step.timeout_minutes.unwrap_or(0) * 60;
    let started = vendor_policy::begin_wait(db_path, &request, crate::now_secs())?;
    println!("waiting for CI on {} at {} (until {}s after {})", feature.id, &sha[..sha.len().min(12)], timeout, started);
    let mut ci_output = None;
    let result = loop {
        if (ctx.stop)() {
            return Err(format!(
                "[{}] stopped while waiting for CI on step {}; the wait is recorded, so `workctl flow auto {}` resumes it with its original deadline",
                ctx.exec_id, step.id, ctx.exec_id
            ));
        }
        match Database::load(db_path) {
            Ok(fresh) => {
                if let Some(seen) = fresh.features.get(&feature.id) {
                    if let Some(result) = ci_result(seen, &sha) {
                        ci_output = seen.ci_output.clone();
                        break result;
                    }
                }
            }
            // The store can be mid-write. The next poll reads it again.
            Err(e) => eprintln!("[{}] step {}: could not read the plan store ({}); retrying", ctx.exec_id, step.id, e),
        }
        let now = crate::now_secs();
        if now >= started + timeout {
            break "timeout";
        }
        std::thread::sleep(ctx.poll.min(Duration::from_secs(started + timeout - now)));
    };
    let waited = crate::now_secs().saturating_sub(started);
    let reply = serde_json::json!({
        "result": result,
        "success": result == "green",
        "sha": sha,
        "waited_seconds": waited,
        "ci_output": ci_output.map(|o| o.chars().take(2000).collect::<String>()),
    })
    .to_string();
    println!("CI result: {} after {}s", result, waited);
    vendor_policy::record_run_step(db_path, &request, &reply, crate::now_secs())
        .map_err(|e| format!("[{}] step {} waited, but its result could not be recorded for exactly-once recovery: {}", ctx.exec_id, step.id, e))?;
    Ok(reply)
}
