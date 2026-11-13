pub mod conditions;
pub mod convert;
pub mod discovery;
pub mod driver;
pub mod fan_out;
pub mod file_log;
pub mod gate;
pub mod jobs;
pub mod parse;
#[cfg(test)]
mod parse_binding_tests;
pub mod ports;
pub mod scheduler;
pub mod types;

// The typed `${{ }}` grammar and its versioned-flow application moved to
// `forge-flow-model`; these re-exports keep `forge_flow::expr` and the crate's
// own `crate::expr` / `crate::versioned` paths resolving.
pub use forge_flow_model::expr;
pub use forge_flow_model::json_reply;
pub(crate) use forge_flow_model::versioned;
pub use forge_flow_model::{event_log, reduce, spend};

pub use conditions::{check_condition, evaluate_condition};
pub use driver::{Current, Driver, DriverError, Ended, PendingWork, RunReport, Start};
pub use fan_out::{run_commands, run_jobs, Enter, FanOutEnd, JobHost, MemLog, NoPrompt};
pub use file_log::FileLog;
pub use forge_flow_model::fan_out::replay as replay_jobs;
pub use forge_flow_model::job_sched::{
    Admission, ArtifactBinding, JobConclusion, JobReport, JobRunState, JobScheduler, JobState,
    WorkflowResult,
};
pub use forge_flow_model::jobs::{
    expand_matrix, ArtifactInput, ExpandedJob, JobGraph, JobSpec, JobWorkflow, MATRIX_CAP,
};
pub use jobs::{is_job_workflow, parse_job_workflow};
pub use parse::{action_shim, parse_flow_yaml, parse_flow_yaml_named, SUPPORTED_FORMAT_VERSIONS};
pub use ports::{LogStore, PortCall, PortReply, PromptPort, RunPort, SendingLog};
pub use scheduler::{labels_satisfied, unsatisfiable_steps};
pub use types::{
    Flow, FlowBranch, FlowExpect, FlowMode, FlowStep, FlowTrigger, FlowVariable, RegisteredFlow,
    StepConclusion, StepKind, StepOutcome, StepStatus, WorktreeAccess,
};

use serde_json::Value;

pub fn evaluate_condition_on(response: &Value, branches: &[FlowBranch]) -> Option<String> {
    evaluate_condition_on_outcome(&StepOutcome::success(response.clone()), branches)
}

/// The branch picker over a whole outcome, so `success()`, `failure()` and
/// `always()` work in a `branches:` condition here exactly as they do in
/// `forge-flow-model`'s router.
pub fn evaluate_condition_on_outcome(
    outcome: &StepOutcome,
    branches: &[FlowBranch],
) -> Option<String> {
    for branch in branches {
        if forge_flow_model::conditions::evaluate_condition_on_outcome(&branch.condition, outcome) {
            return Some(branch.goto.clone());
        }
    }
    None
}
