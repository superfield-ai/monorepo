//! The flow data model shared by `forge-core` (the ledger) and `forge-flow`
//! (the parser): steps, outcomes, conclusions, the persisted execution record.
//!
//! Pure data and small predicates only. `forge-core` and `forge-flow` both
//! re-export these items, so every existing import path keeps resolving to this
//! single definition.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::str::FromStr;

/// One named cache a `run:` step asks the harness to persist across runs.
///
/// `name` scopes the on-disk cache directory so two differently-purposed
/// caches on the same step (a registry cache and a build-output cache, say)
/// never collide even if their `key`s ever do — it is never itself part of
/// the key, and never compared to anything; it exists purely for
/// disambiguation, like a map key.
///
/// `key` is resolved once per run, by [`resolve_key`], against the step's
/// working directory — literal text, plus any `${{ hashFiles('path', …) }}`
/// tokens it contains (see that function's doc comment for exactly how much
/// of GitHub Actions' expression syntax this recognises, and why only that
/// much). An empty `key` — the field's default — is not an error: it makes
/// the cache unconditional, the same "one persistent directory, never
/// automatically invalidated" behaviour BuildKit's `--mount=type=cache` gives
/// a mount with no `id`. A non-empty key is what makes a mount behave like
/// `actions/cache` instead: a changed key names a different, empty directory
/// — "cold", not "wrong" — rather than reusing what an old dependency set
/// left behind.
///
/// `paths` are the paths *inside the container* this cache's data should
/// appear at (`/root/.cargo/registry`, `target`, …) — never a host path: the
/// host side of every mount is entirely computed by this module from
/// `cache_root`/the step id/`name`/the resolved key, so a step author can
/// choose where in its own container the data lands but never what host
/// directory backs it. That is what keeps a cache declaration from being a
/// path-traversal or host-escape surface: the container already has full
/// control of its own filesystem, so naming a container path grants nothing
/// it did not already have, and the host path is never under the step
/// author's control at all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheMount {
    pub name: String,
    #[serde(default)]
    pub key: String,
    pub paths: Vec<String>,
    /// `ci-ephemeral-target-partitions`: the host directory backing this mount
    /// exists for one run and is removed when it ends, instead of persisting
    /// under a key. For build output that a content-addressed store
    /// (`forge-rustc-cache`) makes cheap to regenerate and expensive to keep.
    /// Ignored where there is no container to mount it into.
    #[serde(default)]
    pub ephemeral: bool,
    /// `flowd-ci-prefetch-step`: mounted `:ro`. Set on the job's copy of a
    /// cache a `ci.prefetch` entry filled, never read from config.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
}

/// The deliberately small observable subset of GitHub Actions' `on:` events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlowTrigger {
    Push,
    PullRequest,
    WorkflowDispatch,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HaltReason {
    BudgetExhausted,
    JudgedStalled { reason: String },
}

// --- Flow control types ---

/// What a step *does*, which is what decides who is allowed to execute it.
///
/// Never stored as a field of its own: [`FlowStep::kind`] reads it back off the
/// step, so the kind and the keys can never disagree. The YAML keys are
/// reconciled once, in `forge_flow::parse::step_action`, which is the only
/// place a step carrying both of them is refused; after that the kind is
/// wherever `run` is non-empty. `kind` itself is two lines and exists twice,
/// once on this struct and once on `forge_flow::FlowStep`, because they are two
/// structs — the rule is copied, not the decision.
///
/// Three kinds, and not the four `docs/technical/statemachine-dsl-unification.md`
/// names: `flow:` (a step that nest-runs another flow) is not implemented
/// here. `wait:` (`workctl-step-output-binding-max-visits-ci-event-wait`) is
/// the third: it blocks on an external event instead of running a model or a
/// command, and the event it knows is a CI result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepKind {
    #[serde(rename = "prompt")]
    Prompt,
    #[serde(rename = "run")]
    Run,
    #[serde(rename = "wait")]
    Wait,
}

