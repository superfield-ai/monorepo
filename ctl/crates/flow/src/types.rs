use serde::{Deserialize, Serialize};

// The flow data model is `forge-flow-model`'s, re-exported rather than
// redeclared here (and re-exported by `forge-core` too). A second copy of a
// type is how this crate ended up with a second copy of the condition
// evaluator, and that cost a precedence bug that survived in both — see
// `crate::conditions`. `forge_flow::FlowStep` and `forge_core::FlowStep` are now
// one type, so the old `From<FlowStep> for forge_core::FlowStep` conversion is
// the identity and no longer exists as a separate impl.
pub use forge_flow_model::types::{
    CacheMount, Flow, FlowBranch, FlowExpect, FlowMode, FlowStep, FlowTrigger, FlowVariable,
    StepConclusion, StepKind, StepOutcome, StepStatus, WorktreeAccess,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowExecutedStep {
    pub step_id: String,
    pub response: String,
    pub parsed: Option<serde_json::Value>,
    pub variables: Vec<FlowVariable>,
    #[serde(default)]
    pub status: StepStatus,
    #[serde(default)]
    pub conclusion: StepConclusion,
    #[serde(default)]
    pub started_at: Option<u64>,
    #[serde(default)]
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub node: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowState {
    pub current_step: String,
    pub variables: std::collections::HashMap<String, String>,
    pub executed: Vec<FlowExecutedStep>,
    pub done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisteredFlow {
    pub id: String,
    pub name: String,
    pub steps: Vec<FlowStep>,
}
