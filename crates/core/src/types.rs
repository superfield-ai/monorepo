use serde::{Deserialize, Serialize};

use crate::model::{FeatureKind, FeatureStatus, GateVerdict};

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

    pub pr_number: Option<u32>,
    pub pr_head_sha: Option<String>,
    pub pr_is_draft: bool,
    pub pr_mergeable: bool,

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