impl std::fmt::Display for StepKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            StepKind::Prompt => "prompt",
            StepKind::Run => "run",
            StepKind::Wait => "wait",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowStep {
    pub id: String,
    pub prompt: String,
    pub expect: FlowExpect,
    pub branches: Vec<FlowBranch>,
    pub default: Option<String>,
    pub output: Option<String>,
    /// `if:` — a condition over the *previous* step's outcome. False means the
    /// step is recorded as [`StepConclusion::Skipped`] and never run, which is
    /// the Actions idiom and the one routing form a static DAG needs.
    ///
    /// `None` is "always run", which is what every step written before this
    /// field existed means; `#[serde(default)]` is what makes those records
    /// load unchanged.
    #[serde(default, rename = "if")]
    pub if_condition: Option<String>,
    /// The shell commands of a `run:` step, in order, executed sequentially
    /// and fail-fast. Empty for a `prompt:` step, and that emptiness is what
    /// [`FlowStep::kind`] reads.
    ///
    /// `#[serde(default)]` for the same reason `if_condition` has it: every
    /// step record written before run steps existed is a prompt step, and an
    /// absent list is exactly what one looks like.
    #[serde(default)]
    pub run: Vec<String>,
    /// `needs:` — the step ids this one waits on in **scheduled** mode
    /// (`docs/technical/statemachine-dsl-unification.md` §3). Empty is
    /// "routed": this step's turn comes from `branches:`/`default:` on
    /// whichever step preceded it, exactly as before this field existed.
    ///
    /// A flow either has `needs:` on some steps and no `branches:`/`default:`
    /// anywhere (scheduled), or the reverse (routed) — `forge_flow::parse`
    /// refuses the mix at the file surface, the same seam that refuses a step
    /// carrying both `prompt:` and `run:`.
    #[serde(default)]
    pub needs: Vec<String>,
    /// `runs-on:` — labels this step requires of whatever node executes it,
    /// matched against what a node reports via `peer-status`
    /// (`forge_core::protocol::announce_labels`/`read_announced_labels`).
    /// Empty means any node.
    #[serde(default, rename = "runs-on")]
    pub runs_on: Vec<String>,
    /// Actions-shaped run-step environment.  Defaults preserve old ledger
    /// records, which had no per-step execution options.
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
    /// `capabilities:` — container capabilities this step is asking for
    /// beyond the default confined sandbox, e.g. `network`. A *request*,
    /// never a grant by itself: see `crate::capability_names`'s module
    /// doc for the trust boundary and `forge_ci::exec::RunExecutor` for where
    /// a request is checked against the operator's grants before it changes
    /// anything the container gets. Empty is every step written before this
    /// field existed, and means exactly what it always has: the default
    /// confined sandbox, unchanged.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// `secrets:` (`flowd-secrets`) — named secrets this step wants
    /// delivered into its container. A *request*, never a grant: flowd
    /// resolves it against its own `secret_grants`
    /// (`docs/technical/daemon.md` §5.1/§6.4) as part of the same
    /// all-or-nothing set `capabilities` is checked in, never against
    /// anything in this repository's own config. Unlike `capabilities`, a
    /// granted name never becomes an environment variable — it lands at
    /// `/run/secrets/<name>` inside the container, a bind-mounted read-only
    /// file, so `docker inspect`'s `Config.Env` never shows it
    /// (`docs/technical/flowd.md`'s "Secrets" section). Honored only for a
    /// `run:` step with a real confining container: a `prompt:` step
    /// declaring `secrets:` is refused at the parse surface
    /// (`forge_flow::parse`), no exception, the same rule that already
    /// refuses `capabilities:` on a prompt step. Secret *names* are not a
    /// closed vocabulary the way capability names are — an unknown name
    /// simply fails the grant match on flowd's side, the same outcome as a
    /// name flowd has never heard of. Empty is every step written before
    /// this field existed, and means exactly what it always has: no secret
    /// delivered, unchanged.
    #[serde(default)]
    pub secrets: Vec<String>,
    /// `cache:` — named build/dependency caches this step wants restored
    /// before it runs and saved as it runs. See `crate::cache`'s module doc
    /// for the mechanism and `docs/technical/universal-isolation.md`,
    /// "Per-step build caches," for why this is a separate mechanism from
    /// `capabilities` rather than one more capability under that grant
    /// model. Empty is every step written before this field existed, and
    /// means exactly what it always has: no persistent cache, unchanged.
    #[serde(default)]
    pub cache: Vec<CacheMount>,
    /// `max_visits:` — how many times a routed run may enter this step. The
    /// visit after the last allowed one does not run it: the flow ends and
    /// records [`FlowState::outcome`] (`max_visits_outcome`, else
    /// `<id>-max-visits`). `None` is unbounded, which is every step written
    /// before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_visits: Option<u32>,
    /// `max_visits_outcome:` — the name recorded when `max_visits` ends the flow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_visits_outcome: Option<String>,
    /// `wait:` — the event this step blocks on; the one event is `ci`, the CI
    /// result for the feature's current sha. Its deadline is `timeout_minutes`,
    /// which the parser requires. Its presence is what makes the step a
    /// [`StepKind::Wait`] step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
}

