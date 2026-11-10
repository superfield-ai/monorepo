//! The `Database`-bound step loop. It left `forge-flow` (design step 10) so that crate needs no
//! `forge-core`: a loop over a whole `Database` is the ledger's, not the neutral engine's.
//! `forge_flow::Driver` is the engine now. This loop stays declared once for `StepRunner` and for
//! `FlowRunError`, which workctl uses as its `RunError`.

use crate::{Database, FlowStep as RegisteredFlowStep, HaltReason, Spend};
use std::path::Path;

/// The outcome an embedding supplies after executing the current step.  The
/// shared engine owns the resulting advance, routing and persistence; an
/// embedding owns only the effectful part of producing this reply.
pub struct StepReply {
    pub reply: String,
    pub spend: Spend,
    /// The diagnostic owed if the shared state machine cannot accept this
    /// reply. A run outcome and a model reply fail differently.
    pub advance_error: String,
    /// The consequence of retrying after a persistence failure.
    pub rerun_warning: String,
    /// Model-only observation hooks (such as workctl's spin check) must not
    /// run after a deterministic `run:` step.
    pub spin_check: bool,
}

/// Context held by the shared engine while one step is being executed.
pub struct StepContext<'a> {
    pub db: &'a mut Database,
    pub db_path: &'a Path,
    pub exec_id: &'a str,
    pub root_exec_id: &'a str,
    pub step_number: u32,
}

/// Errors which have a distinct recovery contract for a flow caller.
#[derive(Debug)]
pub enum FlowRunError {
    CouldNotAdvance(String),
    NotSaved { message: String, code: i32 },
    Other(String),
}

impl FlowRunError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::NotSaved { code, .. } => *code,
            Self::CouldNotAdvance(_) | Self::Other(_) => crate::exit::EXIT_FAILED,
        }
    }
}

impl std::fmt::Display for FlowRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CouldNotAdvance(message)
            | Self::Other(message)
            | Self::NotSaved { message, .. } => message.fmt(f),
        }
    }
}

impl From<String> for FlowRunError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// The application-specific, effectful half of a flow run.  `workctl` plugs
/// its prompt/vendor executor in here; a CI caller can supply a run-only
/// executor without teaching the shared engine about either application.
pub trait StepRunner {
    /// Produce the reply for `step`. `prompt` has already had flow variables
    /// interpolated by the shared database model.
    fn run_step(
        &mut self,
        context: StepContext<'_>,
        step: &RegisteredFlowStep,
        prompt: &str,
    ) -> Result<StepReply, FlowRunError>;

    /// A soft, application-provided post-step observation (workctl's
    /// spin-check). It runs only after a persisted, still-running step.
    fn after_advance(
        &mut self,
        _db: &mut Database,
        _db_path: &Path,
        _exec_id: &str,
    ) -> Result<(), FlowRunError> {
        Ok(())
    }

    /// Preserve an embedding's user-facing max-step continuation guidance.
    fn max_steps_reached(&mut self, _exec_id: &str, _max_steps: u32) {}
}

/// Drive a persisted execution. This is deliberately the one loop which
/// checks the root budget, records spend, advances/routs the state and saves
/// it, so embeddings cannot grow subtly different flow engines.
pub fn run_to_completion(
    db: &mut Database,
    db_path: &Path,
    exec_id: &str,
    root_exec_id: &str,
    max_steps: u32,
    runner: &mut dyn StepRunner,
) -> Result<(), FlowRunError> {
    let mut steps = 0;
    loop {
        let (done, flow_id, step_id) = {
            let exec = db
                .flow_executions
                .get(exec_id)
                .ok_or_else(|| FlowRunError::Other(format!("execution {} not found", exec_id)))?;
            (
                exec.state.done || exec.halted.is_some(),
                exec.flow_id.clone(),
                exec.state.current_step.clone(),
            )
        };
        if done {
            return Ok(());
        }
        if steps >= max_steps {
            runner.max_steps_reached(exec_id, max_steps);
            return Ok(());
        }
        if db.flow_check_budget(root_exec_id).is_err() {
            db.flow_set_halted(exec_id, HaltReason::BudgetExhausted);
            if let Err(save) = db.save(db_path) {
                return Err(FlowRunError::NotSaved {
                    message: format!(
                        "[{}] halted on budget, but the halt did not reach {}: {}. Until it does, resuming this execution will spend past its budget.",
                        exec_id, db_path.display(), save
                    ),
                    code: db.last_save_outcome().failure_exit_code(),
                });
            }
            return Ok(());
        }
        steps += 1;
        let step = db
            .flow_get(&flow_id)
            .and_then(|flow| flow.steps.iter().find(|s| s.id == step_id).cloned())
            .ok_or_else(|| {
                FlowRunError::Other(format!("step {} not found in flow {}", step_id, flow_id))
            })?;
        let prompt = db
            .flow_current_prompt(exec_id)
            .map_err(FlowRunError::Other)?;
        let result = runner.run_step(
            StepContext {
                db,
                db_path,
                exec_id,
                root_exec_id,
                step_number: steps,
            },
            &step,
            &prompt,
        )?;
        if result.spend.tokens > 0 || result.spend.usd > 0.0 {
            db.flow_record_spend(root_exec_id, result.spend);
        }
        if let Err(error) = db.flow_advance(exec_id, &result.reply) {
            if let Err(save) = db.save(db_path) {
                return Err(FlowRunError::NotSaved {
                    message: format!(
                        "[{}] could not advance: {} — and the spend it cost did not reach {}: {}",
                        exec_id,
                        error,
                        db_path.display(),
                        save
                    ),
                    code: db.last_save_outcome().failure_exit_code(),
                });
            }
            return Err(FlowRunError::CouldNotAdvance(format!(
                "[{}] could not advance: {}. {}",
                exec_id, error, result.advance_error
            )));
        }
        save_or_error(
            db,
            db_path,
            format!(
                "[{}] step {} ran, but its result did not reach",
                exec_id, steps
            ),
            &result.rerun_warning,
        )?;
        let still_running = db
            .flow_executions
            .get(exec_id)
            .is_some_and(|e| !e.state.done);
        if still_running && result.spin_check {
            runner.after_advance(db, db_path, exec_id)?;
        }
    }
}

fn save_or_error(
    db: &mut Database,
    path: &Path,
    prefix: String,
    rerun_warning: &str,
) -> Result<(), FlowRunError> {
    db.save(path).map_err(|save| FlowRunError::NotSaved {
        message: format!("{} {}: {}. {}", prefix, path.display(), save, rerun_warning,),
        code: db.last_save_outcome().failure_exit_code(),
    })
}
