//! The two node-local sidecars: `derived.json` and `local.json`.
//!
//! Both live in `<P>.git/forgectl/` — inside the *bare* plan repository's
//! directory, which is in no tree and on no ref. That location is the whole
//! design, not a filing convenience:
//!
//! - `git status` in the checkout never sees them, `git add -A` cannot stage
//!   them even by accident, and a future `git clone`/`git fetch` of the plan
//!   never transfers them. The alternative — keeping them in the checkout
//!   behind a `.gitignore` — makes that one line the only thing standing
//!   between a `sync-all-features` and a 42-file commit over files a human may
//!   be mid-edit. Removing that dependency costs nothing, so it is removed:
//!   the checkout contains no ignored files and no `.gitignore` at all.
//! - Because nothing here is committed, a save whose *plan-file* diff is empty
//!   writes these two files and returns without touching git. That is what
//!   makes `sync-branch`, `run-ci`, `sync-review`, `sync-all`,
//!   `sync-all-features`, `tick`, `auto-loop`, both `--claim` arms and all
//!   fifteen of workctl's saves produce zero commits while still persisting
//!   durably.
//!
//! **`derived.json`** holds the facts `dag::recompute_status` folds over:
//! branch state, the merge commit, the five `ci_*`, the two `review_*`, and
//! the claim lease. Lifecycle status itself is not cached — it is recomputed
//! on every load from these facts, which is criterion 5 read literally.
//!
//! **`local.json`** holds the six collections that describe *this node* rather
//! than the project: `flows`, `flow_executions`, `vendors`, `sandbox`,
//! `select_history` and `remediation_attempts`. A vendor is a host binary plus
//! a `PATH` lookup and a sandbox is docker arguments plus environment variable
//! *names*; both are physical to the machine, and a flow execution's step
//! transcript is written after every agent turn, which is a commit per agent
//! step if it goes anywhere committed.
//!
//! Both are JSON rather than YAML, deliberately. They are machine-only, they
//! sit on the hot write path, `serde_json` is already a forge-core dependency,
//! and JSON is self-describing on the way back in — which retires the whole
//! class of failure that `FlowExecutedStep.parsed` being a `String` instead of
//! a `serde_json::Value` exists to work around.
//!
//! **Losing `derived.json` is survivable, and that is what makes caching
//! safe.** Merged-ness and wontfix-ness are *not* here: they are the archive
//! directory a plan file sits in plus its `outcome` key. Delete `derived.json`
//! and you lose branch/CI/review freshness for the features still in flight,
//! which one `fctl sync-all-features` rebuilds; you lose nothing about what
//! shipped. So a missing or unreadable cache is never an error — it is every
//! field at its default plus one line on stderr.
//!
//! **`local.json` is not a cache, and the two files are handled differently
//! because of it.** Nothing anywhere rebuilds a flow execution transcript, a
//! flow's version log, a vendor registration or the sandbox: this file is
//! their only copy, and it is in no tree, on no ref and in no commit. So it is
//! written the same all-or-nothing way a plan file is, and one that exists and
//! will not parse stops the process instead of quietly becoming an empty one
//! that the next save then writes over the wreckage. A file that is simply
//! *absent* stays the ordinary silent case — that is what every store looks
//! like until a flow is registered.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::db::Database;
use crate::model::GateVerdict;
use crate::plan::paths;
use crate::types::{
    Feature, FlowExecution, RegisteredFlow, RegisteredVendor, SandboxConfig, SelectRecord,
};

/// What a load says when there is no derived cache to read.
///
/// One line, and the same line whether the file is absent or unreadable,
/// because the remedy is identical in both cases and the state that matters —
/// what has shipped — is unaffected either way.
pub const NO_DERIVED_STATE_NOTICE: &str = "No derived state cached for this plan — branch, CI and review status will read as unknown until `fctl sync-all-features` runs.";

/// Where the derived cache lives, relative to the plan store `store`.
pub fn derived_path(store: &Path) -> PathBuf {
    paths::sidecar_dir(store).join("derived.json")
}

/// Where the node-local runtime state lives, relative to the plan store.
pub fn local_path(store: &Path) -> PathBuf {
    paths::sidecar_dir(store).join("local.json")
}

// --- derived.json ---

