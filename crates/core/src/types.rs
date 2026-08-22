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
    /// A commit on trunk that carries this feature's work, once one exists.
    ///
    /// This is the fact that makes merged-ness *derivable* rather than a value
    /// someone wrote down. It had been neither recorded nor derived: three
    /// SCHEMA_VERSION wipes erased the `Merged` status outright, and with
    /// `set-status` accepting only `wontfix` there was no verb left that could
    /// put it back — seven genuinely-merged features read as `proposed` with no
    /// way to correct them.
    ///
    /// Set from git, never by hand, in three ways: `merge-feature` records the
    /// merge commit it just wrote; a sync whose branch is an ancestor of trunk
    /// records that branch head (a fast-forward leaves no merge commit, but the
    /// branch tip is in trunk and is the thing that landed); and for a branch
    /// already deleted, trunk is searched for the `merge: <id>` commit
    /// `merge-feature` wrote, which is reliable because `merge-feature` owns
    /// that subject format.
    #[serde(default)]
    pub merge_commit: Option<String>,
    pub draft: bool,
    pub mergeable: bool,
    pub branch_behind: bool,
    pub adhoc: bool,
    pub bumped_now: bool,

    /// Who currently holds this feature, and when they took it — the lease
    /// that keeps two sessions from being handed the same feature. `None`
    /// means unclaimed; see `CLAIM_LEASE_SECS` for how long a claim holds.
    ///
    /// `#[serde(default)]` on these three (and nowhere else on this struct
    /// gratuitously) is deliberate: it is what lets `fctl import` accept a
    /// JSON export taken before these fields existed — the values default to
    /// unclaimed/unset rather than failing to parse. Bincode's own on-disk
    /// format is unaffected (it is positional, not key-based), so this is
    /// purely about keeping older JSON exports importable.
    #[serde(default)]
    pub claimed_by: Option<String>,
    #[serde(default)]
    pub claimed_at: Option<u64>,

    pub ci_checks_green: bool,
    pub ci_tests_collected: u32,
    pub ci_tests_executed: u32,
    #[serde(default)]
    pub ci_head_sha: Option<String>,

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

/// A child of a `Group`: either a leaf `Feature` or a nested `Group`.
///
/// This is what makes grouping recursive instead of a fixed two-level
/// Release-of-Phases-of-Features shape — see the "generic grouping" proposal
/// in architecture.md.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroupChild {
    Feature(String),
    Group(String),
}

/// How a `Group` decides it's done, evaluated over its direct children.
///
/// A closed enum rather than a user-supplied predicate: forgectl answers
/// "is this ready" deterministically and without a model call, and letting a
/// group attach arbitrary logic to "done" would give that up. If a rule
/// can't be expressed here, it belongs in workctl (inference-aware), not in
/// this inference-agnostic completion check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompletionRule {
    AllChildrenDone,
    AnyChildDone,
    NOfM(u32),
}

/// A node in the plan tree: composed of `Feature`s, other `Group`s, or a mix
/// of both, at any depth. Replaces the old fixed `Release`/`Phase` split —
/// what used to be "a release" is just a `Group` whose children are `Group`s,
/// and "a phase" is a `Group` whose children are `Feature`s.
///
/// There is no stored parent pointer: a group's parent(s) are derived by
/// scanning `Database::groups` for any group whose `children` contains this
/// group's id, rather than maintained as a separate bidirectional link.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    pub name: String,
    pub goal: String,
    pub children: Vec<GroupChild>,
    pub depends_on: Vec<String>,
    pub completion: CompletionRule,
    pub parallelizable: bool,
    pub serialization_reason: Option<String>,
    pub parallel_groups: Vec<ParallelGroup>,
    pub scout_feature_id: Option<String>,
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
    /// rather than `serde_json::Value` because the binary codec this database
    /// used to be written with could not deserialize via `deserialize_any` —
    /// persisting a `Value` made the whole database undecodable on the next
    /// load. The runtime sidecar that holds this now is JSON and has no such
    /// limit, but the field stays a string: widening it is a change to a
    /// persisted type, and nothing needs it.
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

