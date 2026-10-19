//! Normalized, versioned context-operation plans (`architecture.md` §7.1).
//!
//! contextctl compiles a registered definition into this shape; flowd
//! persists it and runs it. The plan is data: step kinds, inputs, outputs,
//! dependency order, executor capability and every budget §7.1 lists. A
//! sequential dependency chain is the only supported shape today; anything
//! else — fan-out, fan-in, a step that needs a later step, more than one
//! concurrent step — is rejected here, before admission, by name.
//! Readiness is computed with the shared flow engine's `ready_among`, not a
//! second scheduler.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const PLAN_FORMAT_VERSION: u32 = 1;

/// Step kinds the runtime knows how to lease to an executor. Vendor and
/// model logic live behind the executor; the runtime sees a kind and a
/// budget.
pub const SUPPORTED_STEP_KINDS: &[&str] = &[
    "retrieval",
    "compaction",
    "update",
    "distillation",
    "challenge",
    "validation",
];

/// Which separate capacity reservation an operation draws on (§7.2: "source
/// capture, interactive reads and bulk gardening have separate resource
/// reservations to avoid maintenance starving reads").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityPool {
    Capture,
    Reads,
    Maintenance,
}

/// Every budget §7.1 requires a plan to declare; zero is not "unbounded", it
/// is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepBudget {
    pub wall_time_secs: u64,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub tokens: u64,
    pub model_calls: u64,
    pub cost_units: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryPolicy {
    /// Attempts in total, the first included; at least one.
    pub max_attempts: u32,
    pub backoff_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationBehavior {
    /// Stop the running step's executor and record cleanup disposition.
    Terminate,
    /// Let the running step finish, then refuse further steps.
    DrainStep,
}

/// One step of the authored definition, before normalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepDefinition {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub outputs: Vec<String>,
    /// Step ids this one depends on; a sequential plan names at most the
    /// previous step.
    #[serde(default)]
    pub needs: Vec<String>,
    pub executor_capability: String,
    pub budget: StepBudget,
}

/// A registered, versioned operation definition as contextctl submits it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationDefinition {
    pub definition_id: String,
    pub definition_revision: String,
    pub steps: Vec<StepDefinition>,
    /// Steps that may run at once. Only `1` is supported.
    pub concurrency: u32,
    pub retry: RetryPolicy,
    /// Absolute unix deadline for the whole operation.
    pub deadline_at: u64,
    pub cancellation: CancellationBehavior,
}

/// A normalized step: validated, with its one predecessor made explicit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub kind: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub needs: Vec<String>,
    pub executor_capability: String,
    pub budget: StepBudget,
}

/// The persisted plan. `plan_digest` is the identity of this exact content;
/// a record names it so a later rewrite of the definition cannot change an
/// operation already admitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationPlan {
    pub format_version: u32,
    pub definition_id: String,
    pub definition_revision: String,
    pub steps: Vec<PlanStep>,
    pub concurrency: u32,
    pub retry: RetryPolicy,
    pub deadline_at: u64,
    pub cancellation: CancellationBehavior,
    pub plan_digest: String,
}

/// Why a definition is not a plan this runtime admits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanRejection {
    NoSteps,
    DuplicateStep(String),
    UnsupportedStepKind {
        step: String,
        kind: String,
    },
    /// Fan-out, fan-in or any dependency shape other than "the previous step".
    UnsupportedFanOut {
        step: String,
        needs: Vec<String>,
    },
    UnknownDependency {
        step: String,
        needs: String,
    },
    ConcurrencyUnsupported(u32),
    ZeroBudget {
        step: String,
        field: &'static str,
    },
    NoRetryAttempts,
    MissingDeadline,
    EmptyIdentity(&'static str),
    EmptyCapability(String),
}

impl std::fmt::Display for PlanRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanRejection::NoSteps => write!(f, "a plan needs at least one step"),
            PlanRejection::DuplicateStep(id) => write!(f, "step id {id:?} appears twice"),
            PlanRejection::UnsupportedStepKind { step, kind } => write!(
                f,
                "step {step:?} has kind {kind:?}; this runtime supports {}",
                SUPPORTED_STEP_KINDS.join(", ")
            ),
            PlanRejection::UnsupportedFanOut { step, needs } => write!(
                f,
                "step {step:?} needs {needs:?}: only a sequential chain is supported (each step needs exactly the step before it); fan-out and fan-in are capability-negotiated and not available"
            ),
            PlanRejection::UnknownDependency { step, needs } => {
                write!(f, "step {step:?} needs unknown step {needs:?}")
            }
            PlanRejection::ConcurrencyUnsupported(n) => {
                write!(f, "concurrency {n} is not supported; only 1")
            }
            PlanRejection::ZeroBudget { step, field } => {
                write!(f, "step {step:?} declares a zero {field} budget; every budget is a bound")
            }
            PlanRejection::NoRetryAttempts => write!(f, "retry.max_attempts must be at least 1"),
            PlanRejection::MissingDeadline => write!(f, "deadline_at must be set"),
            PlanRejection::EmptyIdentity(what) => write!(f, "{what} is empty"),
            PlanRejection::EmptyCapability(step) => {
                write!(f, "step {step:?} names no executor capability")
            }
        }
    }
}