/// Everything about one feature that git, CI, review or a claim decided, and
/// that no human authored.
///
/// Fourteen fields, and the list is exhaustive by construction: it is exactly
/// `Feature` minus the sixteen keys a plan file carries minus `status`. Every
/// one of them is absent from every committed plan file, which is what makes a
/// sync mechanically incapable of rewriting a file someone is editing — there
/// is no flag to forget and no command arm to audit, the fields are simply not
/// in `FeatureFileV1`.
///
/// `#[serde(default)]` on all of them for the same reason it is on `Feature`'s
/// nine: a cache written by an older or newer build must still be readable,
/// and the fields it does not mention default rather than failing the parse.
/// A cache is disposable, but silently discarding a usable one is still worse
/// than reading it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DerivedFeature {
    #[serde(default)]
    pub branch_sha: Option<String>,
    #[serde(default)]
    pub merge_commit: Option<String>,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub mergeable: bool,
    #[serde(default)]
    pub branch_behind: bool,

    #[serde(default)]
    pub ci_checks_green: bool,
    #[serde(default)]
    pub ci_tests_collected: u32,
    #[serde(default)]
    pub ci_tests_executed: u32,
    #[serde(default)]
    pub ci_head_sha: Option<String>,
    #[serde(default)]
    pub ci_output: Option<String>,

    #[serde(default = "no_verdict")]
    pub review_verdict: GateVerdict,
    #[serde(default)]
    pub review_head_sha: Option<String>,

    /// Who holds this feature, and since when — the lease that keeps two
    /// sessions from being handed the same work.
    ///
    /// Cached rather than committed purely so `select-next --claim` on an
    /// agent's hot loop produces no commit. `refs/forge/<node-id>/claim/<id>`
    /// is `per-node-refs-and-claims` in E4 and replaces this slot without
    /// touching a plan file.
    #[serde(default)]
    pub claimed_by: Option<String>,
    #[serde(default)]
    pub claimed_at: Option<u64>,
}

/// `GateVerdict` has no `Default` of its own, and giving it one here rather
/// than in `model.rs` keeps the model untouched — criterion 8.
fn no_verdict() -> GateVerdict {
    GateVerdict::None
}

impl Default for DerivedFeature {
    fn default() -> Self {
        Self {
            branch_sha: None,
            merge_commit: None,
            draft: false,
            mergeable: false,
            branch_behind: false,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_head_sha: None,
            ci_output: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            claimed_by: None,
            claimed_at: None,
        }
    }
}

impl DerivedFeature {
    /// Lift the derived half of a feature out of the model.
    pub fn from_feature(feature: &Feature) -> Self {
        Self {
            branch_sha: feature.branch_sha.clone(),
            merge_commit: feature.merge_commit.clone(),
            draft: feature.draft,
            mergeable: feature.mergeable,
            branch_behind: feature.branch_behind,
            ci_checks_green: feature.ci_checks_green,
            ci_tests_collected: feature.ci_tests_collected,
            ci_tests_executed: feature.ci_tests_executed,
            ci_head_sha: feature.ci_head_sha.clone(),
            ci_output: feature.ci_output.clone(),
            review_verdict: feature.review_verdict,
            review_head_sha: feature.review_head_sha.clone(),
            claimed_by: feature.claimed_by.clone(),
            claimed_at: feature.claimed_at,
        }
    }

    /// Put the derived half back, over whatever the plan file left there.
    ///
    /// `FeatureFileV1::into_feature` zeroes every one of these, and
    /// `DerivedFeature::default()` is that same zero — so hydrating a feature
    /// with no cache entry is indistinguishable from not hydrating it at all.
    pub fn apply(self, feature: &mut Feature) {
        feature.branch_sha = self.branch_sha;
        feature.merge_commit = self.merge_commit;
        feature.draft = self.draft;
        feature.mergeable = self.mergeable;
        feature.branch_behind = self.branch_behind;
        feature.ci_checks_green = self.ci_checks_green;
        feature.ci_tests_collected = self.ci_tests_collected;
        feature.ci_tests_executed = self.ci_tests_executed;
        feature.ci_head_sha = self.ci_head_sha;
        feature.ci_output = self.ci_output;
        feature.review_verdict = self.review_verdict;
        feature.review_head_sha = self.review_head_sha;
        feature.claimed_by = self.claimed_by;
        feature.claimed_at = self.claimed_at;
    }
}

/// The whole derived cache: derived facts, by feature id.
///
/// A `BTreeMap` rather than the model's `HashMap` so the file's bytes are a
/// function of its content and not of iteration order. Nothing here is
/// committed, so churn costs no commits — but a cache that rewrites itself
/// differently every save is a cache nobody can diff when it goes wrong.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DerivedState {
    #[serde(default)]
    pub features: BTreeMap<String, DerivedFeature>,
}

impl DerivedState {
    /// Extract the cache a database implies.
    ///
    /// A feature with nothing derived yet contributes no entry at all: the
    /// alternative writes sixty-odd identical blocks of nulls on every save of
    /// a plan that has never been synced, and re-reads them to no effect. An
    /// absent entry and an all-default entry mean the same thing on the way
    /// back in, which is what makes the omission safe.
    pub fn from_database(db: &Database) -> Self {
        let default = DerivedFeature::default();
        let mut features = BTreeMap::new();
        for (id, feature) in &db.features {
            let derived = DerivedFeature::from_feature(feature);
            if derived != default {
                features.insert(id.clone(), derived);
            }
        }
        Self { features }
    }

