use serde::{Deserialize, Serialize};
use std::str::FromStr;

// The two-level result model is `forge-core`'s, re-exported rather than
// redeclared here. A second copy of an enum is how this crate ended up with a
// second copy of the condition evaluator, and that cost a precedence bug that
// survived in both — see `crate::conditions`.
pub use forge_core::{CacheMount, FlowTrigger, StepConclusion, StepKind, StepOutcome, StepStatus};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Flow {
    /// The `format_version:` envelope. `None` is the legacy grammar.
    #[serde(default)]
    pub format_version: Option<u32>,
    /// The explicit execution mode of a versioned file. `None` for legacy.
    #[serde(default)]
    pub mode: Option<FlowMode>,
    pub name: String,
    pub steps: Vec<FlowStep>,
    /// Default vendor for this flow when it's nest-run as `@skill:<id>` from
    /// another flow's step. `None` inherits the referencing execution's vendor.
    #[serde(default)]
    pub vendor: Option<String>,
    /// The repository events that can start this flow.  These are deliberately
    /// the small set forgectl can observe, rather than GitHub Actions' much
    /// larger event catalogue.
    #[serde(default)]
    pub triggers: Vec<FlowTrigger>,
}

/// How a versioned workflow executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FlowMode {
    Routed,
    Scheduled,
}

impl FromStr for FlowMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "routed" => Ok(FlowMode::Routed),
            "scheduled" => Ok(FlowMode::Scheduled),
            other => Err(format!(
                "mode: unknown mode '{other}' (expected routed or scheduled)"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowStep {
    pub id: String,
    /// The text of a `prompt:` step. Empty for a `run:` step — the parser
    /// refuses a step that carries both keys, so at most one of this and
    /// [`FlowStep::run`] is ever set.
    pub prompt: String,
    pub expect: FlowExpect,
    pub branches: Vec<FlowBranch>,
    pub default: Option<String>,
    pub output: Option<String>,
    /// `if:` — a condition over the previous step's outcome; false means the
    /// step is recorded as skipped and never run.
    #[serde(default, rename = "if")]
    pub if_condition: Option<String>,
    /// `run:` — the shell commands of a deterministic step, in the order they
    /// were written. Empty for a prompt step.
    #[serde(default)]
    pub run: Vec<String>,
    /// `needs:` — this step's dependencies in scheduled mode. Same field,
    /// same meaning, as [`forge_core::FlowStep::needs`].
    #[serde(default)]
    pub needs: Vec<String>,
    /// `runs-on:` — labels this step requires of its executing node. Same
    /// field, same meaning, as [`forge_core::FlowStep::runs_on`].
    #[serde(default, rename = "runs-on")]
    pub runs_on: Vec<String>,
    /// Environment added to this run step (and only this run step).
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub working_directory: Option<String>,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub timeout_minutes: Option<u64>,
    #[serde(default)]
    pub container: Option<String>,
    /// `capabilities:` — same field, same meaning, as
    /// [`forge_core::FlowStep::capabilities`].
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// `secrets:` — same field, same meaning, as
    /// [`forge_core::FlowStep::secrets`].
    #[serde(default)]
    pub secrets: Vec<String>,
    /// `cache:` — same field, same meaning, as
    /// [`forge_core::FlowStep::cache`]. The type itself is
    /// [`forge_core::CacheMount`], re-exported above, rather than a second
    /// copy of the struct — the same reasoning `FlowTrigger`/`StepOutcome`
    /// already follow in this re-export.
    #[serde(default)]
    pub cache: Vec<CacheMount>,
}

impl FlowStep {
    /// Which kind of step this is, read off the keys rather than stored. Same
    /// rule as [`forge_core::FlowStep::kind`], which is the type this one is
    /// converted into on the way to the ledger.
    pub fn kind(&self) -> StepKind {
        if self.run.is_empty() {
            StepKind::Prompt
        } else {
            StepKind::Run
        }
    }

    /// Whether this step declares `needs:` — the per-step half of
    /// [`Flow::is_scheduled`], same rule as [`forge_core::FlowStep::is_scheduled`].
    pub fn is_scheduled(&self) -> bool {
        !self.needs.is_empty()
    }

    /// Whether this step declares `branches:` or `default:` — same rule as
    /// [`forge_core::FlowStep::is_routed`].
    pub fn is_routed(&self) -> bool {
        !self.branches.is_empty() || self.default.is_some()
    }
}

impl Flow {
    /// Whether this flow runs in **scheduled** mode: at least one step
    /// declares `needs:`. `forge_flow::parse` has already refused any flow
    /// where this is true and some step also routes
    /// ([`FlowStep::is_routed`]), so once a flow has parsed, this and "is
    /// routed" are mutually exclusive — never both, and (for a one-step flow)
    /// possibly neither.
    pub fn is_scheduled(&self) -> bool {
        self.steps.iter().any(|s| s.is_scheduled())
    }
}

/// The parse surface's step becoming the ledger's step.
///
/// One conversion and not two: `workctl` used to carry a private `convert_step`
/// that wrote this out by hand on its way to `register_flow`, which is how a
/// registered flow could quietly lose a field the parser had read. It is gone —
/// `grep -rn convert_step workctl` finds nothing — and every site that used it
/// now reads `FlowStep::from`, which `grep -rn 'FlowStep::from' workctl` lists.
/// The construction below is a struct literal with no
/// `..Default::default()`, so a new field on [`forge_core::FlowStep`] is a
/// compile error here rather than a field dropped in silence; a new field on
/// *this* struct is not, and still has to be added to the list by hand.
impl From<FlowStep> for forge_core::FlowStep {
    fn from(step: FlowStep) -> forge_core::FlowStep {
        forge_core::FlowStep {
            id: step.id,
            prompt: step.prompt,
            expect: match step.expect {
                FlowExpect::Json => forge_core::FlowExpect::Json,
                FlowExpect::Text => forge_core::FlowExpect::Text,
            },
            branches: step
                .branches
                .into_iter()
                .map(|b| forge_core::FlowBranch {
                    condition: b.condition,
                    goto: b.goto,
                })
                .collect(),
            default: step.default,
            output: step.output,
            if_condition: step.if_condition,
            run: step.run,
            needs: step.needs,
            runs_on: step.runs_on,
            env: step.env,
            working_directory: step.working_directory,
            shell: step.shell,
            timeout_minutes: step.timeout_minutes,
            container: step.container,
            capabilities: step.capabilities,
            secrets: step.secrets,
            cache: step.cache,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlowExpect {
    #[serde(rename = "json")]
    Json,
    #[serde(rename = "text")]
    Text,
}

impl std::str::FromStr for FlowExpect {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "json" => Ok(FlowExpect::Json),
            "text" => Ok(FlowExpect::Text),
            _ => Err(format!("Unknown expect type: {}", s)),
        }
    }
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
