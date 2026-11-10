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

use forge_core::Database;
#[cfg(test)]
use forge_core::HaltReason;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::ContextSettings;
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
pub use forge_core::flow_run::FlowRunError as RunError;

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
    /// The unconfined permit for `run:` steps with no container. Set only by
    /// the hidden `--debug-no-sandbox` of `work`, `loop`, and `flow auto`.
    pub allow_unconfined: bool,
}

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

fn run_shared_at_depth(
    db: &mut Database, db_path: &Path, exec_id: &str, root_exec_id: &str, cfg: &RunConfig, depth: u32,
) -> Result<(), RunError> {
    let job = crate::drive::Job {
        db_path,
        cfg,
        exec_id,
        root_exec_id,
        depth,
        feature: None,
        style: crate::drive::Style::Plain,
        save: true,
        unanswered: None,
    };
    match crate::drive::drive(db, &job) {
        crate::drive::Driven::Over(ended) => {
            if let forge_flow::Ended::StepLimit { max } = ended {
                println!("[{}] stopped at the --max-steps limit of {}. Resume with:", exec_id, max);
                println!("  workctl flow auto {} --vendor {}", exec_id, cfg.vendor_id);
            }
            Ok(())
        }
        crate::drive::Driven::Failed(failure) => Err(failure.into_run_error(db, db_path, exec_id)),
    }
}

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

pub(crate) fn resolve_flow_references_at_depth(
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
pub(crate) fn interpolate_target(prompt: &str, target: Option<&TargetContext>) -> Result<String, RunError> {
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
#[cfg(test)]
pub(crate) fn maybe_spin_check(
    db: &mut Database,
    db_path: &Path,
    exec_id: &str,
    cfg: &RunConfig,
) -> Result<(), RunError> {
    let Some(reason) = spin_verdict(db, exec_id, cfg) else {
        return Ok(());
    };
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
    Ok(())
}

/// The spin check's judgement of `exec_id`: `Some(reason)` when the judge found
/// the execution stuck. It writes nothing. The driver records the halt, so a
/// halt reaches the record the same way for every loop.
pub(crate) fn spin_verdict(db: &Database, exec_id: &str, cfg: &RunConfig) -> Option<String> {
    let exec = db.flow_executions.get(exec_id)?;
    let spin = exec.spin_check.clone()?;
    if spin.every_n_steps == 0 {
        return None;
    }
    let done_steps = exec.state.executed.len() as u32;
    if done_steps == 0 || !done_steps.is_multiple_of(spin.every_n_steps) {
        return None;
    }
    let Some(vendor) = db.vendor_get(&spin.vendor_id).cloned() else {
        println!(
            "[{}] spin-check vendor {} not found; skipping check",
            exec_id, spin.vendor_id
        );
        return None;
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
            return None;
        }
        Err(e) => {
            println!("[{}] spin-check vendor error ({}); continuing", exec_id, e);
            return None;
        }
    };
    let Ok(verdict) = serde_json::from_str::<serde_json::Value>(run.reply.trim()) else {
        println!(
            "[{}] spin-check reply was not valid JSON; continuing",
            exec_id
        );
        return None;
    };
    let progressing = verdict
        .get("progressing")
        .and_then(|p| p.as_bool())
        .unwrap_or(true);
    if progressing {
        return None;
    }
    let reason = verdict
        .get("reason")
        .and_then(|r| r.as_str())
        .unwrap_or("judged not progressing")
        .to_string();
    println!("[{}] halted by spin-check: {}", exec_id, reason);
    Some(reason)
}
