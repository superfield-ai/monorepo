use serde::{Deserialize, Serialize};

use crate::model::{FeatureKind, FeatureStatus, GateVerdict};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Feature {
    pub id: String,
    pub problem: String,
    pub branch_name: String,
    pub status: FeatureStatus,
    pub acceptance_criteria: Vec<String>,
    pub test_plan: Vec<String>,
    pub agent_handoff: String,

    pub dependencies: Vec<String>,
    pub parallel_safe: bool,
    pub parallel_group: Option<String>,
    pub kind: FeatureKind,
    pub risk: u8,
    pub expected_touchpoints: Vec<String>,
    pub test_surfaces: Vec<String>,

    pub branch_sha: Option<String>,
    pub draft: bool,
    pub mergeable: bool,
    pub branch_behind: bool,
    pub adhoc: bool,
    pub bumped_now: bool,

    pub ci_checks_green: bool,
    pub ci_tests_collected: u32,
    pub ci_tests_executed: u32,

    pub compliance_verdict: GateVerdict,
    pub compliance_head_sha: Option<String>,
    pub review_verdict: GateVerdict,
    pub review_head_sha: Option<String>,
    pub spec_quality: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParallelGroup {
    pub name: String,
    pub feature_ids: Vec<String>,
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Phase {
    pub id: String,
    pub name: String,
    pub goal: String,
    pub feature_ids: Vec<String>,
    pub release_id: Option<String>,
    pub depends_on: Vec<String>,
    pub parallelizable: bool,
    pub serialization_reason: Option<String>,
    pub parallel_groups: Vec<ParallelGroup>,
    pub scout_feature_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Release {
    pub id: String,
    pub phase_ids: Vec<String>,
}

pub fn phase_status_label(done: bool, blocked: bool) -> &'static str {
    if done {
        "DONE"
    } else if blocked {
        "BLOCKED"
    } else {
        "OPEN"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectRecord {
    pub feature_id: String,
    pub branch_sha: String,
    pub timestamp: u64,
}

// --- Flow control types ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowStep {
    pub id: String,
    pub prompt: String,
    pub expect: FlowExpect,
    pub branches: Vec<FlowBranch>,
    pub default: Option<String>,
    pub output: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum FlowExpect {
    #[serde(rename = "json")]
    Json,
    #[serde(rename = "text")]
    Text,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowBranch {
    pub condition: String,
    pub goto: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowVariable {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowExecutedStep {
    pub step_id: String,
    pub response: String,
    /// Raw JSON text of the parsed response, for audit only. Stored as a string
    /// rather than `serde_json::Value` because `Value` deserializes via
    /// `deserialize_any`, which bincode cannot support — persisting one makes
    /// the whole database undecodable on the next load.
    pub parsed: Option<String>,
    pub variables: Vec<FlowVariable>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowState {
    pub current_step: String,
    pub variables: HashMap<String, String>,
    pub executed: Vec<FlowExecutedStep>,
    pub done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisteredFlow {
    pub id: String,
    pub name: String,
    pub steps: Vec<FlowStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowExecution {
    pub flow_id: String,
    pub state: FlowState,
}

// --- Skill types ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub body: String,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisteredSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub body: String,
    pub tags: Vec<String>,
    pub created_at: u64,
    pub updated_at: u64,
}

/// A skill referenced from a flow step prompt.
/// When a flow step's prompt contains `@skill:<id>`, the skill body
/// is injected at that position.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillReference {
    pub id: String,
    pub description: String,
}