impl std::error::Error for PlanRejection {}

/// Normalize a definition into a plan, refusing what the runtime cannot run.
pub fn normalize(def: &OperationDefinition) -> Result<OperationPlan, PlanRejection> {
    if def.definition_id.trim().is_empty() {
        return Err(PlanRejection::EmptyIdentity("definition_id"));
    }
    if def.definition_revision.trim().is_empty() {
        return Err(PlanRejection::EmptyIdentity("definition_revision"));
    }
    if def.steps.is_empty() {
        return Err(PlanRejection::NoSteps);
    }
    if def.concurrency != 1 {
        return Err(PlanRejection::ConcurrencyUnsupported(def.concurrency));
    }
    if def.retry.max_attempts == 0 {
        return Err(PlanRejection::NoRetryAttempts);
    }
    if def.deadline_at == 0 {
        return Err(PlanRejection::MissingDeadline);
    }
    let mut seen = HashSet::new();
    let mut steps = Vec::with_capacity(def.steps.len());
    for (index, step) in def.steps.iter().enumerate() {
        if step.id.trim().is_empty() {
            return Err(PlanRejection::EmptyIdentity("step id"));
        }
        if !seen.insert(step.id.clone()) {
            return Err(PlanRejection::DuplicateStep(step.id.clone()));
        }
        if !SUPPORTED_STEP_KINDS.contains(&step.kind.as_str()) {
            return Err(PlanRejection::UnsupportedStepKind {
                step: step.id.clone(),
                kind: step.kind.clone(),
            });
        }
        if step.executor_capability.trim().is_empty() {
            return Err(PlanRejection::EmptyCapability(step.id.clone()));
        }
        for (field, value) in [
            ("wall_time_secs", step.budget.wall_time_secs),
            ("input_bytes", step.budget.input_bytes),
            ("output_bytes", step.budget.output_bytes),
            ("tokens", step.budget.tokens),
            ("model_calls", step.budget.model_calls),
            ("cost_units", step.budget.cost_units),
        ] {
            if value == 0 {
                return Err(PlanRejection::ZeroBudget {
                    step: step.id.clone(),
                    field,
                });
            }
        }
        // The only admissible dependency shape: the previous step, or
        // nothing for the first. Named needs are checked against it.
        let previous = index.checked_sub(1).map(|i| def.steps[i].id.clone());
        for need in &step.needs {
            if !def.steps.iter().any(|s| s.id == *need) {
                return Err(PlanRejection::UnknownDependency {
                    step: step.id.clone(),
                    needs: need.clone(),
                });
            }
        }
        let expected: Vec<String> = previous.iter().cloned().collect();
        if !step.needs.is_empty() && step.needs != expected {
            return Err(PlanRejection::UnsupportedFanOut {
                step: step.id.clone(),
                needs: step.needs.clone(),
            });
        }
        steps.push(PlanStep {
            id: step.id.clone(),
            kind: step.kind.clone(),
            inputs: step.inputs.clone(),
            outputs: step.outputs.clone(),
            needs: expected,
            executor_capability: step.executor_capability.clone(),
            budget: step.budget.clone(),
        });
    }
    let mut plan = OperationPlan {
        format_version: PLAN_FORMAT_VERSION,
        definition_id: def.definition_id.clone(),
        definition_revision: def.definition_revision.clone(),
        steps,
        concurrency: 1,
        retry: def.retry.clone(),
        deadline_at: def.deadline_at,
        cancellation: def.cancellation,
        plan_digest: String::new(),
    };
    plan.plan_digest = digest_of(&plan);
    Ok(plan)
}

fn digest_of(plan: &OperationPlan) -> String {
    let mut bare = plan.clone();
    bare.plan_digest = String::new();
    let bytes = serde_json::to_vec(&bare).unwrap_or_default();
    let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

impl OperationPlan {
    /// The next step to run after `done`, by the shared flow engine's
    /// readiness rule over the plan's dependency edges. `None` when every
    /// step is done.
    pub fn next_step(&self, done: &HashSet<String>) -> Option<&PlanStep> {
        let edges: HashMap<String, Vec<String>> = self
            .steps
            .iter()
            .map(|s| (s.id.clone(), s.needs.clone()))
            .collect();
        let ready = forge_flow_model::transitions::ready_among(&edges, done);
        // A sequential chain has at most one ready step; pick it in plan order.
        self.steps.iter().find(|s| ready.contains(&s.id))
    }

    pub fn step(&self, id: &str) -> Option<&PlanStep> {
        self.steps.iter().find(|s| s.id == id)
    }
}