    /// Hydrate `db` from the cache.
    ///
    /// An entry naming a feature the plan no longer contains is ignored rather
    /// than resurrecting it: the plan files are the roster, and the cache only
    /// ever annotates it. That is also what lets a stale cache survive a
    /// feature being renamed or deleted without anyone having to prune it.
    ///
    /// Must run **before** `dag::recompute_status`: `claimed_by`/`claimed_at`
    /// are the only input that derives `InProgress`, so a feature hydrated
    /// afterwards would read as unclaimed for the rest of the process.
    pub fn apply(self, db: &mut Database) {
        for (id, derived) in self.features {
            if let Some(feature) = db.features.get_mut(&id) {
                derived.apply(feature);
            }
        }
    }
}

// --- local.json ---

/// The six collections that belong to this node rather than to the project.
///
/// Kept as fields on `Database` so every existing `db.flows`, `db.sandbox` and
/// `db.select_history` call site in workctl compiles unchanged — criterion 8
/// again. This struct is only the shape they take on disk.
///
/// The maps are `BTreeMap`s here for the same reason as in [`DerivedState`]:
/// stable bytes for a file that is rewritten after every agent turn.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalState {
    #[serde(default)]
    pub flows: BTreeMap<String, RegisteredFlow>,
    #[serde(default)]
    pub flow_executions: BTreeMap<String, FlowExecution>,
    #[serde(default)]
    pub vendors: BTreeMap<String, RegisteredVendor>,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    #[serde(default)]
    pub select_history: Vec<SelectRecord>,
    #[serde(default)]
    pub remediation_attempts: BTreeMap<String, u32>,
}

impl LocalState {
    pub fn from_database(db: &Database) -> Self {
        Self {
            flows: db
                .flows
                .iter()
                .map(|(id, flow)| (id.clone(), flow.clone()))
                .collect(),
            flow_executions: db
                .flow_executions
                .iter()
                .map(|(id, execution)| (id.clone(), execution.clone()))
                .collect(),
            vendors: db
                .vendors
                .iter()
                .map(|(id, vendor)| (id.clone(), vendor.clone()))
                .collect(),
            sandbox: db.sandbox.clone(),
            select_history: db.select_history.clone(),
            remediation_attempts: db
                .remediation_attempts
                .iter()
                .map(|(id, count)| (id.clone(), *count))
                .collect(),
        }
    }

    /// Replace `db`'s runtime collections wholesale.
    ///
    /// Wholesale rather than merged: this file *is* the state of those six
    /// collections, and a load has nothing else to reconcile it against.
    pub fn apply(self, db: &mut Database) {
        db.flows = self.flows.into_iter().collect();
        db.flow_executions = self.flow_executions.into_iter().collect();
        db.vendors = self.vendors.into_iter().collect();
        db.sandbox = self.sandbox;
        db.select_history = self.select_history;
        db.remediation_attempts = self.remediation_attempts.into_iter().collect();
    }
}

// --- Reading and writing ---

/// What a `local.json` that exists and will not parse says, after the parse
/// error that named the file.
///
/// A missing one is silent and an unreadable *derived* cache costs one line —
/// but this file is refused outright, and the asymmetry is the whole point.
/// `derived.json` is a cache of facts git, CI and review still hold, so losing
/// it costs one `fctl sync-all-features`. Nothing anywhere rebuilds a flow
/// execution transcript, a registered flow's version log, a vendor
/// registration or the sandbox: this file is their only copy, it is in no
/// tree, on no ref and in no commit. Continuing with an empty `LocalState`
/// would mean the very next save writes that emptiness over the one copy,
/// which turns a file we could not read into a file nobody can ever read
/// again. So a load stops here, and so does a save.
pub const UNREADABLE_LOCAL_STATE_NOTICE: &str = "This file is this node's only copy of its flows, flow executions, vendors, sandbox and selection history: nothing rebuilds it and it is in no commit, so forgectl will not run against it and overwrite it. Move it aside (or restore it from a backup) to continue.";

/// Read and parse one sidecar, or say why not.
///
/// The error text names the file, because "which of the two sidecars, and
/// where" is most of what a reader of the message needs.
fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("could not read {}: {}", path.display(), e))?;
    serde_json::from_str(&text).map_err(|e| format!("could not parse {}: {}", path.display(), e))
}

/// Write one sidecar so that a reader sees either all of it or none of it.
///
/// The same tmp + `sync_all` + `rename` the plan files get, and for a stronger
/// reason than they have. A plan file torn by a crash is one entity, it is on
/// a ref, and `git checkout` brings it back; `local.json` torn by a crash is
/// every flow, every execution transcript and the sandbox at once, with no
/// second copy anywhere. This used to be a bare `std::fs::write`, which
/// truncates the one inode in place and then writes into it — so a crash, an
/// OOM kill or an ENOSPC anywhere in the middle of the write that the flow
/// engine performs after *every agent turn* left a truncated JSON object on
/// disk. Pretty-printed because the only reader who ever opens one by hand is
/// doing so because something has already gone wrong.
fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(value)
        .map_err(|e| format!("could not render {}: {}", path.display(), e))?;
    text.push('\n');
    super::write_atomically(path, &text)
}