impl Default for FlowStep {
    fn default() -> Self {
        Self {
            id: String::new(),
            prompt: String::new(),
            expect: FlowExpect::Text,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: Vec::new(),
            needs: Vec::new(),
            runs_on: Vec::new(),
            env: std::collections::BTreeMap::new(),
            working_directory: None,
            shell: None,
            timeout_minutes: None,
            container: None,
            capabilities: Vec::new(),
            secrets: Vec::new(),
            cache: Vec::new(),
            max_visits: None,
            max_visits_outcome: None,
            wait: None,
        }
    }
}

impl FlowStep {
    /// Whether this step is scheduled — i.e. it declares `needs:`. A step
    /// with no `needs:` in an otherwise-scheduled flow still counts as
    /// scheduled by [`Flow::is_scheduled`]; this is the per-step half of that
    /// question, used to decide which steps a DAG wave has to wait on.
    pub fn is_scheduled(&self) -> bool {
        !self.needs.is_empty()
    }

    /// Whether this step routes — i.e. it declares `branches:` or `default:`.
    /// The other half of the v1 lint: a flow may not mix a step answering yes
    /// here with a step answering yes to [`FlowStep::is_scheduled`].
    pub fn is_routed(&self) -> bool {
        !self.branches.is_empty() || self.default.is_some()
    }

    /// Which kind of step this is, read off the keys rather than stored.
    ///
    /// A step with commands is a run step; anything else is a prompt step.
    /// The two-keys-at-once case never reaches here — `forge_flow::parse`
    /// refuses it at the file surface.
    pub fn kind(&self) -> StepKind {
        if self.wait.is_some() {
            StepKind::Wait
        } else if self.run.is_empty() {
            StepKind::Prompt
        } else {
            StepKind::Run
        }
    }

    /// The outcome name recorded when `max_visits` ends the flow at this step.
    pub fn max_visits_outcome_name(&self) -> String {
        self.max_visits_outcome
            .clone()
            .unwrap_or_else(|| format!("{}-max-visits", self.id))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlowExpect {
    #[serde(rename = "json")]
    Json,
    #[serde(rename = "text")]
    Text,
}

impl FromStr for FlowExpect {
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlowVariable {
    pub name: String,
    pub value: String,
}

/// Where a step is in its lifecycle, independent of how it turned out.
///
/// Two levels rather than one because "not finished" and "finished badly" are
/// different questions and a single enum has to answer them with the same
/// value. This is GitHub's model, deliberately: the contract is well
/// understood and agents already know it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum StepStatus {
    #[serde(rename = "queued")]
    Queued,
    #[serde(rename = "in_progress")]
    InProgress,
    /// The default so that every step record written before this field existed
    /// loads as what it is: a step that ran to completion.
    #[default]
    #[serde(rename = "completed")]
    Completed,
}

/// How a completed step turned out.
///
/// `Halted` carries today's [`HaltReason`] rather than flattening it, so
/// budget exhaustion and judged-stalled stay distinguishable after the move to
/// a general conclusion.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub enum StepConclusion {
    /// The default for the same reason [`StepStatus::Completed`] is: a step
    /// recorded before this field existed is one that produced a reply the
    /// router then read.
    #[default]
    #[serde(rename = "success")]
    Success,
    #[serde(rename = "failure")]
    Failure,
    #[serde(rename = "cancelled")]
    Cancelled,
    #[serde(rename = "skipped")]
    Skipped,
    #[serde(rename = "timed_out")]
    TimedOut,
    /// `killed-ci-run-recorded-as-failure`: the step's process ended by a
    /// signal, or the connection to its executor was lost, before it could
    /// report. A lost outcome is Unknown, never success and never a verdict:
    /// this is not a failure of the thing under test and must not be reused
    /// as one.
    #[serde(rename = "interrupted")]
    Interrupted,
    #[serde(rename = "halted")]
    Halted { reason: HaltReason },
    /// The executor declined the step on principle (a policy or a safety
    /// refusal), which is a verdict and not a fault. No strategy reissues a
    /// refused step (R8 of the control-flow problem definition): retrying a
    /// refusal only repeats it, or worse, hunts for a way past it.
    #[serde(rename = "refused")]
    Refused,
}

impl StepConclusion {
    pub fn is_success(&self) -> bool {
        matches!(self, StepConclusion::Success)
    }

