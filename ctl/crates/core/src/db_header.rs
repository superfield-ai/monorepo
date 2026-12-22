use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::barrier::Barrier;
use crate::dag;
use crate::model::{FeatureKind, FeatureStatus};
use crate::types::{
    Budget, Feature, FeedbackOutcome, FlowExecution, FlowStep, FlowVersion, Group, GroupChild,
    HaltReason, HumanFeedback, NewVersionMeta, PromptDelivery, RegisteredFlow, RegisteredVendor,
    SandboxConfig, SelectRecord, Spend, SpinCheckConfig, VendorOutput, VersionOrigin,
    VersionStatus,
};

/// Version of the **export envelope** — the JSON `forgectl export` writes and
/// `forgectl import` reads. Nothing on disk carries it any more.
///
/// It used to be the on-disk schema version, stamped into a positional binary
/// blob that could not fail cleanly on its own. The plan store replaced that:
/// every file in it carries its own `format_version`
/// ([`crate::plan::schema::PLAN_FORMAT_VERSION`]), a newer one loads rather
/// than refusing, and the store's git history is the backup. What survives
/// here is the envelope: `src/lib.rs` stamps this into every export, and
/// `import` reports a mismatch while still attempting the read, because an
/// export taken on the binary just rebuilt from is exactly the case import
/// exists for.
///
/// So this integer no longer gates anything on the load path, and bumping it
/// no longer protects anyone from anything — leave it at 13 unless the
/// envelope's own shape changes.
pub const SCHEMA_VERSION: u32 = 14;

// The persisted-response ceiling and its truncation live with `reduce`, the one
// place a step is recorded.
use forge_flow_model::reduce::{reduce, Event as ModelEvent, ExecState, Verdict};
#[cfg(test)]
use forge_flow_model::reduce::MAX_PERSISTED_STEP_RESPONSE_CHARS;

/// A registered flow as the model reads it: its live steps.
pub fn flow_of(registered: &RegisteredFlow) -> forge_flow_model::types::Flow {
    forge_flow_model::types::Flow {
        format_version: None,
        mode: None,
        name: registered.name.clone(),
        steps: registered.steps.clone(),
        vendor: registered.vendor.clone(),
        worktree: Default::default(),
        triggers: registered.triggers.clone(),
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Database {
    pub features: HashMap<String, Feature>,
    pub groups: HashMap<String, Group>,
    /// Milestone barriers, keyed by id. See [`crate::barrier`]. `#[serde(default)]`
    /// so an export taken before barriers existed still imports.
    #[serde(default)]
    pub barriers: HashMap<String, Barrier>,
    /// Flake audits, keyed by id (`ci-flake-audit-and-recheck-log`). See
    /// [`crate::flake_audit`]. `#[serde(default)]` for the same reason.
    #[serde(default)]
    pub flake_audits: HashMap<String, crate::flake_audit::FlakeAudit>,
    /// The CI command, as the plan store used to hold it.
    ///
    /// The **legacy layer**, below every layer in [`crate::config`] and above
    /// nothing but the built-in default. Nothing writes it any more:
    /// `set-ci-command` edits the committed `.forgectl.yaml` instead, and
    /// clears this the first time it supersedes it. It stays readable so that
    /// the stores written before the split keep answering, and it leaves when
    /// the last of them has been migrated. Read it through
    /// [`effective_ci_command`](Self::effective_ci_command), never directly.
    #[serde(default)]
    pub ci_command: String,
    /// The trunk branch, as the plan store used to hold it.
    ///
    /// The legacy layer again, on the same terms as `ci_command`: empty means
    /// unset, [`effective_default_branch`](Self::effective_default_branch) is
    /// how it is read, and the configuration layers out-vote it.
    #[serde(default)]
    pub default_branch: String,
    #[serde(default)]
    pub select_history: Vec<SelectRecord>,
    #[serde(default)]
    pub remediation_attempts: HashMap<String, u32>,
    #[serde(default)]
    pub flows: HashMap<String, RegisteredFlow>,
    #[serde(default)]
    pub flow_executions: HashMap<String, FlowExecution>,
    #[serde(default)]
    pub vendors: HashMap<String, RegisteredVendor>,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    /// Speculative merge queue (`forgectl-speculative-merge-queue`).
    #[serde(default)]
    pub merge_queue: Vec<crate::types::QueueEntry>,
    /// Conflicting paths from failed composition in merge queue, keyed by feature id.
    #[serde(default)]
    pub composition_conflicts: HashMap<String, Vec<String>>,
    /// Composed batches, keyed by name (`forgectl-merge-feature-lands-batch-local`).
    /// Beside the queue, in `local.json` unless `records_shared`, so a batch write rewrites no feature file.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub batches: HashMap<String, crate::batches::BatchRecord>,
    /// Whether `merge_queue`, `composition_conflicts` and `batches` are plan files every writer sees, instead of
    /// this node's own (`ctl-shared-batch-and-queue-records`, [`crate::plan::shared`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub records_shared: bool,
    /// Tickets out of the line until a conflict is answered, by ticket. Saved in a shared plan only.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub parked: HashMap<String, crate::types::ParkedTicket>,
    /// The answers, by term. Saved in a shared plan only.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub answers: HashMap<String, crate::types::TermAnswer>,

    /// The most flowd runs a split of a failed candidate may spend, set per project. It lives in `plan.yaml`
    /// ([`crate::plan::schema::QUEUE_POLICY_FORMAT_VERSION`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_split_budget: Option<u32>,

    /// What the plan store looked like when this database was loaded.
    ///
    /// Holds the text of every file the load read, so a save can diff its
    /// projection against it and write only what actually differs — and can
    /// re-read a file it means to update and refuse the whole save if another
    /// process has changed that entity in the meantime. `workctl loop` holds a
    /// database open for minutes while its own child processes commit to the
    /// same store, so that lost update is a real event and not a hypothetical.
    ///
    /// A `Database::new()` that was never loaded has an empty baseline and
    /// therefore nothing to conflict with.
    #[serde(skip)]
    store: std::cell::RefCell<crate::plan::StoreState>,

    /// The configuration this database was loaded under — the resolved view
    /// of `.forgectl.yaml`, the operator's `config.yaml`, the environment and
    /// the flags. See [`crate::config`].
    ///
    /// `#[serde(skip)]`, and that is the whole point of the split: this is not
    /// part of the plan and is never written into the store. A `Database::new()`
    /// carries [`Config::default`](crate::config::Config::default), which is
    /// the built-in bottom layer and nothing more, so a database built by hand
    /// answers `main` and no CI command without touching a filesystem.
    #[serde(skip)]
    config: crate::config::Config,
}

/// One month's worth of the archive, as `archive-status` reports it.
#[derive(Debug, Default, Clone)]
pub struct ArchiveMonth {
    pub features: Vec<String>,
    pub groups: Vec<String>,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Governance/rewrite-target settings for a new flow execution. All optional —
/// `flow_start` is the zero-config default; the CLI's `--budget-*`/
/// `--spin-check-*`/`--apply-to` flags are what actually populate this.
#[derive(Debug, Default, Clone)]
pub struct StartOptions {
    pub budget: Option<Budget>,
    pub spin_check: Option<SpinCheckConfig>,
    pub apply_to: Option<String>,
    pub apply_var: Option<String>,
    pub apply_draft: bool,
}
