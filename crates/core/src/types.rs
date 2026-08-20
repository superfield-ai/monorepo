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
    /// What the CI command last printed, truncated.
    ///
    /// Kept so a failure can be handed back to the agent that caused it.
    /// Without this the loop re-prompts a stalled feature with byte-identical
    /// text: the agent never learns that its last attempt failed, or why.
    #[serde(default)]
    pub ci_output: Option<String>,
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

// --- Sandbox types ---

/// How agents are confined while they work.
///
/// A working directory says where an agent *starts*; it has a shell and can
/// write anywhere it has permission to. Confinement has to come from the OS, so
/// the vendor runs inside a container.
///
/// Docker is the only mechanism, deliberately. This project already runs CI and
/// compliance commands in containers, so it is the convention here, and one
/// mechanism that is actually exercised beats several that are not.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SandboxConfig {
    /// Image the agent runs in. It must contain the agent CLI — a
    /// host-installed binary will not run inside a stock image. Empty means no
    /// sandbox is configured.
    pub image: String,
    /// Extra flags for `docker run`, inserted before the image. Use for
    /// resource limits, `--network none`, and the like.
    pub docker_args: Vec<String>,
    /// Environment variable **names** forwarded from the host into the
    /// container — how an agent receives its credentials.
    ///
    /// Names only, never values: `docker run -e NAME` passes the host's value
    /// at run time, so the secret is read from the caller's environment and
    /// never written into the database.
    #[serde(default)]
    pub env: Vec<String>,
}

impl SandboxConfig {
    pub fn is_configured(&self) -> bool {
        !self.image.is_empty()
    }
}

// --- Agent vendor types ---

/// How a vendor CLI receives its prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptDelivery {
    /// Substituted into the argument list wherever `{prompt}` appears.
    ///
    /// Safe for arbitrary text: arguments are passed to `execve` directly, with
    /// no shell, so quotes, newlines, and metacharacters need no escaping.
    Arg,
    /// Written to the process's stdin, which is then closed.
    Stdin,
}

/// How to recover the agent's reply from a vendor's stdout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VendorOutput {
    /// Stdout is the reply, verbatim.
    Text,
    /// Stdout is a JSON object; the reply is this top-level field.
    JsonField(String),
}

/// A headless agent CLI that the harness can spawn.
///
/// Vendors are user-defined rather than hardcoded, matching how the CI command
/// is configured — so a new agent CLI needs a registration, not a code change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisteredVendor {
    pub id: String,
    /// Executable to spawn, resolved on `PATH` unless it contains a separator.
    pub binary: String,
    /// Arguments; the literal `{prompt}` is replaced under `PromptDelivery::Arg`.
    pub args: Vec<String>,
    pub prompt_delivery: PromptDelivery,
    pub output: VendorOutput,
    /// Top-level JSON boolean meaning "this run failed", checked in addition to
    /// the exit code. Some agent CLIs report failures in-band while still
    /// exiting 0; without this their error text would be fed into a flow as if
    /// it were a model reply.
    #[serde(default)]
    pub error_field: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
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