/// The derived cache for `store`, or every field at its default.
///
/// Never an error, by design — see the module docs. A missing cache is the
/// normal state of a store that has been created but never synced, and an
/// unreadable one costs exactly what a missing one costs.
pub fn load_derived(store: &Path) -> DerivedState {
    match read_json(&derived_path(store)) {
        Ok(state) => state,
        Err(_) => {
            eprintln!("{}", NO_DERIVED_STATE_NOTICE);
            DerivedState::default()
        }
    }
}

/// The node-local runtime state for `store`, empty when there is no file, and
/// an error when there is one that will not parse.
///
/// The absent case says nothing: an empty `local.json` is what every store
/// looks like until a flow is registered or a sandbox configured, and a line
/// about it on every invocation would be noise. That distinction is
/// deliberate. A file that *exists* and will not parse is the other case
/// entirely, and it refuses — see [`UNREADABLE_LOCAL_STATE_NOTICE`].
pub fn load_local(store: &Path) -> Result<LocalState, String> {
    Ok(read_local(&local_path(store))?.unwrap_or_default())
}

/// `local.json` as it is on disk right now: absent, or parsed, or a refusal.
///
/// One function for both readers — the load and the merge a save does — so
/// that there is exactly one place where "we will not overwrite what we
/// cannot read" is decided.
fn read_local(path: &Path) -> Result<Option<LocalState>, String> {
    if !path.exists() {
        return Ok(None);
    }
    match read_json::<LocalState>(path) {
        Ok(state) => Ok(Some(state)),
        Err(e) => Err(format!("{}. {}", e, UNREADABLE_LOCAL_STATE_NOTICE)),
    }
}

/// Hydrate both sidecars into `db`.
///
/// Ordering note for the caller: this must happen before
/// `dag::recompute_status` runs over the features, because the claim lease it
/// restores is the only input that derives `InProgress`.
///
/// An error means one thing only: `local.json` is there and will not parse.
/// See [`UNREADABLE_LOCAL_STATE_NOTICE`] for why that stops the process when
/// an unreadable `derived.json` does not.
pub fn hydrate(store: &Path, db: &mut Database) -> Result<(), String> {
    load_derived(store).apply(db);
    load_local(store)?.apply(db);
    Ok(())
}

/// Write both sidecars from `db`.
///
/// Called on every save, including the ones whose plan-file diff is empty —
/// which is every sync, every claim and all fifteen of workctl's. Those saves
/// end here: nothing is staged and nothing is committed.
pub fn write(store: &Path, db: &Database) -> Result<(), String> {
    // Read `local.json` before writing anything, so that the one refusal this
    // function has — a `local.json` that exists and will not parse — leaves
    // both files exactly as it found them, with every byte of the only copy
    // still there to be recovered from. A save that refuses is a save the
    // caller will re-run.
    let local_at = local_path(store);
    read_local(&local_at)?;

    write_json(&derived_path(store), &DerivedState::from_database(db))?;
    write_json(&local_at, &LocalState::from_database(db))
}