    pub fn is_failure(&self) -> bool {
        !self.is_success() && !matches!(self, StepConclusion::Skipped)
    }
}

/// What a step yields, and what conditions are evaluated against.
///
/// Every step kind produces one of these, which is the whole point: routing
/// used to read a prompt step's parsed JSON reply directly, so no other kind of
/// step could be routed from at all. A `run` step's `{success, exit_code, …}`
/// and a nested flow's final outcome land here the same way a reply does.
///
/// `value` is the parsed reply for `expect: json`, `{"text": …}` for
/// `expect: text`. That is what keeps a prompt step's routing identical to what
/// it was: the same object the conditions used to see is still the object they
/// see.
#[derive(Debug, Clone)]
pub struct StepOutcome {
    pub value: serde_json::Value,
    pub conclusion: StepConclusion,
}

impl StepOutcome {
    /// The outcome of a step that produced `value` and did not fail — the
    /// shape every prompt step has had since before conclusions existed.
    pub fn success(value: serde_json::Value) -> Self {
        StepOutcome {
            value,
            conclusion: StepConclusion::Success,
        }
    }

    /// A text reply, as the object conditions see: `{"text": "…"}`.
    pub fn text(response: &str) -> Self {
        StepOutcome::success(serde_json::json!({ "text": response }))
    }

    /// The outcome of a `run` step, whose conclusion is the command's exit
    /// status and not the mere fact that something came back.
    ///
    /// This is the one place the two levels come apart for a deterministic
    /// step: `{"success": false}` is a step that *completed* and *failed*, so
    /// `failure()` sees it and `if:` can route on it. A value with no
    /// `success` field is read as a failure rather than as a success, because
    /// the only way to get one is for the executor not to have finished
    /// saying what happened.
    pub fn run(value: serde_json::Value) -> Self {
        // A `wait` step reports the same `{success, …}` shape, so it concludes
        // the same way: success only when the event was the good one.
        let succeeded = value
            .get("success")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        StepOutcome {
            value,
            conclusion: if succeeded {
                StepConclusion::Success
            } else {
                StepConclusion::Failure
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// The two-level result. Both default, so a record written before this
    /// feature reads back as a completed, successful step — which is what it
    /// was, since nothing else could be recorded then.
    #[serde(default)]
    pub status: StepStatus,
    #[serde(default)]
    pub conclusion: StepConclusion,
    /// Unix seconds. `None` on records written before these were kept, which
    /// is why they are options rather than zeroes: absent and "at the epoch"
    /// are different facts and only one of them is true.
    #[serde(default)]
    pub started_at: Option<u64>,
    #[serde(default)]
    pub finished_at: Option<u64>,
    /// Which host ran it. `None` until a node has an identity to record
    /// (`node-identity`, E4); the field exists now because the record is what
    /// distributed CI reads, and adding it later would mean a migration.
    #[serde(default)]
    pub node: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlowState {
    pub current_step: String,
    pub variables: HashMap<String, String>,
    pub executed: Vec<FlowExecutedStep>,
    pub done: bool,
    /// The named way the flow ended when it did not run off its last step:
    /// the `max_visits` outcome of the step that refused another visit.
    /// `None` is every flow that ended by routing, and every record written
    /// before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

/// What a flow's agent steps may do to the feature worktree.
///
/// `read-only` is a mount, not a request: `workctl` runs every prompt step of
/// the flow in a sandbox whose worktree mount is read-only, in a scratch git
/// directory of its own that is audited and thrown away instead of imported.
/// A review flow declares it, so a reviewer cannot change what it reviews.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorktreeAccess {
    #[default]
    ReadWrite,
    ReadOnly,
}

impl FromStr for WorktreeAccess {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "read-write" => Ok(WorktreeAccess::ReadWrite),
            "read-only" => Ok(WorktreeAccess::ReadOnly),
            other => Err(format!(
                "worktree: unknown access '{other}' (expected read-only or read-write)"
            )),
        }
    }
}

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
    /// `worktree:` — whether the flow's agent steps may write the feature
    /// worktree. Absent is `read-write`, which is every flow before this key.
    #[serde(default)]
    pub worktree: WorktreeAccess,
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