/// A skill is just a flow, referenced by convention: any registered flow can
/// be pointed at from another flow's step via `@skill:<id>`, which nest-runs
/// it and splices in its final output (see `workctl`'s flow_engine). There is
/// no separate skill type or table.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisteredFlow {
    pub id: String,
    pub name: String,
    /// Always the *live* version's steps — kept in sync by `flow_apply_version`
    /// whenever a version becomes `Live`. A `Pending` draft never touches this,
    /// which is what makes "the run path only ever sees the live version" true
    /// by construction rather than by an added check.
    pub steps: Vec<FlowStep>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Default vendor for this flow when nest-run via `@skill:<id>`. `None`
    /// inherits whatever vendor the referencing execution is already using.
    #[serde(default)]
    pub vendor: Option<String>,
    /// Raw YAML source of the live version, verbatim. Retained so a flow can be
    /// viewed and re-registered byte-for-byte — the parsed `steps` above lose
    /// comments, formatting, and anything the schema doesn't model.
    #[serde(default)]
    pub raw_yaml: String,
    #[serde(default)]
    pub live_version: u32,
    #[serde(default)]
    pub versions: Vec<FlowVersion>,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VersionStatus {
    /// Served by the run path (flow_start/current_prompt/advance, and by
    /// anything nest-running this flow as a skill reference).
    Live,
    /// Proposed, not yet approved. Never served by the run path.
    Pending,
    /// Was Live once; replaced by a later Live version. Kept for rollback.
    Superseded,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum VersionOrigin {
    Human,
    Rewrite { vendor_id: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowVersion {
    pub version: u32,
    pub raw_yaml: String,
    /// Parsed cache of `raw_yaml`, so reads don't need to re-parse YAML.
    pub steps: Vec<FlowStep>,
    pub status: VersionStatus,
    pub created_at: u64,
    pub origin: VersionOrigin,
    pub note: Option<String>,
}

/// The three fields of a new `FlowVersion` that vary by caller, bundled so
/// `Database::flow_apply_version` doesn't carry them as three separate
/// trailing arguments.
pub struct NewVersionMeta {
    pub status: VersionStatus,
    pub origin: VersionOrigin,
    pub note: Option<String>,
}

/// A human's verdict on whether a flow execution succeeded.
///
/// One current verdict per execution, not an append-only log: recording
/// feedback again overwrites the prior one, matching "record whether this run
/// succeeded" rather than "record every opinion anyone ever had about it".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FeedbackOutcome {
    Success,
    Failure,
}

impl std::fmt::Display for FeedbackOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                FeedbackOutcome::Success => "ok",
                FeedbackOutcome::Failure => "bad",
            }
        )
    }
}

impl std::str::FromStr for FeedbackOutcome {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ok" | "success" => Ok(FeedbackOutcome::Success),
            "bad" | "failure" | "fail" => Ok(FeedbackOutcome::Failure),
            _ => Err(format!("unknown outcome: {} (expected ok|bad)", s)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HumanFeedback {
    pub outcome: FeedbackOutcome,
    pub note: String,
    pub recorded_at: u64,
    pub recorded_by: Option<String>,
}

/// A ceiling on what a flow execution (and everything it nest-runs) may
/// spend. This, not a depth or cycle limit, is what makes an intentionally
/// self-referential flow terminate: recursion itself is allowed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Budget {
    pub max_tokens: Option<u64>,
    pub max_usd: Option<f64>,
}

/// Cumulative spend charged against a *root* execution — nested executions
/// triggered via `@skill:<id>` share their root's wallet rather than getting
/// their own, so a nested loop can't dodge its parent's ceiling.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Spend {
    pub tokens: u64,
    pub usd: f64,
}

/// Periodically asks a vendor to judge whether an execution is still making
/// progress. Deliberately reuses the ordinary vendor mechanism rather than
/// being bespoke ML plumbing — the judge can be an LLM, a cheap classifier, or
/// any other registered vendor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpinCheckConfig {
    pub vendor_id: String,
    pub every_n_steps: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HaltReason {
    BudgetExhausted,
    JudgedStalled { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowExecution {
    pub flow_id: String,
    pub state: FlowState,
    #[serde(default)]
    pub feedback: Option<HumanFeedback>,
    /// Set once at `flow_start`; `None` on nested executions, which share
    /// their root's budget/spend instead of carrying their own.
    #[serde(default)]
    pub budget: Option<Budget>,
    #[serde(default)]
    pub spend: Spend,
    #[serde(default)]
    pub spin_check: Option<SpinCheckConfig>,
    #[serde(default)]
    pub halted: Option<HaltReason>,
    /// Target flow this execution's output should be applied to as a new
    /// version, if any — what turns "run a flow" into "run a flow as a
    /// rewrite of another flow".
    #[serde(default)]
    pub apply_to: Option<String>,
    #[serde(default)]
    pub apply_var: Option<String>,
    #[serde(default)]
    pub apply_draft: bool,
}

// --- Sandbox types ---

/// How agents are confined while they work.
///
/// A working directory says where an agent *starts*; it has a shell and can
/// write anywhere it has permission to. Confinement has to come from the OS, so
/// the vendor runs inside a container.
///
/// Docker is the only mechanism, deliberately. This project already runs CI
/// commands in containers, so it is the convention here, and one mechanism
/// that is actually exercised beats several that are not.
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
    /// Top-level JSON field reporting tokens used, if the vendor's output is
    /// JSON. Optional: budgets remain useful with cost-only or no usage
    /// tracking at all.
    #[serde(default)]
    pub usage_tokens_field: Option<String>,
    /// Top-level JSON field reporting cost in USD, if the vendor's output is
    /// JSON (e.g. Claude's `-p --output-format json` exposes a top-level
    /// `total_cost_usd`).
    #[serde(default)]
    pub usage_cost_field: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
}