// --- Tests ---

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FeatureKind, FeatureStatus};
    use crate::types::{
        Budget, CompletionRule, FeedbackOutcome, FlowBranch, FlowExecutedStep, FlowExpect,
        FlowState, FlowStep, FlowVariable, FlowVersion, HaltReason, HumanFeedback, PromptDelivery,
        Spend, SpinCheckConfig, VendorOutput, VersionOrigin, VersionStatus,
    };
    use std::collections::HashMap;

    /// A tempdir standing in for a plan store. Nothing here needs a real git
    /// repository: the sidecars are plain files under `<P>.git/forgectl/`, and
    /// `write` creates that directory itself.
    fn store(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(name);
        cleanup(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    /// Remove both halves of a store. The sidecars are a *sibling* of the
    /// checkout, not a child of it, so removing the checkout alone leaves the
    /// interesting directory behind — which is the same property that keeps
    /// `git add -A` in the checkout from ever reaching them.
    fn cleanup(store: &Path) {
        let _ = std::fs::remove_dir_all(store);
        let _ = std::fs::remove_dir_all(paths::bare_dir(store));
    }

    fn feature(id: &str) -> Feature {
        Feature {
            id: id.to_string(),
            problem: "p".to_string(),
            branch_name: format!("feature/{}", id),
            status: FeatureStatus::Proposed,
            acceptance_criteria: Vec::new(),
            test_plan: Vec::new(),
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            parallel_safe: false,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 1,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            draft: false,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            claimed_by: None,
            claimed_at: None,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_head_sha: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
            ci_output: None,
        }
    }

    fn step(id: &str) -> FlowStep {
        FlowStep {
            id: id.to_string(),
            prompt: "Classify.".to_string(),
            expect: FlowExpect::Json,
            branches: vec![FlowBranch {
                condition: ".novel == true".to_string(),
                goto: "research".to_string(),
            }],
            default: None,
            output: Some("verdict".to_string()),
        }
    }

    /// The heir of four round-trip tests from the binary-blob era —
    /// `persistence_roundtrip_after_json_flow_step`,
    /// `flow_record_feedback_round_trips_through_persistence`,
    /// `persistence_roundtrip_with_a_pending_draft_alongside_a_live_version`
    /// and workctl's `sandbox_survives_a_save_load_cycle`. Each of them exists
    /// because some serde shape did not survive the codec, so this one carries
    /// all of their shapes at once and through the new one:
    ///
    /// - a `FlowExecutedStep` whose `parsed` is raw JSON *text* (the shape that
    ///   field has at all because the old binary codec could not
    ///   `deserialize_any`, which made the whole database undecodable on the
    ///   next load),
    /// - a struct-variant enum (`HaltReason::JudgedStalled { reason }`) and a
    ///   newtype-variant one (`VendorOutput::JsonField`),
    /// - an empty `HashMap` (`FlowState::variables`), a length prefix with
    ///   nothing after it,
    /// - a fully populated `SandboxConfig`, including the env-var *names*,
    /// - a `RegisteredFlow` carrying a version log with a live version and a
    ///   pending draft beside it,
    /// - a `SelectRecord`, and a populated `remediation_attempts`.
    #[test]
    fn local_state_round_trips() {
        let path = store("forgectl-plan-sidecar-local-test");

        let mut db = Database::new();

        db.flows.insert(
            "triage".to_string(),
            RegisteredFlow {
                id: "triage".to_string(),
                name: "Triage".to_string(),
                steps: vec![step("classify")],
                description: "Sort the inbox".to_string(),
                tags: vec!["ops".to_string()],
                vendor: Some("claude".to_string()),
                raw_yaml: "name: triage\nsteps: []\n".to_string(),
                live_version: 1,
                versions: vec![
                    FlowVersion {
                        version: 1,
                        raw_yaml: "v1".to_string(),
                        steps: vec![step("classify")],
                        status: VersionStatus::Live,
                        created_at: 1_700_000_000,
                        origin: VersionOrigin::Human,
                        note: None,
                    },
                    FlowVersion {
                        version: 2,
                        raw_yaml: "v2-draft".to_string(),
                        steps: vec![step("research")],
                        status: VersionStatus::Pending,
                        created_at: 1_700_000_100,
                        origin: VersionOrigin::Rewrite {
                            vendor_id: "claude".to_string(),
                        },
                        note: Some("try this".to_string()),
                    },
                ],
                created_at: 1_700_000_000,
                updated_at: 1_700_000_100,
            },
        );

        db.flow_executions.insert(
            "triage-1".to_string(),
            FlowExecution {
                flow_id: "triage".to_string(),
                state: FlowState {
                    current_step: "research".to_string(),
                    // Deliberately empty: a map with a length and no entries
                    // is its own hazard, and it is the shape every execution
                    // has until its first captured output.
                    variables: HashMap::new(),
                    executed: vec![FlowExecutedStep {
                        step_id: "classify".to_string(),
                        response: r#"{"novel": true}"#.to_string(),
                        parsed: Some(r#"{"novel":true,"why":"unseen"}"#.to_string()),
                        variables: vec![FlowVariable {
                            name: "verdict".to_string(),
                            value: "novel".to_string(),
                        }],
                    }],
                    done: false,
                },
                feedback: Some(HumanFeedback {
                    outcome: FeedbackOutcome::Success,
                    note: "worked great".to_string(),
                    recorded_at: 1_700_000_200,
                    recorded_by: Some("lucas".to_string()),
                }),
                budget: Some(Budget {
                    max_tokens: Some(50_000),
                    max_usd: Some(1.25),
                }),
                spend: Spend {
                    tokens: 1_234,
                    usd: 0.42,
                },
                spin_check: Some(SpinCheckConfig {
                    vendor_id: "judge".to_string(),
                    every_n_steps: 3,
                }),
                halted: Some(HaltReason::JudgedStalled {
                    reason: "no progress in three steps".to_string(),
                }),
                apply_to: Some("triage".to_string()),
                apply_var: Some("rewritten".to_string()),
                apply_draft: true,
            },
        );

        db.vendors.insert(
            "claude".to_string(),
            RegisteredVendor {
                id: "claude".to_string(),
                binary: "claude".to_string(),
                args: vec!["-p".to_string(), "--output-format".to_string()],
                prompt_delivery: PromptDelivery::Stdin,
                output: VendorOutput::JsonField("result".to_string()),
                error_field: Some("is_error".to_string()),
                usage_tokens_field: Some("total_tokens".to_string()),
                usage_cost_field: Some("total_cost_usd".to_string()),
                created_at: 1_700_000_000,
                updated_at: 1_700_000_050,
            },
        );

        db.sandbox = SandboxConfig {
            image: "agent:1".to_string(),
            docker_args: vec!["--memory".to_string(), "2g".to_string()],
            env: vec!["ANTHROPIC_API_KEY".to_string()],
        };

        db.select_history.push(SelectRecord {
            feature_id: "auth".to_string(),
            branch_sha: "abc123".to_string(),
            timestamp: 1_700_000_300,
        });

        db.remediation_attempts.insert("auth".to_string(), 2);

        write(&path, &db).unwrap();

        let mut loaded = Database::new();
        hydrate(&path, &mut loaded).expect("both sidecars must hydrate");

        let flow = &loaded.flows["triage"];
        assert_eq!(flow.name, "Triage");
        assert_eq!(flow.description, "Sort the inbox");
        assert_eq!(flow.tags, vec!["ops"]);
        assert_eq!(flow.vendor.as_deref(), Some("claude"));
        assert_eq!(flow.raw_yaml, "name: triage\nsteps: []\n");
        assert_eq!(flow.live_version, 1);
        assert_eq!(flow.versions.len(), 2);
        assert_eq!(flow.versions[0].status, VersionStatus::Live);
        assert_eq!(flow.versions[1].status, VersionStatus::Pending);
        assert_eq!(flow.versions[1].note.as_deref(), Some("try this"));
        assert!(
            matches!(&flow.versions[1].origin, VersionOrigin::Rewrite { vendor_id } if vendor_id == "claude"),
            "a struct-variant origin lost its payload"
        );
        assert!(matches!(flow.steps[0].expect, FlowExpect::Json));
        assert_eq!(flow.steps[0].branches[0].goto, "research");

        let exec = &loaded.flow_executions["triage-1"];
        assert_eq!(exec.state.current_step, "research");
        assert!(
            exec.state.variables.is_empty(),
            "an empty map must come back empty, not absent or populated"
        );
        assert_eq!(exec.state.executed.len(), 1);
        assert_eq!(
            exec.state.executed[0].parsed.as_deref(),
            Some(r#"{"novel":true,"why":"unseen"}"#),
            "raw JSON text in `parsed` must survive verbatim"
        );
        assert_eq!(exec.state.executed[0].variables[0].name, "verdict");
        let feedback = exec.feedback.as_ref().unwrap();
        assert_eq!(feedback.outcome, FeedbackOutcome::Success);
        assert_eq!(feedback.note, "worked great");
        assert_eq!(feedback.recorded_by.as_deref(), Some("lucas"));
        assert_eq!(exec.budget.unwrap().max_tokens, Some(50_000));
        assert_eq!(exec.budget.unwrap().max_usd, Some(1.25));
        assert_eq!(exec.spend.tokens, 1_234);
        assert_eq!(exec.spend.usd, 0.42);
        assert_eq!(exec.spin_check.as_ref().unwrap().every_n_steps, 3);
        assert!(
            matches!(&exec.halted, Some(HaltReason::JudgedStalled { reason })
                if reason == "no progress in three steps"),
            "a struct-variant halt reason lost its payload"
        );
        assert_eq!(exec.apply_to.as_deref(), Some("triage"));
        assert_eq!(exec.apply_var.as_deref(), Some("rewritten"));
        assert!(exec.apply_draft);

        let vendor = &loaded.vendors["claude"];
        assert_eq!(vendor.prompt_delivery, PromptDelivery::Stdin);
        assert_eq!(vendor.output, VendorOutput::JsonField("result".to_string()));
        assert_eq!(vendor.error_field.as_deref(), Some("is_error"));
        assert_eq!(vendor.usage_cost_field.as_deref(), Some("total_cost_usd"));

        assert_eq!(loaded.sandbox.image, "agent:1");
        assert_eq!(loaded.sandbox.docker_args, vec!["--memory", "2g"]);
        assert_eq!(loaded.sandbox.env, vec!["ANTHROPIC_API_KEY"]);

        assert_eq!(loaded.select_history.len(), 1);
        assert_eq!(loaded.select_history[0].feature_id, "auth");
        assert_eq!(loaded.select_history[0].branch_sha, "abc123");
        assert_eq!(loaded.select_history[0].timestamp, 1_700_000_300);
        assert_eq!(loaded.remediation_attempts["auth"], 2);

        // A group's completion rule is authored, so it lives in
        // `groups/<id>.yaml` and never in a sidecar — but `NOfM` is the one
        // payload-carrying variant in the model, and the codec's ability to
        // carry a variant's payload is exactly what this test inherits from
        // the binary-blob era. Checked here against the sidecars' own codec so
        // that a codec swap cannot quietly flatten it to `AllChildrenDone`.
        let rule = CompletionRule::NOfM(2);
        let text = serde_json::to_string(&rule).unwrap();
        assert_eq!(
            serde_json::from_str::<CompletionRule>(&text).unwrap(),
            CompletionRule::NOfM(2),
            "a tuple-variant payload must survive the sidecar codec"
        );

        cleanup(&path);
    }

    /// All fourteen derived fields, every one set to something that is not its
    /// default, out of a database and back into a fresh one.
    ///
    /// The values are chosen so that any field silently dropped shows up as a
    /// difference rather than as a coincidence: no zero, no `None`, no
    /// `false`, and a verdict that is not `None`.
    #[test]
    fn derived_state_round_trips() {
        let path = store("forgectl-plan-sidecar-derived-test");

        let mut db = Database::new();
        let mut f = feature("auth");
        f.branch_sha = Some("aaaa111".to_string());
        f.merge_commit = Some("bbbb222".to_string());
        f.draft = true;
        f.mergeable = true;
        f.branch_behind = true;
        f.ci_checks_green = true;
        f.ci_tests_collected = 42;
        f.ci_tests_executed = 41;
        f.ci_head_sha = Some("cccc333".to_string());
        f.ci_output = Some("test result: FAILED. 1 failed".to_string());
        f.review_verdict = GateVerdict::Advisory;
        f.review_head_sha = Some("dddd444".to_string());
        f.claimed_by = Some("agent-7".to_string());
        f.claimed_at = Some(1_700_000_400);
        db.add_feature(f);

        write(&path, &db).unwrap();

        // A fresh database whose feature is what `into_feature` produces: the
        // authored half, and every derived field at its zero.
        let mut loaded = Database::new();
        loaded.add_feature(feature("auth"));
        hydrate(&path, &mut loaded).expect("both sidecars must hydrate");

        let got = &loaded.features["auth"];
        assert_eq!(got.branch_sha.as_deref(), Some("aaaa111"));
        assert_eq!(got.merge_commit.as_deref(), Some("bbbb222"));
        assert!(got.draft);
        assert!(got.mergeable);
        assert!(got.branch_behind);
        assert!(got.ci_checks_green);
        assert_eq!(got.ci_tests_collected, 42);
        assert_eq!(got.ci_tests_executed, 41);
        assert_eq!(got.ci_head_sha.as_deref(), Some("cccc333"));
        assert_eq!(
            got.ci_output.as_deref(),
            Some("test result: FAILED. 1 failed")
        );
        assert_eq!(got.review_verdict, GateVerdict::Advisory);
        assert_eq!(got.review_head_sha.as_deref(), Some("dddd444"));
        assert_eq!(got.claimed_by.as_deref(), Some("agent-7"));
        assert_eq!(got.claimed_at, Some(1_700_000_400));

        // The authored half is the plan file's business, and hydration must
        // not have opinions about it.
        assert_eq!(got.problem, "p");
        assert_eq!(got.status, FeatureStatus::Proposed);

        // Nothing derived reaches a committed file, so the cache is the only
        // place these strings may appear at all.
        let raw = std::fs::read_to_string(derived_path(&path)).unwrap();
        assert!(raw.contains("aaaa111"), "{raw}");
        assert!(
            derived_path(&path).starts_with(paths::bare_dir(&path)),
            "the cache must live in the bare repo's git dir, where `git add` cannot reach it"
        );
        assert!(
            local_path(&path).starts_with(paths::bare_dir(&path)),
            "so must the runtime state"
        );

        cleanup(&path);
    }

    /// A store that has never been synced, and one whose *derived cache* has
    /// been truncated by a `git clean` or a full disk. Both must load, both
    /// must yield every field at its default, and neither may return an error
    /// — losing the cache costs branch/CI freshness for the features still in
    /// flight and nothing at all about what has shipped.
    ///
    /// The unreadable `local.json` half of this test used to live here and
    /// asserted the same tolerance. It does not any more: see
    /// [`a_torn_local_json_refuses_rather_than_emptying_itself`], which is the
    /// opposite assertion and the one that is right. The two files differ in
    /// exactly one respect and it is decisive — a derived fact can be derived
    /// again, and a flow execution transcript cannot.
    #[test]
    fn a_missing_or_corrupt_cache_hydrates_to_defaults() {
        let path = store("forgectl-plan-sidecar-missing-test");

        // As it arrives from a plan file: the authored half, derived zeroed.
        let mut db = Database::new();
        db.add_feature(feature("auth"));

        assert_eq!(load_derived(&path), DerivedState::default());
        hydrate(&path, &mut db).expect("a store with no sidecars at all must hydrate");
        assert_eq!(
            DerivedFeature::from_feature(&db.features["auth"]),
            DerivedFeature::default(),
            "a missing cache must leave every derived field at its default"
        );
        assert!(db.flows.is_empty());
        assert!(db.select_history.is_empty());
        assert!(!db.sandbox.is_configured());

        // Now the same store with a half-written derived cache.
        std::fs::create_dir_all(paths::sidecar_dir(&path)).unwrap();
        std::fs::write(derived_path(&path), "{\"features\": {\"auth\":").unwrap();

        assert_eq!(load_derived(&path), DerivedState::default());
        let mut db = Database::new();
        db.add_feature(feature("auth"));
        hydrate(&path, &mut db).expect("an unreadable derived cache is not an error");
        assert_eq!(
            DerivedFeature::from_feature(&db.features["auth"]),
            DerivedFeature::default(),
            "an unreadable cache must cost no more than a missing one"
        );

        cleanup(&path);
    }

    /// The cache carries only what has actually been derived.
    #[test]
    fn a_feature_with_nothing_derived_is_absent_from_the_cache() {
        let mut db = Database::new();
        db.add_feature(feature("untouched"));
        assert!(
            DerivedState::from_database(&db).features.is_empty(),
            "an unsynced feature must not write sixty lines of nulls"
        );

        let mut claimed = feature("claimed");
        claimed.claimed_by = Some("agent-7".to_string());
        db.add_feature(claimed);
        let state = DerivedState::from_database(&db);
        assert_eq!(state.features.len(), 1);
        assert_eq!(
            state.features["claimed"].claimed_by.as_deref(),
            Some("agent-7")
        );

        // An entry for a feature the plan no longer carries is ignored rather
        // than resurrecting it: plan files are the roster, the cache annotates.
        let mut thinned = Database::new();
        thinned.add_feature(feature("untouched"));
        state.apply(&mut thinned);
        assert!(!thinned.features.contains_key("claimed"));
    }

    // --- Durability and concurrency ---

    /// A registered flow, as small as the type allows.
    fn flow(id: &str) -> RegisteredFlow {
        RegisteredFlow {
            id: id.to_string(),
            name: id.to_string(),
            steps: vec![step("classify")],
            description: String::new(),
            tags: Vec::new(),
            vendor: None,
            raw_yaml: String::new(),
            live_version: 1,
            versions: Vec::new(),
            created_at: 1_700_000_000,
            updated_at: 1_700_000_000,
        }
    }

    /// A `local.json` that exists and will not parse must stop the process,
    /// not empty itself.
    ///
    /// The write that produces this state is the one the flow engine performs
    /// after *every agent turn*, so a crash, an OOM kill or a full disk lands
    /// in the middle of one routinely. What used to happen next: the load
    /// printed one line, handed back an empty `LocalState`, and the very next
    /// save wrote that emptiness over the file — every registered flow, every
    /// version log, every vendor, the sandbox and every execution transcript,
    /// gone, with no error, exit 0, and no second copy anywhere, because this
    /// file is in no tree, on no ref and in no commit.
    #[test]
    fn a_torn_local_json_refuses_rather_than_emptying_itself() {
        let path = store("forgectl-plan-sidecar-torn-local");

        let mut db = Database::new();
        db.flows.insert("triage".to_string(), flow("triage"));
        write(&path, &db).expect("the first write lays the file down");

        // Truncated in the middle, which is what a write interrupted half way
        // through leaves behind.
        let file = local_path(&path);
        let whole = std::fs::read_to_string(&file).unwrap();
        let torn = whole[..whole.len() / 2].to_string();
        std::fs::write(&file, &torn).unwrap();

        let refusal =
            load_local(&path).expect_err("a torn local.json must not read as an empty one");
        assert!(
            refusal.contains("local.json") && refusal.contains(UNREADABLE_LOCAL_STATE_NOTICE),
            "the refusal must name the file and say what to do about it: {refusal}"
        );
        let mut db = Database::new();
        assert!(
            hydrate(&path, &mut db).is_err(),
            "and a load of the whole store must refuse for the same reason"
        );

        // The save half matters more than the load half: this is the one that
        // would have destroyed the file.
        let mut fresh = Database::new();
        fresh.flows.insert("other".to_string(), flow("other"));
        write(&path, &fresh).expect_err("a save must not overwrite a local.json it could not read");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            torn,
            "every byte must still be there to be recovered from"
        );

        // A missing file is still the ordinary, silent case — that
        // distinction is deliberate: an empty local.json is what every store
        // looks like until a flow is registered.
        std::fs::remove_file(&file).unwrap();
        assert!(load_local(&path)
            .expect("an absent local.json is normal")
            .flows
            .is_empty());

        cleanup(&path);
    }

    /// Both sidecars are replaced, never truncated in place.
    ///
    /// `std::fs::write` opens the target with `O_TRUNC` and writes into it, so
    /// for the length of the write the only copy of the file on disk is a
    /// prefix of the new one — and every reader in that window, plus every
    /// reader after a crash in that window, sees a truncated JSON object. The
    /// atomic write puts the bytes in a temporary, `fsync`s it and renames it
    /// over the target, so the target's inode is a *new* one every time and
    /// nothing ever observes a partial file. The inode is what makes that
    /// testable: a truncating write keeps it, a rename replaces it.
    #[test]
    fn both_sidecars_are_written_all_or_nothing() {
        use std::os::unix::fs::MetadataExt;
        let path = store("forgectl-plan-sidecar-atomic");

        let mut db = Database::new();
        db.flows.insert("triage".to_string(), flow("triage"));
        write(&path, &db).unwrap();

        let inodes = |path: &Path| {
            (
                std::fs::metadata(derived_path(path)).unwrap().ino(),
                std::fs::metadata(local_path(path)).unwrap().ino(),
            )
        };
        let before = inodes(&path);
        db.flows.insert("release".to_string(), flow("release"));
        write(&path, &db).unwrap();
        let after = inodes(&path);

        assert_ne!(
            before.0, after.0,
            "derived.json must be renamed into place, not truncated and rewritten"
        );
        assert_ne!(
            before.1, after.1,
            "local.json must be renamed into place, not truncated and rewritten"
        );

        let leftovers: Vec<String> = std::fs::read_dir(paths::sidecar_dir(&path))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a completed write leaves no temporary behind: {leftovers:?}"
        );

        cleanup(&path);
    }
}
