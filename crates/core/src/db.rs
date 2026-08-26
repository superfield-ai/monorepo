use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::dag;
use crate::model::{FeatureKind, FeatureStatus, GateVerdict};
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
/// no longer protects anyone from anything — leave it at 12 unless the
/// envelope's own shape changes.
pub const SCHEMA_VERSION: u32 = 12;

/// Ceiling on a single `FlowExecutedStep`'s persisted `response`/`parsed`,
/// in characters. Every step of every flow execution appends one of these
/// and the whole database is rewritten on every save — an unbounded model
/// response, times however many steps a long-running flow accumulates,
/// makes both grow without limit. Matches `forge-workflow`'s `CI_OUTPUT_LIMIT`
/// in spirit: this is retained for audit/history, not re-parsed, so
/// truncating it costs nothing functional — the spin-check transcript that
/// *does* read `.response` back already caps itself to 200 characters
/// per step (`workctl/src/flow_engine.rs`), and the value actually used for
/// prompt interpolation (`exec.state.variables`) is captured separately,
/// before this truncation, and is never touched by it.
const MAX_PERSISTED_STEP_RESPONSE_CHARS: usize = 4000;

/// Truncate to `max` characters, counted in characters not bytes so a
/// multi-byte character near the cut can't panic the slice.
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let kept: String = s.chars().take(max).collect();
    format!("{}...", kept)
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Database {
    pub features: HashMap<String, Feature>,
    pub groups: HashMap<String, Group>,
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

impl Database {
    pub fn new() -> Self {
        Self::default()
    }

    /// The configuration resolved for this invocation. See [`crate::config`].
    pub fn config(&self) -> &crate::config::Config {
        &self.config
    }

    /// Attach a resolved configuration.
    ///
    /// [`load`](Self::load) resolves one itself, so the only callers are
    /// `forgectl`, which has already resolved one to find the store it is about to
    /// load, and tests that want a layer without a filesystem.
    pub fn set_config(&mut self, config: crate::config::Config) {
        self.config = config;
    }

    /// The trunk branch: the configuration if any layer sets it, then the
    /// deprecated plan-store copy, then `"main"`.
    ///
    /// The plan-store copy sits between the configuration and the built-in
    /// default rather than beside either, because it is a value somebody
    /// really did set — just in the place this split moved away from. Out-voted
    /// by every configuration layer, and `show-default-branch` says so out loud
    /// when it is what answered.
    pub fn effective_default_branch(&self) -> &str {
        if self.config.trunk.is_set() {
            return &self.config.trunk.value;
        }
        if !self.default_branch.is_empty() {
            return &self.default_branch;
        }
        "main"
    }

    /// Which layer [`effective_default_branch`](Self::effective_default_branch)
    /// took its answer from.
    pub fn trunk_source(&self) -> crate::config::Layer {
        if self.config.trunk.is_set() {
            return self.config.trunk.layer;
        }
        if !self.default_branch.is_empty() {
            return crate::config::Layer::PlanStore;
        }
        crate::config::Layer::Default
    }

    /// The CI command, on the same terms as the trunk: configuration first,
    /// then the deprecated plan-store copy, then nothing at all. Empty means
    /// no CI is configured, which is what `run-ci` refuses on.
    pub fn effective_ci_command(&self) -> &str {
        if self.config.ci_command.is_set() {
            return &self.config.ci_command.value;
        }
        &self.ci_command
    }

    /// Which layer [`effective_ci_command`](Self::effective_ci_command) took
    /// its answer from.
    pub fn ci_command_source(&self) -> crate::config::Layer {
        if self.config.ci_command.is_set() {
            return self.config.ci_command.layer;
        }
        if !self.ci_command.is_empty() {
            return crate::config::Layer::PlanStore;
        }
        crate::config::Layer::Default
    }

    /// The image `run_ci` confines the CI command in: `ci.image`, falling
    /// back to the agent's `sandbox.image`, or empty when neither is set —
    /// see [`crate::config::Config::effective_ci_image`]. `run_ci` refuses by
    /// name on empty rather than running the command unconfined
    /// (`ci-runs-unconfined`).
    pub fn effective_ci_image(&self) -> &str {
        self.config.effective_ci_image()
    }

    /// Environment variable names forwarded into the CI container. Empty by
    /// default, which is the point: no ambient variable reaches the
    /// container unless it is named here.
    pub fn ci_env_names(&self) -> &[String] {
        &self.config.ci_env.value
    }

    /// Extra `docker run` flags for the CI container — the cache-mount
    /// escape hatch (`ci.docker_args`); empty by default.
    pub fn ci_docker_args(&self) -> &[String] {
        &self.config.ci_docker_args.value
    }

    pub fn add_feature(&mut self, feature: Feature) {
        self.features.insert(feature.id.clone(), feature);
    }

    /// A feature, ready to be changed.
    ///
    /// The wake is not an optimisation and it is not optional: see
    /// [`wake_feature`].
    ///
    /// [`wake_feature`]: Self::wake_feature
    pub fn get_feature_mut(&mut self, id: &str) -> Option<&mut Feature> {
        if let Err(why) = self.wake_feature(id) {
            eprintln!("{}", why);
            return None;
        }
        self.features.get_mut(id)
    }

    pub fn add_group(&mut self, group: Group) {
        self.groups.insert(group.id.clone(), group);
    }

    pub fn add_group_simple(&mut self, id: &str, name: &str) {
        self.add_group(Group {
            id: id.to_string(),
            name: name.to_string(),
            goal: String::new(),
            archived_at: None,
            children: Vec::new(),
            depends_on: Vec::new(),
            completion: crate::types::CompletionRule::AllChildrenDone,
            parallelizable: false,
            serialization_reason: None,
            parallel_groups: Vec::new(),
            scout_feature_id: None,
        });
    }

    pub fn assign_feature(&mut self, feature_id: &str, group_id: &str) -> Result<(), String> {
        if !self.features.contains_key(feature_id) {
            return Err(format!("feature {} not found", feature_id));
        }
        if !self.groups.contains_key(group_id) {
            return Err(format!("group {} not found", group_id));
        }
        let child = GroupChild::Feature(feature_id.to_string());
        if let Some(group) = self.get_group_mut(group_id) {
            if !group.children.contains(&child) {
                group.children.push(child);
            }
        }
        Ok(())
    }

    /// A group, ready to be changed. Wakes first, for the reason
    /// [`wake_feature`] gives.
    ///
    /// [`wake_feature`]: Self::wake_feature
    pub fn get_group_mut(&mut self, id: &str) -> Option<&mut Group> {
        if let Err(why) = self.wake_group(id) {
            eprintln!("{}", why);
            return None;
        }
        self.groups.get_mut(id)
    }

    /// Nest `child_id` inside `parent_id`. No cycle rejection here — same
    /// convention as feature dependencies (`has_cycle`/`validate_feature`):
    /// mutation never refuses, `validate_group` is what surfaces a cycle.
    /// The one exception is direct self-containment, rejected inline since
    /// it's a free O(1) check and never a legitimate group shape.
    pub fn add_child_group(&mut self, parent_id: &str, child_id: &str) -> Result<(), String> {
        if parent_id == child_id {
            return Err(format!("group {} cannot contain itself", parent_id));
        }
        if !self.groups.contains_key(parent_id) {
            return Err(format!("group {} not found", parent_id));
        }
        if !self.groups.contains_key(child_id) {
            return Err(format!("group {} not found", child_id));
        }
        let child = GroupChild::Group(child_id.to_string());
        if let Some(parent) = self.get_group_mut(parent_id) {
            if !parent.children.contains(&child) {
                parent.children.push(child);
            }
        }
        Ok(())
    }

    pub fn remove_child_group(&mut self, parent_id: &str, child_id: &str) {
        if let Some(parent) = self.get_group_mut(parent_id) {
            parent
                .children
                .retain(|c| c != &GroupChild::Group(child_id.to_string()));
        }
    }

    /// Groups whose `children` list this group's id — the derived
    /// replacement for the old stored `Phase.release_id` pointer.
    pub fn group_parents(&self, group_id: &str) -> Vec<String> {
        let target = GroupChild::Group(group_id.to_string());
        self.groups
            .values()
            .filter(|g| g.children.contains(&target))
            .map(|g| g.id.clone())
            .collect()
    }

    /// Load a plan store.
    ///
    /// A delegation: everything about the on-disk shape lives in
    /// [`crate::plan`], and this signature is what keeps that true of the
    /// whole tree above it — no call site knows the ledger stopped being one
    /// opaque binary blob.
    ///
    /// The contract is unchanged from the blob: a `path` that does not exist
    /// is an empty database and nothing is created, so a read-only invocation
    /// in an unrelated repository leaves no plan store behind. What is new is
    /// that a *damaged* store still refuses to load rather than loading
    /// partially, and that a store written by a newer forgectl loads anyway.
    /// The configuration is resolved here rather than in [`crate::plan::load`],
    /// which stays a pure store reader: every one of this function's callers
    /// gets a correct trunk and CI command with no edit, and `Database::new()`
    /// in the plan tests still touches neither git nor the environment. The
    /// cost is one `git rev-parse` per load; `forgectl` pays it once by going
    /// through [`load_with_config`](Self::load_with_config) with the
    /// configuration it already had to resolve to find this path.
    pub fn load(path: &Path) -> Result<Self, String> {
        let config = crate::config::resolve_from_process(&crate::config::Overrides::default())?;
        Self::load_with_config(path, config)
    }

    /// [`load`](Self::load) for a caller that has already resolved the
    /// configuration — which `forgectl` has, because `--db` and the project file's
    /// `plan_path` are what told it which store to load.
    pub fn load_with_config(path: &Path, config: crate::config::Config) -> Result<Self, String> {
        let (mut db, state) = crate::plan::load(path)?;
        db.store = std::cell::RefCell::new(state);
        db.config = config;
        Ok(db)
    }

    /// Write the database out.
    ///
    /// A delegation, like `load`, and the same reason: the whole shape of the
    /// store lives in [`crate::plan`], so that no caller above this line knows
    /// the ledger stopped being one blob. All eleven `db.save(...)` sites in
    /// workctl, the four the flow engine makes after every agent turn, and
    /// `import_database` are unchanged.
    ///
    /// What changed underneath is worth knowing at this level anyway, because
    /// it is why those unchanged call sites are safe: a save *projects* the
    /// database onto the bytes each plan file should hold and writes only what
    /// differs. A command that touched nothing but derived state — every sync,
    /// every claim — produces no difference, so it writes the node-local
    /// sidecars and returns without a single git subprocess. A command that
    /// did change the plan writes what changed and records it as exactly one
    /// commit.
    ///
    /// One thing a caller does have to know about, because it changes what a
    /// call to this can *cost*: a save takes the store's write lock and holds
    /// it until it returns, so a save made while another process is writing
    /// the same store blocks until that one is done, and refuses — with the
    /// retryable outcome — if it is still waiting a minute later. Nothing
    /// above this line locks, and `load` never does, precisely so that a
    /// process holding a `Database` open for minutes does not exclude the
    /// children it spawns. See [`crate::plan::save`].
    ///
    /// `&self` with the store state behind a `RefCell` is what keeps the
    /// signature: the baseline a save adopts afterwards is bookkeeping about
    /// the file, not a change to the database.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let mut state = self.store.borrow_mut();
        crate::plan::save(path, self, &mut state)
    }

    /// What the most recent [`save`](Self::save) did — and, if it did not
    /// happen, whether running the same command again would make it happen.
    ///
    /// `save` returns `Result<(), String>` and is pinned to that shape, so a
    /// caller who wants to *act* on a failure rather than print it has nothing
    /// to branch on but prose. This is the branch. It matters because every
    /// `forgectl` mutation used to print its save failure and exit 0: a refused
    /// mutation, a store at a format this build must not write, and a clean
    /// success were one event to the plugin's commands, to `workctl`'s
    /// subprocess hand-offs and to the supervisor, while the mutation itself
    /// lived only in the memory of a process about to exit.
    ///
    /// See [`plan::SaveOutcome`](crate::plan::SaveOutcome) for where the line
    /// between the two failing answers is drawn. A database that has never
    /// been saved answers `Saved`, because "nothing has gone wrong" is the
    /// truth about it.
    pub fn last_save_outcome(&self) -> crate::plan::SaveOutcome {
        self.store.borrow().last_save
    }

    /// Make the next [`save`](Self::save) to `path` *replace* what is there
    /// rather than merge into it.
    ///
    /// A save deletes the files its baseline holds and its projection does
    /// not, so a database that never loaded — an import's, built from a JSON
    /// envelope — has nothing to delete and leaves every entity already on
    /// disk in place. That is a merge wearing the word "overwrite", and on the
    /// one command that exists for disaster recovery it silently resurrects
    /// whatever the backup was taken to be rid of.
    ///
    /// `&self` for the same reason `save` takes it: which bytes the store held
    /// a moment ago is bookkeeping about the file, not a change to the model.
    /// Deliberately **not** folded into `save`: a save that adopted the disk
    /// as its own baseline would be a save with no concurrency check left in
    /// it, since the check is precisely a comparison against what this
    /// database read. Replacing is a thing a caller asks for out loud.
    pub fn adopt_store_baseline(&self, path: &Path) -> Result<(), String> {
        let mut state = self.store.borrow_mut();
        crate::plan::adopt_baseline(path, &mut state)
    }

    // --- The archive ---

    /// Read an archived feature's file and put the real record in place of the
    /// stub the load left there.
    ///
    /// A no-op — and `Ok(())` — for an id that is active, already thawed, or
    /// not in this database at all, which is what lets a caller thaw before it
    /// knows whether it needs to.
    ///
    /// **A thaw does not make the record writable, and that is the point.** It
    /// stays out of the projection and out of the baseline, so the save that
    /// follows leaves its file byte for byte as it found it. `show-feature`,
    /// `plan-position` and `export` may therefore read the whole archive for
    /// free: without the separation, reading a record would admit it to the
    /// projection, where it is re-emitted from the model rather than copied —
    /// and an archived file written by an older format version, edited by a
    /// human, or moved by hand would be silently rewritten by a query.
    /// [`wake_feature`](Self::wake_feature) is what mutation calls instead.
    ///
    /// The derived half of the record survives the swap. `load` hydrates
    /// `derived.json` onto the *stub*, and the plan file carries none of those
    /// fields by construction, so replacing the record with the file's own
    /// would zero `branch_sha`, `merge_commit`, the CI results and the review
    /// verdict — and the next `sidecar::write` would read that as this process
    /// having deleted the entry and drop it from disk. `merge_commit` has no
    /// other copy for an archived feature: the plan file records the *outcome*,
    /// not the sha.
    pub fn thaw_feature(&mut self, id: &str) -> Result<(), String> {
        let mut state = self.store.borrow_mut();
        let Some(mut feature) = crate::plan::thaw_feature(&mut state, id)? else {
            return Ok(());
        };
        if let Some(hydrated) = self.features.get(id) {
            crate::plan::sidecar::DerivedFeature::from_feature(hydrated).apply(&mut feature);
        }
        self.features.insert(id.to_string(), feature);
        Ok(())
    }

    /// [`thaw_feature`](Self::thaw_feature) for a group. A group has no
    /// derived half, so there is nothing to carry across.
    pub fn thaw_group(&mut self, id: &str) -> Result<(), String> {
        let mut state = self.store.borrow_mut();
        if let Some(group) = crate::plan::thaw_group(&mut state, id)? {
            self.groups.insert(id.to_string(), group);
        }
        Ok(())
    }

    /// Read an archived feature *and* hand its file to the next save, so a
    /// change to it is written and a move of it is a move.
    ///
    /// An archived record loads as a stub: its id, the month it is filed
    /// under, and every other field empty for want of reading. Handing that
    /// out mutably is the one way a deferred read can lose work — a
    /// `group-add-feature` against an archived group would append to an empty
    /// child list, and a record that is never projected takes the new child
    /// down with it, silently, while the command prints success. So every
    /// `&mut` accessor comes through here, and one that cannot read the file
    /// refuses the reference rather than handing back the stub.
    ///
    /// A no-op for anything already in memory, which is everything but an
    /// archived record nobody has asked about yet.
    pub fn wake_feature(&mut self, id: &str) -> Result<(), String> {
        self.thaw_feature(id)?;
        crate::plan::wake_feature(&mut self.store.borrow_mut(), id)
    }

    /// [`wake_feature`](Self::wake_feature) for a group.
    pub fn wake_group(&mut self, id: &str) -> Result<(), String> {
        self.thaw_group(id)?;
        crate::plan::wake_group(&mut self.store.borrow_mut(), id)
    }

    /// Thaw every archived group, and say so rather than failing when one of
    /// them cannot be read.
    ///
    /// Groups are the one thing a question about a single archived *feature*
    /// still needs all of: a feature's parent is found by scanning every
    /// group's `children` for a reference to it, and a stub group's children
    /// are empty. There are as many groups as the plan has structure, not as
    /// many as it has history, so this is bounded by shape rather than by age.
    ///
    /// Reading every group is also why a failure here must not be fatal. One
    /// archived group written by a newer forgectl, or one corrupt file, would
    /// otherwise refuse `plan-position` and `validate-feature` for ids that
    /// have nothing to do with it — the opposite of what an archived file's
    /// own diagnostic promises, which is that only the commands needing *that*
    /// record are refused. The unreadable group keeps its stub, its complaint
    /// goes to stderr, and every other group answers.
    pub fn thaw_groups(&mut self) {
        let ids = crate::plan::dormant_group_ids(&self.store.borrow());
        for id in ids {
            if let Err(why) = self.thaw_group(&id) {
                eprintln!("{}", why);
            }
        }
    }

    /// Thaw the whole archive — what `export` needs, because an export that
    /// silently dropped everything that ever shipped would make
    /// `export | import` a data-loss operation rather than a backup.
    pub fn thaw_all(&mut self) -> Result<(), String> {
        self.thaw_groups();
        let ids = crate::plan::dormant_feature_ids(&self.store.borrow());
        for id in ids {
            self.thaw_feature(&id)?;
        }
        Ok(())
    }

    /// Take a `wontfix` feature back out of the archive and into the active
    /// set.
    ///
    /// The file movement is not done here and does not need to be: the save
    /// projects every record it has been given onto the path its completion
    /// date implies, so a feature that is no longer done renders to
    /// `features/<id>.yaml`, the wake put
    /// `archive/<YYYY>/<MM>/features/<id>.yaml` into the baseline, and the
    /// write and the delete land together as one commit that git reads as a
    /// rename.
    ///
    /// Its groups follow it out one at a time and only if they have to. Every
    /// archived group is *read*, because a group that is no longer complete
    /// has to move and there is no way to know which those are without its
    /// children; only the ones that actually stopped being complete are then
    /// woken. Waking all of them instead would re-emit every archived group
    /// file from the model in the same commit as the reopen, which for a file
    /// this build's emitter did not produce is a rewrite of history nobody
    /// asked for.
    ///
    /// **`Merged` is refused, deliberately.** Merged-ness is derived from git —
    /// a `merge_commit`, or the `merge: <id>` subject on trunk — so reopening
    /// a merged feature would be overturned by the next `recompute_status`,
    /// and the record would go straight back into the archive with a status
    /// nobody asked for. Work that follows a merge is new work.
    ///
    /// The status it comes back at is `Proposed` rather than whatever it was
    /// before it was dropped: the derived state that would justify anything
    /// higher — a branch, a green CI run, a review — is stale by however long
    /// the feature spent in the archive, and `recompute_status` lifts it again
    /// as those facts come back.
    pub fn reopen_feature(&mut self, id: &str) -> Result<(), String> {
        // The feature's own record first, and only that one. Reading every
        // archived group before knowing whether the id even exists would make
        // a typo pay for the whole group archive — and refuse outright if any
        // of it were unreadable.
        self.thaw_feature(id)?;

        let Some(feature) = self.features.get(id) else {
            return Err(format!("feature '{}' not found", id));
        };
        match feature.status {
            FeatureStatus::Wontfix => {}
            FeatureStatus::Merged => {
                return Err(format!(
                    "'{}' was merged, and merged is read back from git rather than \
                     recorded, so reopening it would not stick — the next sync would \
                     put it straight back. Work that follows a merge is a new feature.",
                    id
                ));
            }
            other => {
                return Err(format!(
                    "'{}' is {} — it is already in the active set, so there is nothing \
                     to reopen.",
                    id, other
                ));
            }
        }

        // The group tree has to be real before the question "which groups are
        // no longer complete" can be asked of it at all.
        self.thaw_groups();
        self.wake_feature(id)?;
        let feature = self
            .features
            .get_mut(id)
            .expect("the record was just thawed");
        feature.status = FeatureStatus::Proposed;
        feature.archived_at = None;

        let archived_groups = crate::plan::dormant_group_ids(&self.store.borrow());
        for group_id in archived_groups {
            if dag::group_complete(&self.features, &self.groups, &group_id) {
                continue;
            }
            self.wake_group(&group_id)?;
            if let Some(group) = self.groups.get_mut(&group_id) {
                group.archived_at = None;
            }
        }
        Ok(())
    }

    /// Delete a feature's record from the plan, or refuse and name what still
    /// points at it.
    ///
    /// The verb the ledger was missing. Records went in — [`add_feature`] for
    /// `add-feature`, [`adhoc_start`] for `adhoc-start` and `capture`,
    /// `import_database` for a whole plan at once — and nothing took one out,
    /// so the only cleanup available for a record that should never have
    /// existed — a mistyped id, a throwaway from exercising the CLI, a
    /// duplicate filed by two sessions — was `set-status <id> wontfix`. That
    /// is a different statement: `wontfix` records a decision taken about real
    /// work, which is why [`reopen_feature`](Self::reopen_feature) can undo it
    /// and why `archive-status` counts it. Reach for `wontfix` when the work
    /// was real and the answer was no; reach for this when the record is junk.
    ///
    /// [`add_feature`]: Self::add_feature
    /// [`adhoc_start`]: Self::adhoc_start
    ///
    /// **A reference in any of the four fields [`references_to`] checks
    /// refuses the removal outright, and there is no `--force`.** The readers
    /// of a dangling id do not agree about what one is, and the ones that
    /// disagree silently are the ones the selection loop runs.
    /// [`dag::feature_deps_closed`] resolves a dependency with
    /// `features.get(dep_id).is_some_and(|d| d.status.is_done())`, so a
    /// dependent whose dependency was deleted is never ready again; and
    /// [`dag::group_complete`] counts a `GroupChild::Feature` through the same
    /// `is_some_and`, so an all-children-done group listing a deleted id can
    /// never complete. Neither says why — both stalls present as "still
    /// waiting". A dangling id *is* reported by name, but only by commands
    /// somebody has to think to run against the one record that holds it:
    /// [`validate_feature`](Self::validate_feature) pushes
    /// `dependency '<id>' not found`, and
    /// [`adhoc_integrate`](Self::adhoc_integrate) refuses with the same
    /// wording. So a `--force` would buy one tidy command at the price of a
    /// stall the selectors report as ordinary waiting. Unwiring first costs
    /// one command and leaves the plan able to explain itself.
    ///
    /// [`references_to`]: Self::references_to
    ///
    /// Every archived record is read before anything is deleted, and an
    /// unreadable one refuses the removal rather than being skipped. A
    /// finished feature's `dependencies` are as much a reference as an open
    /// one's, and an archive loads as stubs whose dependency lists and child
    /// lists are empty — so answering off the stubs would report "nothing
    /// points at it" by not having looked.
    pub fn remove_feature(&mut self, id: &str) -> Result<(), String> {
        // Before any archive is read: an archived feature is already a stub in
        // the map, so an id nobody ever added is refused without opening a
        // file, and a typo pays nothing.
        if !self.features.contains_key(id) {
            return Err(format!(
                "feature '{}' is not in the plan, so there is nothing to remove.",
                id
            ));
        }
        self.read_the_whole_ledger()?;
        let holders = self.references_to(id);
        if !holders.is_empty() {
            return Err(format!(
                "'{}' cannot be removed: {}. Unwire it first — remove-dependency, \
                 group-remove-feature, set-group-scout-feature, remove-parallel-group — \
                 and remove it after. There is no --force: the selectors read a deleted \
                 id as work that has not finished, so the dependent never becomes ready \
                 and the group never completes, and neither stall says why.",
                id,
                holders.join("; "),
            ));
        }
        // The wake is what makes the delete land for an archived record: it
        // puts the file's own bytes into the baseline, and the projection then
        // has nothing to put at that path, so the save writes a deletion. An
        // active record's file is in the baseline already; the wake is a no-op
        // for it. See `plan::wake_feature` and `plan::Dormancy`.
        self.wake_feature(id)?;
        self.features.remove(id);
        Ok(())
    }

    /// Thaw the whole archive strictly, so a question asked of every record in
    /// the plan is answered by every record in the plan.
    ///
    /// [`thaw_all`](Self::thaw_all) is the same walk with a tolerant group
    /// half: [`thaw_groups`](Self::thaw_groups) prints an unreadable group's
    /// complaint to stderr and leaves its stub, which is right for
    /// `plan-position` — one bad file must not refuse an unrelated id — and
    /// wrong here, because a group whose children could not be read is exactly
    /// a group that cannot be asked whether it lists the id being deleted.
    fn read_the_whole_ledger(&mut self) -> Result<(), String> {
        let group_ids = crate::plan::dormant_group_ids(&self.store.borrow());
        for group_id in group_ids {
            self.thaw_group(&group_id)?;
        }
        let feature_ids = crate::plan::dormant_feature_ids(&self.store.borrow());
        for feature_id in feature_ids {
            self.thaw_feature(&feature_id)?;
        }
        Ok(())
    }

    /// Everything in the plan that names `id`, each phrased as the thing that
    /// holds it rather than as the fact that something does.
    ///
    /// Four fields are checked, and they are named here rather than described
    /// as "all of them": `Feature::dependencies`, `Group::children` through
    /// its `GroupChild::Feature` variant, `Group::scout_feature_id`, and
    /// `ParallelGroup::feature_ids` on each of a group's parallel groups.
    ///
    /// The fields that look like they belong here and do not, each for its own
    /// reason.
    ///
    /// - `Feature::parallel_group` is a parallel group's *name*: `set-parallel-group`
    ///   writes whatever `--group` says straight onto it, and no id is looked up.
    /// - `Group::depends_on` and `GroupChild::Group` hold **group** ids —
    ///   `set-group-depends` refuses a value that is not in `db.groups`.
    /// - `ParallelGroup::depends_on` is the field `schema.rs` pins as "dead in
    ///   the tree and still written". `add-parallel-group` is the only thing
    ///   that constructs a `ParallelGroup` outside tests and it sets that field
    ///   to `Vec::new()`; the only other code touching it is `schema.rs`'s
    ///   round-trip, which copies it. So no command can put a feature id there.
    /// - `Database::select_history` and `Database::remediation_attempts` do
    ///   hold feature ids, and are deliberately not consulted: both are
    ///   node-local derived state, written to `derived.json` by
    ///   `plan::sidecar` rather than to the ledger, and a stale entry in
    ///   either stalls nothing. `select_history` is read by `dag::is_spinning`
    ///   and by `Database::is_spinning` — the same walk, currently with no
    ///   callers in the workspace — and both compare ids for equality;
    ///   `remediation_attempts` is read by `Database::remediation_attempts`,
    ///   a `get(..).copied().unwrap_or(0)`, so an entry for an id nobody
    ///   holds reads as zero attempts.
    ///
    /// Sorted, because `features` and `groups` are `HashMap`s and a refusal
    /// whose wording changes between runs is a refusal nobody can test or
    /// diff.
    fn references_to(&self, id: &str) -> Vec<String> {
        let mut holders = Vec::new();
        for (other_id, feature) in &self.features {
            if other_id != id && feature.dependencies.iter().any(|dep| dep == id) {
                holders.push(format!("feature '{}' depends on it", other_id));
            }
        }
        let as_child = GroupChild::Feature(id.to_string());
        for (group_id, group) in &self.groups {
            if group.children.contains(&as_child) {
                holders.push(format!("group '{}' lists it as a child", group_id));
            }
            if group.scout_feature_id.as_deref() == Some(id) {
                holders.push(format!("group '{}' has it as its scout feature", group_id));
            }
            for parallel in &group.parallel_groups {
                if parallel.feature_ids.iter().any(|fid| fid == id) {
                    holders.push(format!(
                        "group '{}' lists it in parallel group '{}'",
                        group_id, parallel.name
                    ));
                }
            }
        }
        holders.sort();
        holders
    }

    /// Whether this feature is in the archive — asked of the *next* save
    /// rather than of the last load.
    ///
    /// Both halves are needed and each catches a different case. `archived_at`
    /// alone would still call a reopened feature archived, because clearing it
    /// is not what moves the file; `is_done` alone would call a feature merged
    /// thirty seconds ago archived, when its file has not moved yet and will
    /// not until this command saves. The save places files from exactly these
    /// two facts, so a listing that reads them never disagrees with what the
    /// store is about to hold.
    pub fn feature_archived(&self, id: &str) -> bool {
        self.features
            .get(id)
            .is_some_and(|f| f.archived_at.is_some() && f.status.is_done())
    }

    /// [`feature_archived`](Self::feature_archived) for a group. A group is
    /// never archived by anyone's decision — it follows its features in, and
    /// comes back out the moment one of them is not done — so completeness is
    /// the second half here in place of `is_done`.
    pub fn group_archived(&self, id: &str) -> bool {
        self.groups.get(id).is_some_and(|g| g.archived_at.is_some())
            && dag::group_complete(&self.features, &self.groups, id)
    }

    /// What the archive holds, by the month each record is filed under.
    ///
    /// Built from the records already in the maps, so it costs no I/O at all
    /// and spawns no git: a load has already read the archive's directory
    /// names, which is the whole of what this reports.
    ///
    /// The membership test is [`feature_archived`] and [`group_archived`]
    /// rather than `archived_at.is_some()`, so that this and the count of what
    /// is *not* here are two halves of one partition. They come apart
    /// otherwise: a group that has just had its last feature reopened still
    /// carries the date it was filed under — clearing that is not what moves
    /// its file — and would be counted as both archived and active by the same
    /// report.
    ///
    /// [`feature_archived`]: Self::feature_archived
    /// [`group_archived`]: Self::group_archived
    pub fn archive_index(&self) -> BTreeMap<(i64, u32), ArchiveMonth> {
        let mut months: BTreeMap<(i64, u32), ArchiveMonth> = BTreeMap::new();
        for (id, feature) in &self.features {
            if let Some(at) = feature.archived_at.filter(|_| self.feature_archived(id)) {
                months
                    .entry(crate::plan::schema::utc_year_month(at))
                    .or_default()
                    .features
                    .push(id.clone());
            }
        }
        for (id, group) in &self.groups {
            if let Some(at) = group.archived_at.filter(|_| self.group_archived(id)) {
                months
                    .entry(crate::plan::schema::utc_year_month(at))
                    .or_default()
                    .groups
                    .push(id.clone());
            }
        }
        for month in months.values_mut() {
            month.features.sort();
            month.groups.sort();
        }
        months
    }

    // --- DAG queries ---

    pub fn group_complete(&self, group_id: &str) -> bool {
        dag::group_complete(&self.features, &self.groups, group_id)
    }

    pub fn group_blocked(&self, group_id: &str) -> Vec<String> {
        dag::group_blocked(&self.features, &self.groups, group_id)
    }

    pub fn has_group_depends_cycle(&self, group_id: &str, dep: &str) -> bool {
        dag::has_group_depends_cycle(&self.groups, group_id, dep)
    }

    pub fn has_group_containment_cycle(&self, group_id: &str, child: &str) -> bool {
        dag::has_group_containment_cycle(&self.groups, group_id, child)
    }

    pub fn validate_group(&self, group_id: &str) -> Vec<String> {
        let mut errs = Vec::new();
        match self.groups.get(group_id) {
            None => {
                errs.push(format!("group '{}' not found", group_id));
            }
            Some(g) => {
                if g.goal.is_empty() {
                    errs.push("missing goal".to_string());
                }
                for dep in &g.depends_on {
                    if !self.groups.contains_key(dep) {
                        errs.push(format!("depends on nonexistent group '{}'", dep));
                    }
                    if self.has_group_depends_cycle(group_id, dep) {
                        errs.push(format!("depends_on '{}' creates a cycle", dep));
                    }
                }
                for child in &g.children {
                    match child {
                        GroupChild::Feature(fid) => {
                            if !self.features.contains_key(fid) {
                                errs.push(format!("references missing feature '{}'", fid));
                            }
                        }
                        GroupChild::Group(gid) => {
                            if !self.groups.contains_key(gid) {
                                errs.push(format!("references missing group '{}'", gid));
                            }
                            if self.has_group_containment_cycle(group_id, gid) {
                                errs.push(format!("contains '{}', which creates a cycle", gid));
                            }
                        }
                    }
                }
            }
        }
        errs
    }

    pub fn feature_deps_closed(&self, feature_id: &str) -> bool {
        self.features.get(feature_id).is_some_and(|f| {
            f.dependencies.iter().all(|dep_id| {
                self.features
                    .get(dep_id)
                    .is_some_and(|d| d.status.is_done())
            })
        })
    }

    pub fn has_cycle(&self, feature_id: &str, dep: &str) -> bool {
        dag::has_cycle(&self.features, feature_id, dep)
    }

    pub fn status_transition_valid(from: FeatureStatus, to: FeatureStatus) -> bool {
        if to == FeatureStatus::Wontfix || to == FeatureStatus::Merged {
            return true;
        }
        to.ordinal() > from.ordinal()
    }

    pub fn ready_features(&self) -> Vec<String> {
        dag::ready_features(&self.features, &self.groups)
    }

    /// `ready_features`, excluding anything currently claimed by someone
    /// other than `caller`. What `show-ready` uses so a feature someone else
    /// currently holds doesn't show as available.
    pub fn ready_features_for(&self, caller: Option<&str>, now: u64) -> Vec<String> {
        dag::ready_features_for(&self.features, &self.groups, caller, now)
    }

    pub fn check_merge_ready(&self, feature_id: &str) -> Vec<&'static str> {
        let required = &self.config.required_checks.value;
        // Zero filesystem reads for the pre-existing shape (`required_checks`
        // unset, which is every project before `ci-results-keyed-by-config`
        // and every one that has not opted in since): the vector this feeds
        // `dag::check_merge_ready` is empty without ever looking, so this
        // stays exactly as cheap as it always was for `show-plan`'s per-
        // feature loop. Only a project that has named steps pays for the
        // lookup, and only for those steps.
        let steps_at = if required.is_empty() {
            Vec::new()
        } else {
            self.required_step_results(feature_id, required)
        };
        dag::check_merge_ready(
            &self.features,
            feature_id,
            self.config.ci_require_test_evidence.value,
            required,
            &steps_at,
        )
    }

    /// For each name in `required`, the result recorded at this feature's
    /// branch sha under the project's *current* CI configuration — a
    /// workflow definition that has since changed, or an image that has,
    /// simply has no file at that path (`crate::plan::results::ResultKey`),
    /// so it is silently absent from what comes back rather than being
    /// compared and rejected. `check_merge_ready`'s `required-check-missing`
    /// is what a caller sees for both "never ran" and "ran under an old key".
    fn required_step_results(
        &self,
        feature_id: &str,
        required: &[String],
    ) -> Vec<(String, Option<String>, crate::types::StepConclusion)> {
        let Some(f) = self.features.get(feature_id) else {
            return Vec::new();
        };
        let Some(sha) = f.branch_sha.clone() else {
            return Vec::new();
        };
        let Some(store) = self.config.store_path.clone() else {
            return Vec::new();
        };
        let key = crate::plan::results::ResultKey {
            sha,
            workflow: crate::plan::results::WORKFLOW_NAME.to_string(),
            workflow_hash: self.config.ci_workflow_hash(),
            image: self.config.effective_ci_image().to_string(),
        };
        required
            .iter()
            .filter_map(|step| {
                crate::plan::results::read_step_result(&store, &key, step)
                    .map(|record| (step.clone(), Some(record.sha), record.conclusion))
            })
            .collect()
    }

    /// The ready set in pick order. See `dag::ready_ordered`.
    pub fn ready_ordered(&self, caller: Option<&str>, now: u64) -> Vec<String> {
        crate::dag::ready_ordered(
            &self.features,
            &self.groups,
            &self.select_history,
            caller,
            now,
        )
    }

    pub fn select_next(&self, caller: Option<&str>, now: u64) -> Option<String> {
        dag::select_next(
            &self.features,
            &self.groups,
            &self.select_history,
            caller,
            now,
        )
    }

    pub fn select_batch(
        &self,
        caller: Option<&str>,
        now: u64,
        max_speculative: usize,
    ) -> Vec<String> {
        self.select_batch_with_skips(caller, now, max_speculative)
            .picks
    }

    /// [`Database::select_batch`], plus the eligible candidates whose declared
    /// touchpoints kept them out of the wave.
    pub fn select_batch_with_skips(
        &self,
        caller: Option<&str>,
        now: u64,
        max_speculative: usize,
    ) -> dag::SelectedBatch {
        dag::select_batch_with_skips(
            &self.features,
            &self.groups,
            &self.select_history,
            caller,
            now,
            max_speculative,
        )
    }

    /// [`Database::select_batch_with_skips`], plus the full reason for every
    /// ready candidate the wave left out. See [`dag::select_batch_explain`].
    pub fn select_batch_explain(
        &self,
        caller: Option<&str>,
        now: u64,
        max_speculative: usize,
    ) -> dag::BatchExplanation {
        dag::select_batch_explain(
            &self.features,
            &self.groups,
            &self.select_history,
            caller,
            now,
            max_speculative,
        )
    }

    pub fn record_select(&mut self, feature_id: &str) {
        let sha = self
            .features
            .get(feature_id)
            .and_then(|f| f.branch_sha.clone())
            .unwrap_or_default();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.select_history.push(SelectRecord {
            feature_id: feature_id.to_string(),
            branch_sha: sha,
            timestamp: ts,
        });
        let max_history = 20;
        if self.select_history.len() > max_history {
            let drain = self.select_history.len() - max_history;
            self.select_history.drain(..drain);
        }
    }

    pub fn is_spinning(&self, feature_id: &str, threshold: usize) -> bool {
        let recent: Vec<&SelectRecord> = self
            .select_history
            .iter()
            .rev()
            .filter(|r| r.feature_id == feature_id)
            .take(threshold)
            .collect();
        if recent.len() < threshold {
            return false;
        }
        let sha = &recent[0].branch_sha;
        recent.iter().all(|r| r.branch_sha == *sha)
    }

    pub fn remediation_attempts(&self, feature_id: &str) -> u32 {
        self.remediation_attempts
            .get(feature_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn record_remediation(&mut self, feature_id: &str) -> u32 {
        let attempts = self
            .remediation_attempts
            .entry(feature_id.to_string())
            .or_insert(0);
        *attempts += 1;
        *attempts
    }

    pub fn clear_remediation(&mut self, feature_id: &str) {
        self.remediation_attempts.remove(feature_id);
    }

    pub fn validate_feature(&self, feature_id: &str) -> Vec<String> {
        let mut errs = Vec::new();
        match self.features.get(feature_id) {
            None => {
                errs.push(format!("feature '{}' not found", feature_id));
            }
            Some(f) => {
                if f.risk == 0 || f.risk > 10 {
                    errs.push(format!("risk {} out of range 1-10", f.risk));
                }
                if f.acceptance_criteria.is_empty() {
                    errs.push("missing acceptance_criteria".to_string());
                }
                if f.test_plan.is_empty() {
                    errs.push("missing test_plan".to_string());
                }
                if f.problem.is_empty() {
                    errs.push("missing problem".to_string());
                }
                errs.extend(dag::touchpoint_findings(f));
                if f.branch_name.is_empty() {
                    errs.push("missing branch_name".to_string());
                }
                for dep in &f.dependencies {
                    if !self.features.contains_key(dep) {
                        errs.push(format!("dependency '{}' not found", dep));
                    }
                    if self.has_cycle(feature_id, dep) {
                        errs.push(format!("dependency '{}' creates a cycle", dep));
                    }
                }
                let as_child = GroupChild::Feature(feature_id.to_string());
                if !self.groups.values().any(|g| g.children.contains(&as_child)) {
                    errs.push("not assigned to any group".to_string());
                }
            }
        }
        errs
    }

    pub fn group_position(&self, feature_id: &str) -> Option<String> {
        dag::group_position(&self.features, &self.groups, feature_id)
    }

    pub fn bump_to_soonest(&mut self, feature_id: &str) -> Result<String, String> {
        let target_group = dag::bump_to_soonest(&self.features, &self.groups, feature_id)
            .ok_or_else(|| {
                format!(
                    "{}: no sooner group available (deps not closed or already in earliest)",
                    feature_id
                )
            })?;
        let fid = feature_id.to_string();
        let gid = target_group.clone();
        let child = GroupChild::Feature(fid.clone());
        // Remove from every group that currently holds it
        for group in self.groups.values_mut() {
            group.children.retain(|c| c != &child);
        }
        // Add to target group
        if let Some(group) = self.get_group_mut(&gid) {
            group.children.push(child);
        }
        Ok(format!("{}: bumped to group {}", fid, gid))
    }

    pub fn bump_now(&mut self, feature_id: &str) -> Result<String, String> {
        let f = self
            .features
            .get_mut(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        if f.status.is_done() {
            return Err(format!("{}: already done", feature_id));
        }
        f.bumped_now = true;
        Ok(format!("{}: marked for immediate execution", feature_id))
    }

    pub fn clear_bump_now(&mut self, feature_id: &str) {
        if let Some(f) = self.features.get_mut(feature_id) {
            f.bumped_now = false;
        }
    }

    pub fn adhoc_start(&mut self, feature_id: &str, branch_name: &str) -> Result<String, String> {
        if self.features.contains_key(feature_id) {
            return Err(format!("feature {} already exists", feature_id));
        }
        let feature = Feature {
            id: feature_id.to_string(),
            problem: format!("adhoc: {}", feature_id),
            branch_name: branch_name.to_string(),
            status: FeatureStatus::InProgress,
            archived_at: None,
            acceptance_criteria: Vec::new(),
            test_plan: Vec::new(),
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            parallel_safe: true,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 3,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: true,
            bumped_now: false,
            claimed_by: None,
            claimed_at: None,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_head_sha: None,
            ci_run_id: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
            ci_output: None,
        };
        self.add_feature(feature);
        Ok(format!(
            "adhoc feature {} created (branch: {})",
            feature_id, branch_name
        ))
    }

    pub fn adhoc_integrate(&mut self, feature_id: &str, group_id: &str) -> Result<String, String> {
        let f = self
            .features
            .get(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        if !f.adhoc {
            return Err(format!("{}: not an adhoc feature", feature_id));
        }
        if !self.groups.contains_key(group_id) {
            return Err(format!("group {} not found", group_id));
        }
        // Validate deps
        let deps: Vec<String> = f.dependencies.clone();
        for dep in &deps {
            if !self.features.contains_key(dep) {
                return Err(format!("dependency '{}' not found", dep));
            }
        }
        let fid = feature_id.to_string();
        let gid = group_id.to_string();
        let f = self.features.get_mut(&fid).unwrap();
        f.adhoc = false;
        let child = GroupChild::Feature(fid.clone());
        if let Some(group) = self.get_group_mut(&gid) {
            if !group.children.contains(&child) {
                group.children.push(child);
            }
        }
        Ok(format!("{}: integrated into group {}", fid, gid))
    }

    // --- Flow control ---

    /// Register a flow, always as a new `Live` version.
    ///
    /// `vendor` is the flow's own default vendor override (used when another
    /// flow nest-runs this one via `@skill:<id>`); `None` means "inherit
    /// whatever vendor the referencing execution is already using".
    pub fn register_flow(
        &mut self,
        id: &str,
        name: &str,
        vendor: Option<String>,
        raw_yaml: &str,
        steps: Vec<FlowStep>,
    ) -> u32 {
        let version = self
            .flow_apply_version(
                id,
                name,
                raw_yaml,
                steps,
                NewVersionMeta {
                    status: VersionStatus::Live,
                    origin: VersionOrigin::Human,
                    note: None,
                },
            )
            .expect("registering a flow can never fail the way a rewrite proposal can");
        if let Some(flow) = self.flows.get_mut(id) {
            flow.vendor = vendor;
        }
        version
    }

    /// Store a new version of flow `id`. Only when `status` is `Live` does it
    /// overwrite the flow's denormalized `steps`/`raw_yaml`/`live_version` (and
    /// flip any prior `Live` version to `Superseded`) — a `Pending` draft is
    /// stored but never touches what `flow_start`/`flow_current_prompt`/
    /// `flow_advance` serve. This is the single mechanism behind both
    /// `register_flow` (always Live) and a proposed rewrite (Live by default,
    /// Pending with `--draft`).
    ///
    /// A `Pending` version for an id that doesn't exist yet is rejected — a
    /// rewrite can only revise a flow that's already registered, never invent
    /// one.
    pub fn flow_apply_version(
        &mut self,
        id: &str,
        name: &str,
        raw_yaml: &str,
        steps: Vec<FlowStep>,
        meta: NewVersionMeta,
    ) -> Result<u32, String> {
        let NewVersionMeta {
            status,
            origin,
            note,
        } = meta;
        if status != VersionStatus::Live && !self.flows.contains_key(id) {
            return Err(format!(
                "flow {} not found; a draft can only revise an existing flow",
                id
            ));
        }
        let now = now_secs();
        let flow = self
            .flows
            .entry(id.to_string())
            .or_insert_with(|| RegisteredFlow {
                id: id.to_string(),
                name: name.to_string(),
                steps: Vec::new(),
                description: String::new(),
                tags: Vec::new(),
                vendor: None,
                raw_yaml: String::new(),
                live_version: 0,
                versions: Vec::new(),
                created_at: now,
                updated_at: now,
            });
        let version = flow.versions.iter().map(|v| v.version).max().unwrap_or(0) + 1;
        flow.versions.push(FlowVersion {
            version,
            raw_yaml: raw_yaml.to_string(),
            steps,
            status,
            created_at: now,
            origin,
            note,
        });
        if status == VersionStatus::Live {
            // Reuse flow_set_live's flip-old-Live-to-Superseded-and-refresh
            // logic rather than duplicating it here — it's safe to call even
            // though `version` was just pushed as Live: the flip loop there
            // supersedes every Live version unconditionally (this one
            // included) and then explicitly re-sets the target back to Live,
            // so a target that's already Live is a net no-op.
            self.flow_set_live(id, version)?;
            if let Some(flow) = self.flows.get_mut(id) {
                flow.name = name.to_string();
            }
        }
        Ok(version)
    }

    /// Flip version `version` of flow `id` to `Live`, refreshing the flow's
    /// denormalized fields from it. Shared primitive behind promote/rollback —
    /// they differ only in which source status they accept.
    fn flow_set_live(&mut self, id: &str, version: u32) -> Result<String, String> {
        let flow = self
            .flows
            .get_mut(id)
            .ok_or_else(|| format!("flow {} not found", id))?;
        let Some(target) = flow.versions.iter().find(|v| v.version == version).cloned() else {
            return Err(format!("flow {} has no version {}", id, version));
        };
        for v in flow.versions.iter_mut() {
            if v.status == VersionStatus::Live {
                v.status = VersionStatus::Superseded;
            }
        }
        if let Some(v) = flow.versions.iter_mut().find(|v| v.version == version) {
            v.status = VersionStatus::Live;
        }
        // Name isn't versioned — only content is. Promote/rollback change which
        // version's steps/YAML are served; the flow's display name is unaffected.
        flow.steps = target.steps;
        flow.raw_yaml = target.raw_yaml;
        flow.live_version = version;
        flow.updated_at = now_secs();
        Ok(format!("flow {} version {} is now live", id, version))
    }

    /// Promote a pending draft to live. Rejects anything not currently
    /// `Pending` so an already-live or superseded version can't be
    /// "re-approved" by mistake.
    pub fn flow_promote(&mut self, id: &str, version: u32) -> Result<String, String> {
        let flow = self
            .flows
            .get(id)
            .ok_or_else(|| format!("flow {} not found", id))?;
        let Some(target) = flow.versions.iter().find(|v| v.version == version) else {
            return Err(format!("flow {} has no version {}", id, version));
        };
        if target.status != VersionStatus::Pending {
            return Err(format!(
                "flow {} version {} is not pending (status: {:?})",
                id, version, target.status
            ));
        }
        self.flow_set_live(id, version)
    }

    /// Reactivate a previously-live version. Rejects `Pending` (point at
    /// `flow_promote` instead); rolling back to the version that's already
    /// live is a harmless no-op.
    pub fn flow_rollback(&mut self, id: &str, version: u32) -> Result<String, String> {
        let flow = self
            .flows
            .get(id)
            .ok_or_else(|| format!("flow {} not found", id))?;
        let Some(target) = flow.versions.iter().find(|v| v.version == version) else {
            return Err(format!("flow {} has no version {}", id, version));
        };
        match target.status {
            VersionStatus::Pending => Err(format!(
                "flow {} version {} is pending, not previously live — use `flow approve` instead",
                id, version
            )),
            VersionStatus::Live => Ok(format!("flow {} version {} is already live", id, version)),
            VersionStatus::Superseded => self.flow_set_live(id, version),
        }
    }

    pub fn flow_versions_list(&self, id: &str) -> Option<&[FlowVersion]> {
        self.flows.get(id).map(|f| f.versions.as_slice())
    }

    pub fn flow_start(&mut self, flow_id: &str) -> Result<String, String> {
        self.flow_start_with_options(flow_id, StartOptions::default())
    }

    pub fn flow_start_with_options(
        &mut self,
        flow_id: &str,
        opts: StartOptions,
    ) -> Result<String, String> {
        let flow = self
            .flows
            .get(flow_id)
            .ok_or_else(|| format!("flow {} not found", flow_id))?;
        let start_step_id = if flow.is_scheduled() {
            // For a scheduled flow, find the first wave of ready steps (those
            // with no `needs:` dependencies) and set the first one as
            // `current_step`. `flow_advance_on` will walk to the next ready
            // step after each one completes, using `ready_among` from the
            // shared DAG engine.
            let needs: HashMap<String, Vec<String>> = flow
                .steps
                .iter()
                .map(|s| (s.id.clone(), s.needs.clone()))
                .collect();
            let ready = crate::dag::ready_among(&needs, &HashSet::new());
            ready.into_iter().next().ok_or_else(|| {
                format!(
                    "flow {} is a scheduled flow but no step is ready \
                     (all steps have unmet needs)",
                    flow_id
                )
            })?
        } else {
            flow.steps
                .first()
                .ok_or_else(|| format!("flow {} has no steps", flow_id))?
                .id
                .clone()
        };
        // A millisecond stamp alone collides: starting several executions in the
        // same millisecond — routine when a batch of features begins together —
        // produced one id, so each insert silently overwrote the last. Suffix
        // until the id is free.
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let mut exec_id = format!("{}-{}", flow_id, stamp);
        let mut suffix = 1;
        while self.flow_executions.contains_key(&exec_id) {
            exec_id = format!("{}-{}-{}", flow_id, stamp, suffix);
            suffix += 1;
        }
        self.flow_executions.insert(
            exec_id.clone(),
            FlowExecution {
                flow_id: flow_id.to_string(),
                state: crate::types::FlowState {
                    current_step: start_step_id,
                    variables: HashMap::new(),
                    executed: Vec::new(),
                    done: false,
                },
                feedback: None,
                budget: opts.budget,
                spend: Spend::default(),
                spin_check: opts.spin_check,
                halted: None,
                apply_to: opts.apply_to,
                apply_var: opts.apply_var,
                apply_draft: opts.apply_draft,
            },
        );
        Ok(exec_id)
    }

    /// Record (overwriting any prior verdict) whether a human judges this
    /// execution to have succeeded. Deliberately not gated on `state.done` — a
    /// human watching the real world can flag a stalled or incomplete run too.
    pub fn flow_record_feedback(
        &mut self,
        exec_id: &str,
        outcome: FeedbackOutcome,
        note: &str,
        recorded_by: Option<&str>,
    ) -> Result<String, String> {
        let exec = self
            .flow_executions
            .get_mut(exec_id)
            .ok_or_else(|| format!("execution {} not found", exec_id))?;
        exec.feedback = Some(HumanFeedback {
            outcome,
            note: note.to_string(),
            recorded_at: now_secs(),
            recorded_by: recorded_by.map(|s| s.to_string()),
        });
        Ok(format!("feedback recorded for {}", exec_id))
    }

    /// Executions of `flow_id` that carry feedback, oldest first.
    pub fn flow_feedback_for(&self, flow_id: &str) -> Vec<(&String, &FlowExecution)> {
        let mut v: Vec<(&String, &FlowExecution)> = self
            .flow_executions
            .iter()
            .filter(|(_, e)| e.flow_id == flow_id && e.feedback.is_some())
            .collect();
        v.sort_by_key(|(_, e)| e.feedback.as_ref().map(|f| f.recorded_at).unwrap_or(0));
        v
    }

    /// Whether the root execution's budget (if any) still has headroom.
    /// Nested executions are charged against their root, so this is always
    /// checked against `root_exec_id`, never the (possibly nested) execution
    /// actually about to make a vendor call.
    pub fn flow_check_budget(&self, root_exec_id: &str) -> Result<(), String> {
        let Some(exec) = self.flow_executions.get(root_exec_id) else {
            return Err(format!("execution {} not found", root_exec_id));
        };
        let Some(budget) = exec.budget else {
            return Ok(());
        };
        if let Some(max_tokens) = budget.max_tokens {
            if exec.spend.tokens >= max_tokens {
                return Err(format!(
                    "budget exhausted: {} of {} tokens used",
                    exec.spend.tokens, max_tokens
                ));
            }
        }
        if let Some(max_usd) = budget.max_usd {
            if exec.spend.usd >= max_usd {
                return Err(format!(
                    "budget exhausted: ${:.4} of ${:.4} used",
                    exec.spend.usd, max_usd
                ));
            }
        }
        Ok(())
    }

    pub fn flow_record_spend(&mut self, root_exec_id: &str, delta: Spend) {
        if let Some(exec) = self.flow_executions.get_mut(root_exec_id) {
            exec.spend.tokens += delta.tokens;
            exec.spend.usd += delta.usd;
        }
    }

    pub fn flow_set_halted(&mut self, exec_id: &str, reason: HaltReason) {
        if let Some(exec) = self.flow_executions.get_mut(exec_id) {
            exec.halted = Some(reason);
        }
    }

    pub fn flow_current_prompt(&self, exec_id: &str) -> Result<String, String> {
        let exec = self
            .flow_executions
            .get(exec_id)
            .ok_or_else(|| format!("execution {} not found", exec_id))?;
        let flow = self
            .flows
            .get(&exec.flow_id)
            .ok_or_else(|| format!("flow {} not found", exec.flow_id))?;
        let step = flow
            .steps
            .iter()
            .find(|s| s.id == exec.state.current_step)
            .ok_or_else(|| {
                format!(
                    "step {} not found in flow {}",
                    exec.state.current_step, exec.flow_id
                )
            })?;

        let mut prompt = step.prompt.clone();
        for (name, value) in &exec.state.variables {
            let placeholder = format!("${{{}}}", name);
            prompt = prompt.replace(&placeholder, value);
        }
        Ok(prompt)
    }

    pub fn flow_advance(
        &mut self,
        exec_id: &str,
        response: &str,
    ) -> Result<Option<String>, String> {
        self.flow_advance_on(exec_id, response, None, 0)
    }

    /// [`flow_advance`](Self::flow_advance) with the two facts the record keeps
    /// about *where* and *when* a step ran.
    ///
    /// Split rather than added to the original signature because every caller
    /// that has neither — the tests, and `workctl` until a node has an
    /// identity (`node-identity`, E4) — should not have to pass two `None`s to
    /// say so. `node` is the host that produced the reply; `now` is unix
    /// seconds, and `0` means "not kept", which reads back as `None` rather
    /// than as the epoch.
    pub fn flow_advance_on(
        &mut self,
        exec_id: &str,
        response: &str,
        node: Option<&str>,
        now: u64,
    ) -> Result<Option<String>, String> {
        let exec = self
            .flow_executions
            .get_mut(exec_id)
            .ok_or_else(|| format!("execution {} not found", exec_id))?;
        if exec.state.done {
            return Err("flow already done".to_string());
        }
        // Without this, a manual `workctl flow advance` bypasses a halt
        // entirely: the automated flow_engine loop checks `halted` before
        // continuing, but nothing stopped a human or script from feeding a
        // response straight into an over-budget or judged-stalled execution.
        if let Some(reason) = &exec.halted {
            return Err(format!("flow halted ({:?}); cannot advance", reason));
        }

        let flow = self
            .flows
            .get(&exec.flow_id)
            .ok_or_else(|| format!("flow {} not found", exec.flow_id))?;
        let step = flow
            .steps
            .iter()
            .find(|s| s.id == exec.state.current_step)
            .ok_or_else(|| format!("step {} not found", exec.state.current_step))?;

        let parsed: Option<serde_json::Value> = match step.expect {
            crate::types::FlowExpect::Json => Some(
                serde_json::from_str(response).map_err(|e| format!("JSON parse error: {}", e))?,
            ),
            crate::types::FlowExpect::Text => None,
        };

        // Capture output variable
        let mut variables = Vec::new();
        if let Some(ref output_name) = step.output {
            let value = if let Some(ref json) = parsed {
                json.as_str().map(|s| s.to_string()).unwrap_or_else(|| {
                    serde_json::to_string(json).unwrap_or_else(|_| response.to_string())
                })
            } else {
                response.to_string()
            };
            exec.state
                .variables
                .insert(output_name.clone(), value.clone());
            variables.push(crate::types::FlowVariable {
                name: output_name.clone(),
                value,
            });
        }

        // The object routing reads. A prompt step's outcome *is* its parsed
        // reply, which is what keeps today's branches meaning exactly what
        // they meant before outcomes existed; a text step gets the `{text}`
        // shape the DSL document specifies, which is the first time a text
        // step has been routable by anything but `default` at all.
        //
        // A run step is the one case where the two levels come apart: its
        // reply is the outcome object the executor produced, so the conclusion
        // is the exit status recorded inside it and not the fact that a reply
        // arrived at all. See `StepOutcome::run`.
        let outcome = match (step.kind(), parsed.as_ref()) {
            (crate::types::StepKind::Run, Some(json)) => {
                crate::types::StepOutcome::run(json.clone())
            }
            (_, Some(json)) => crate::types::StepOutcome::success(json.clone()),
            (_, None) => crate::types::StepOutcome::text(response),
        };

        // A step became current when the step before it finished, so that is
        // its start — exactly true for a routed flow, and `None` for the first
        // step of an execution, whose start nothing observed.
        let started_at = exec.state.executed.last().and_then(|e| e.finished_at);

        // Record execution. Truncated for persistence, not for use: the
        // untruncated value was already captured into `exec.state.variables`
        // above, for anything that interpolates it into a later prompt.
        exec.state.executed.push(crate::types::FlowExecutedStep {
            step_id: step.id.clone(),
            response: truncate_chars(response, MAX_PERSISTED_STEP_RESPONSE_CHARS),
            parsed: parsed
                .as_ref()
                .map(|v| truncate_chars(&v.to_string(), MAX_PERSISTED_STEP_RESPONSE_CHARS)),
            variables,
            status: crate::types::StepStatus::Completed,
            conclusion: outcome.conclusion.clone(),
            started_at,
            finished_at: (now > 0).then_some(now),
            node: node.map(|n| n.to_string()),
        });

        // Route to next step. Scheduled and routed flows dispatch
        // differently: a scheduled flow uses the DAG scheduler (needs graph +
        // `ready_among`); a routed flow follows `branches`/`default` via
        // `route_skipping`.
        let result = if flow.is_scheduled() {
            Self::advance_scheduled(&mut exec.state, &flow.steps, &outcome, node, now)
        } else {
            // `default` is the fallthrough for a routed step whose branches
            // all declined; a text step has no value to compare and so takes
            // `default`, then its first branch, as it always has.
            let next_id = if parsed.is_some() {
                crate::dag::evaluate_branches_on_outcome(&outcome, &step.branches)
                    .or_else(|| step.default.as_ref().cloned())
            } else {
                step.default
                    .as_ref()
                    .cloned()
                    .or_else(|| step.branches.first().map(|b| b.goto.clone()))
            };

            let flow_steps = flow.steps.clone();
            Self::route_skipping(&mut exec.state, &flow_steps, next_id, &outcome, node, now)
        };
        Ok(result)
    }

    /// After recording a scheduled step's result, find the next ready step
    /// in the DAG. Steps are ready when all their `needs:` are satisfied by
    /// the `executed` record. When multiple steps are ready, the first
    /// (alphabetically) is returned as `current_step`; the caller's loop
    /// will reach the others via subsequent `flow_advance_on` calls. When
    /// no steps remain, `state.done` is set and `None` is returned.
    fn advance_scheduled(
        state: &mut crate::types::FlowState,
        steps: &[crate::types::FlowStep],
        upstream: &crate::types::StepOutcome,
        node: Option<&str>,
        now: u64,
    ) -> Option<String> {
        let executed_set: HashSet<String> =
            state.executed.iter().map(|e| e.step_id.clone()).collect();
        let needs: HashMap<String, Vec<String>> = steps
            .iter()
            .map(|s| (s.id.clone(), s.needs.clone()))
            .collect();
        let ready = crate::dag::ready_among(&needs, &executed_set);

        // Walk ready steps, skipping any whose `if:` condition is false.
        for step_id in &ready {
            let step = match steps.iter().find(|s| s.id == *step_id) {
                Some(s) => s,
                None => continue,
            };
            if let Some(ref cond) = step.if_condition {
                if !crate::conditions::evaluate_condition_on_outcome(cond, upstream) {
                    state.executed.push(crate::types::FlowExecutedStep {
                        step_id: step.id.clone(),
                        response: String::new(),
                        parsed: None,
                        variables: Vec::new(),
                        status: crate::types::StepStatus::Completed,
                        conclusion: crate::types::StepConclusion::Skipped,
                        started_at: None,
                        finished_at: (now > 0).then_some(now),
                        node: node.map(|n| n.to_string()),
                    });
                    continue;
                }
            }
            state.current_step = step.id.clone();
            return Some(state.current_step.clone());
        }

        state.done = true;
        None
    }

    /// Land on the next step that actually runs, recording every `if:`-false
    /// step it passes as [`StepConclusion::Skipped`].
    ///
    /// A skipped step is *recorded and not run*, which is the distinction the
    /// Actions idiom rests on: `if: failure()` triage that never fires still
    /// has to be visible in the record, or "nothing ran" and "the guard was
    /// false" look the same afterwards.
    ///
    /// The successor of a skipped step is its `default`, and failing that the
    /// step written after it — never its branches, which describe routing on
    /// an outcome it never produced. That is the same rule as "a routed flow
    /// is the scheduled flow where every step needs the one before it", read
    /// for the case where the step is not there.
    ///
    /// The skipped steps are evaluated against the outcome of the last step
    /// that *ran*, not against each other: `if:` is a condition over the
    /// upstream outcome, and a skip produces none.
    fn route_skipping(
        state: &mut crate::types::FlowState,
        steps: &[crate::types::FlowStep],
        first: Option<String>,
        upstream: &crate::types::StepOutcome,
        node: Option<&str>,
        now: u64,
    ) -> Option<String> {
        let mut next_id = first;
        // Bounded by the step count: every iteration consumes one step by
        // skipping it, and a `default` that points backwards would otherwise
        // spin here forever rather than in the engine above.
        for _ in 0..=steps.len() {
            let next = match next_id {
                Some(n) => n,
                None => break,
            };
            let (idx, step) = match steps.iter().enumerate().find(|(_, s)| s.id == next) {
                Some(found) => found,
                // A `goto` off the end of the flow ends the execution, which
                // is what it has always meant.
                None => break,
            };
            let runs = match &step.if_condition {
                None => true,
                Some(cond) => crate::conditions::evaluate_condition_on_outcome(cond, upstream),
            };
            if runs {
                state.current_step = step.id.clone();
                return Some(state.current_step.clone());
            }
            state.executed.push(crate::types::FlowExecutedStep {
                step_id: step.id.clone(),
                response: String::new(),
                parsed: None,
                variables: Vec::new(),
                status: crate::types::StepStatus::Completed,
                conclusion: crate::types::StepConclusion::Skipped,
                started_at: None,
                finished_at: (now > 0).then_some(now),
                node: node.map(|n| n.to_string()),
            });
            next_id = step
                .default
                .clone()
                .or_else(|| steps.get(idx + 1).map(|s| s.id.clone()));
        }
        state.done = true;
        None
    }

    pub fn flow_list_executions(
        &self,
        flow_id: &str,
    ) -> Vec<(&String, &crate::types::FlowExecution)> {
        self.flow_executions
            .iter()
            .filter(|(_, exec)| exec.flow_id == flow_id)
            .collect()
    }

    pub fn flows_list(&self) -> Vec<&crate::types::RegisteredFlow> {
        self.flows.values().collect()
    }

    pub fn flow_get(&self, flow_id: &str) -> Option<&crate::types::RegisteredFlow> {
        self.flows.get(flow_id)
    }

    /// Registered flow ids referenced via `@skill:<id>` anywhere in `prompt`.
    ///
    /// Pure lookup only — actually running a referenced flow means spawning a
    /// vendor, which is I/O and so lives in `workctl`'s flow_engine, not here
    /// (forge-core stays zero-I/O). This just tells the caller which ids to
    /// resolve.
    ///
    /// Tokenizes the text after each `@skill:` (taking the maximal run of
    /// alphanumeric/`-`/`_` characters as the id) rather than checking
    /// `prompt.contains("@skill:<id>")` per registered id — the substring
    /// form is a real bug for ids sharing a prefix (`review` vs
    /// `review-v2`): `@skill:review-v2` also contains `@skill:review`, so
    /// both would match and the shorter id's output would get spliced into
    /// the middle of the longer id's token.
    pub fn referenced_flow_ids(&self, prompt: &str) -> Vec<String> {
        const PREFIX: &str = "@skill:";
        let mut ids = Vec::new();
        let mut rest = prompt;
        while let Some(pos) = rest.find(PREFIX) {
            let after = &rest[pos + PREFIX.len()..];
            let end = after
                .find(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(after.len());
            let id = &after[..end];
            if !id.is_empty()
                && self.flows.contains_key(id)
                && !ids.iter().any(|i: &String| i == id)
            {
                ids.push(id.to_string());
            }
            rest = &after[end..];
        }
        ids
    }

    // --- Agent vendors ---

    pub fn vendor_register(
        &mut self,
        id: &str,
        binary: &str,
        args: Vec<String>,
        prompt_delivery: PromptDelivery,
        output: VendorOutput,
        error_field: Option<String>,
    ) -> Result<String, String> {
        if self.vendors.contains_key(id) {
            return Err(format!("vendor {} already exists", id));
        }
        if prompt_delivery == PromptDelivery::Arg && !args.iter().any(|a| a.contains("{prompt}")) {
            return Err(
                "arg delivery needs a {prompt} placeholder in --args (or use --prompt-via stdin)"
                    .to_string(),
            );
        }
        let now = now_secs();
        self.vendors.insert(
            id.to_string(),
            RegisteredVendor {
                id: id.to_string(),
                binary: binary.to_string(),
                args,
                prompt_delivery,
                output,
                error_field,
                usage_tokens_field: None,
                usage_cost_field: None,
                created_at: now,
                updated_at: now,
            },
        );
        Ok(format!("vendor {} registered", id))
    }

    /// Set which top-level JSON fields (if any) report token/cost usage, so
    /// `flow_check_budget`/`flow_record_spend` can track spend for this
    /// vendor. Separate from `vendor_register` so existing registrations
    /// (including every built-in preset) don't need to change shape.
    pub fn vendor_set_usage_fields(
        &mut self,
        id: &str,
        tokens_field: Option<String>,
        cost_field: Option<String>,
    ) -> Result<String, String> {
        let vendor = self
            .vendors
            .get_mut(id)
            .ok_or_else(|| format!("vendor {} not found", id))?;
        vendor.usage_tokens_field = tokens_field;
        vendor.usage_cost_field = cost_field;
        vendor.updated_at = now_secs();
        Ok(format!("vendor {} usage fields updated", id))
    }

    pub fn vendor_get(&self, id: &str) -> Option<&RegisteredVendor> {
        self.vendors.get(id)
    }

    pub fn vendor_list(&self) -> Vec<&RegisteredVendor> {
        let mut v: Vec<&RegisteredVendor> = self.vendors.values().collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    }

    pub fn vendor_delete(&mut self, id: &str) -> Result<String, String> {
        if self.vendors.remove(id).is_some() {
            Ok(format!("vendor {} deleted", id))
        } else {
            Err(format!("vendor {} not found", id))
        }
    }

    // --- Audit (pure, no I/O) ---

    pub fn audit_features_pure(&self) -> Vec<String> {
        dag::audit_features(&self.features, &self.groups)
    }

    pub fn audit_groups(&self) -> Vec<String> {
        dag::audit_groups(&self.features, &self.groups)
    }

    pub fn audit_gates(&self) -> Vec<String> {
        dag::audit_gates(&self.features)
    }
}

// --- Tests ---

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FeatureKind;
    use crate::plan::test_support::scratch_name;

    fn make_feature(id: &str) -> Feature {
        Feature {
            archived_at: None,
            id: id.to_string(),
            problem: format!("problem {}", id),
            branch_name: format!("feature/{}", id),
            status: FeatureStatus::Proposed,
            acceptance_criteria: vec!["crit 1".to_string()],
            test_plan: vec!["test 1".to_string()],
            agent_handoff: "do stuff".to_string(),
            dependencies: Vec::new(),
            parallel_safe: false,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 5,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            draft: true,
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
            ci_run_id: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
            ci_output: None,
        }
    }

    /// Lay `db` out as a plan store at `store`, so a persistence test can go
    /// on testing what it always tested: the round trip back through
    /// `Database::load`.
    ///
    /// Scaffolding, and only on the writing side — `save` renders the same
    /// projection, but it also bootstraps a git repository, diffs against the
    /// baseline and commits, none of which any of these tests is about. The
    /// reading side under test is the real thing.
    fn seed_store(db: &Database, store: &Path) {
        let files = crate::plan::schema::render(
            db,
            &crate::plan::schema::CompletedAt::default(),
            &crate::plan::Dormancy::default(),
        )
        .expect("the projection must render");
        for (relative, text) in files {
            let path = store.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
        }
        let mut baseline = crate::plan::sidecar::Baseline::default();
        crate::plan::sidecar::write(store, db, &mut baseline).expect("the sidecars must write");
    }

    fn make_group(id: &str) -> Group {
        Group {
            archived_at: None,
            id: id.to_string(),
            name: format!("Group {}", id),
            goal: format!("goal {}", id),
            children: Vec::new(),
            depends_on: Vec::new(),
            completion: crate::types::CompletionRule::AllChildrenDone,
            parallelizable: true,
            serialization_reason: None,
            parallel_groups: Vec::new(),
            scout_feature_id: None,
        }
    }

    fn make_mergeable_feature(id: &str) -> Feature {
        let mut f = make_feature(id);
        f.status = FeatureStatus::Qa;
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        f.mergeable = true;
        f.branch_behind = false;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.ci_head_sha = Some("abc".to_string());
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("abc".to_string());
        f
    }

    // --- Status lifecycle ---

    #[test]
    fn is_done_only_for_merged_and_wontfix() {
        assert!(!FeatureStatus::Proposed.is_done());
        assert!(!FeatureStatus::Specced.is_done());
        assert!(!FeatureStatus::InProgress.is_done());
        assert!(!FeatureStatus::Coded.is_done());
        assert!(!FeatureStatus::Qa.is_done());
        assert!(FeatureStatus::Merged.is_done());
        assert!(FeatureStatus::Wontfix.is_done());
    }

    #[test]
    fn status_parse_roundtrip() {
        for s in &[
            "proposed",
            "specced",
            "wontfix",
            "in-progress",
            "coded",
            "qa",
            "merged",
        ] {
            let parsed: FeatureStatus = s.parse().unwrap();
            assert_eq!(parsed.to_string(), *s);
        }
    }

    #[test]
    fn status_parse_invalid() {
        assert!("bogus".parse::<FeatureStatus>().is_err());
    }

    #[test]
    fn valid_forward_transitions() {
        assert!(Database::status_transition_valid(
            FeatureStatus::Proposed,
            FeatureStatus::Specced
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::Specced,
            FeatureStatus::InProgress
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::InProgress,
            FeatureStatus::Coded
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::Coded,
            FeatureStatus::Qa
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::Qa,
            FeatureStatus::Merged
        ));
    }

    #[test]
    fn backward_transitions_rejected() {
        assert!(!Database::status_transition_valid(
            FeatureStatus::Merged,
            FeatureStatus::Proposed
        ));
        assert!(!Database::status_transition_valid(
            FeatureStatus::Qa,
            FeatureStatus::Coded
        ));
        assert!(!Database::status_transition_valid(
            FeatureStatus::Coded,
            FeatureStatus::Specced
        ));
    }

    #[test]
    fn wontfix_allowed_from_any() {
        assert!(Database::status_transition_valid(
            FeatureStatus::Proposed,
            FeatureStatus::Wontfix
        ));
        assert!(Database::status_transition_valid(
            FeatureStatus::Qa,
            FeatureStatus::Wontfix
        ));
    }

    // --- Feature dependencies ---

    #[test]
    fn feature_deps_closed_no_deps() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        assert!(db.feature_deps_closed("a"));
    }

    #[test]
    fn feature_deps_closed_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        assert!(db.feature_deps_closed("b"));
    }

    #[test]
    fn feature_deps_closed_one_open() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        assert!(!db.feature_deps_closed("b"));
    }

    #[test]
    fn feature_deps_closed_transitive() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        let mut c = make_feature("c");
        c.dependencies = vec!["b".to_string()];
        db.add_feature(c);
        assert!(!db.feature_deps_closed("c"));
        db.features.get_mut("b").unwrap().status = FeatureStatus::Wontfix;
        assert!(db.feature_deps_closed("c"));
    }

    #[test]
    fn feature_deps_closed_missing_dep() {
        let mut db = Database::new();
        let mut b = make_feature("b");
        b.dependencies = vec!["nonexistent".to_string()];
        db.add_feature(b);
        assert!(!db.feature_deps_closed("b"));
    }

    // --- Cycle detection ---

    #[test]
    fn no_cycle_direct() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        assert!(!db.has_cycle("a", "b"));
    }

    #[test]
    fn cycle_direct() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        assert!(db.has_cycle("a", "a"));
    }

    #[test]
    fn cycle_indirect() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.dependencies = vec!["b".to_string()];
        db.add_feature(a);
        let mut b = make_feature("b");
        b.dependencies = vec!["c".to_string()];
        db.add_feature(b);
        db.add_feature(make_feature("c"));
        assert!(db.has_cycle("c", "a"));
    }

    // --- Group completion ---

    #[test]
    fn group_complete_empty() {
        let mut db = Database::new();
        db.add_group(make_group("p1"));
        assert!(db.group_complete("p1"));
    }

    #[test]
    fn group_complete_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut p = make_group("p1");
        p.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p);
        assert!(db.group_complete("p1"));
    }

    #[test]
    fn group_complete_one_open() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        db.add_feature(make_feature("b"));
        let mut p = make_group("p1");
        p.children = vec![
            GroupChild::Feature("a".to_string()),
            GroupChild::Feature("b".to_string()),
        ];
        db.add_group(p);
        assert!(!db.group_complete("p1"));
    }

    #[test]
    fn group_complete_wontfix_counts() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Wontfix;
        db.add_feature(a);
        let mut p = make_group("p1");
        p.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p);
        assert!(db.group_complete("p1"));
    }

    #[test]
    fn group_complete_nonexistent() {
        let db = Database::new();
        assert!(!db.group_complete("nope"));
    }

    // --- Group blocking ---

    #[test]
    fn group_blocked_no_deps() {
        let mut db = Database::new();
        db.add_group(make_group("p1"));
        assert!(db.group_blocked("p1").is_empty());
    }

    #[test]
    fn group_blocked_dep_not_complete() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut p1 = make_group("p1");
        p1.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p1);
        let mut p2 = make_group("p2");
        p2.depends_on = vec!["p1".to_string()];
        db.add_group(p2);
        assert_eq!(db.group_blocked("p2"), vec!["p1"]);
    }

    #[test]
    fn group_blocked_dep_complete() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut p1 = make_group("p1");
        p1.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p1);
        let mut p2 = make_group("p2");
        p2.depends_on = vec!["p1".to_string()];
        db.add_group(p2);
        assert!(db.group_blocked("p2").is_empty());
    }

    #[test]
    fn group_blocked_multiple_deps() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut p1 = make_group("p1");
        p1.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p1);
        db.add_feature(make_feature("x"));
        let mut p2 = make_group("p2");
        p2.children = vec![GroupChild::Feature("x".to_string())];
        db.add_group(p2);
        let mut p3 = make_group("p3");
        p3.depends_on = vec!["p1".to_string(), "p2".to_string()];
        db.add_group(p3);
        assert_eq!(db.group_blocked("p3"), vec!["p2"]);
    }

    // --- Ready features ---

    #[test]
    fn ready_features_none_when_deps_open() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        assert_eq!(db.ready_features(), vec!["a"]);
    }

    #[test]
    fn ready_features_excludes_done() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        assert!(db.ready_features().is_empty());
    }

    #[test]
    fn ready_features_respects_phase_blocking() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("x"));
        let mut p2 = make_group("p2");
        p2.children = vec![GroupChild::Feature("x".to_string())];
        db.add_group(p2);
        let mut p1 = make_group("p1");
        p1.depends_on = vec!["p2".to_string()];
        p1.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p1);
        let ready = db.ready_features();
        assert!(!ready.contains(&"a".to_string()));
        assert!(ready.contains(&"x".to_string()));
    }

    #[test]
    fn ready_features_includes_eligible() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        let ready = db.ready_features();
        assert!(ready.contains(&"a".to_string()));
        assert!(ready.contains(&"b".to_string()));
    }

    // --- Merge readiness ---

    #[test]
    fn merge_ready_not_found() {
        let db = Database::new();
        assert_eq!(db.check_merge_ready("nope"), vec!["feature-not-found"]);
    }

    #[test]
    fn merge_ready_clean() {
        let mut db = Database::new();
        db.add_feature(make_mergeable_feature("a"));
        assert!(db.check_merge_ready("a").is_empty());
    }

    #[test]
    fn merge_ready_already_done() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.status = FeatureStatus::Merged;
        db.add_feature(f);
        assert_eq!(db.check_merge_ready("a"), vec!["already-done"]);
    }

    #[test]
    fn merge_ready_advisory_ok() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.review_verdict = GateVerdict::Advisory;
        db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(!reasons.contains(&"review-fail"));
    }

    #[test]
    fn merge_ready_pr_not_mergeable() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.mergeable = false;
        db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"branch-not-mergeable"));
    }

    #[test]
    fn merge_ready_no_branch_not_mergeable_skipped() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.branch_sha = None;
        f.mergeable = false;
        f.review_head_sha = None;
        db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(reasons.contains(&"no-branch"));
        assert!(!reasons.contains(&"branch-not-mergeable"));
    }

    /// Tests were collected but none ran — a real signal, and a bad one.
    #[test]
    fn merge_ready_tests_collected_but_none_executed_blocks() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.ci_tests_collected = 12;
        f.ci_tests_executed = 0;
        db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"tests-did-not-execute"));
    }

    /// No counts at all means *unknown*, not failed. The CI command is an
    /// arbitrary shell command, so nothing populates the counts unless someone
    /// sets them explicitly; treating that as failure blocked every feature.
    #[test]
    fn merge_ready_absent_test_counts_do_not_block() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.ci_tests_collected = 0;
        f.ci_tests_executed = 0;
        db.add_feature(f);
        assert!(!db.check_merge_ready("a").contains(&"tests-did-not-execute"));
    }

    /// `ci.require_test_evidence` reaches `check_merge_ready` through
    /// `Database::config`, not through a parameter every caller has to thread
    /// — this is the wiring test for that path, one layer above
    /// `dag::check_merge_ready`'s own unit tests.
    #[test]
    fn merge_ready_blocks_unknown_evidence_when_project_requires_it() {
        let mut db = Database::new();
        let mut config = crate::config::Config::default();
        config.ci_require_test_evidence = crate::config::Resolved {
            value: true,
            layer: crate::config::Layer::Project,
        };
        db.set_config(config);
        let f = make_mergeable_feature("a");
        assert_eq!(f.ci_tests_collected, 0);
        db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"ci-report-missing"));
    }

    #[test]
    fn merge_ready_no_branch() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.branch_sha = None;
        f.review_head_sha = None;
        db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"no-branch"));
    }

    // --- Persistence ---

    #[test]
    fn persistence_roundtrip() {
        let dir = std::env::temp_dir().join(scratch_name("forgectl-test"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("plan");
        let mut db = Database::new();
        let mut f = make_feature("auth");
        // Status is no longer stored; it is folded back out of these facts on
        // every load. A pushed branch that is no longer a draft, with nothing
        // green against its head sha yet, is exactly `Coded` — so setting the
        // facts is how a test asks for a status now, and asserting the status
        // below is what checks the facts survived.
        f.draft = false;
        f.dependencies = vec!["scout".to_string()];
        f.branch_sha = Some("abc123".to_string());
        f.ci_checks_green = true;
        db.add_feature(f);
        let mut p = make_group("foundation");
        p.children = vec![GroupChild::Feature("auth".to_string())];
        p.depends_on = vec!["setup".to_string()];
        db.add_group(p);
        let mut r = make_group("0.1.0");
        r.children = vec![GroupChild::Group("foundation".to_string())];
        db.add_group(r);
        seed_store(&db, &store);
        let loaded = Database::load(&store).unwrap();
        assert_eq!(loaded.features.len(), 1);
        let lf = &loaded.features["auth"];
        assert_eq!(lf.status, FeatureStatus::Coded);
        assert_eq!(lf.dependencies, vec!["scout"]);
        assert_eq!(lf.branch_sha, Some("abc123".to_string()));
        assert!(lf.ci_checks_green);
        assert_eq!(loaded.groups.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Executions started in the same millisecond must not share an id — a
    /// batch of features starting together did exactly that, and each insert
    /// silently overwrote the previous one.
    #[test]
    fn flow_start_gives_every_execution_a_distinct_id() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![crate::types::FlowStep {
                id: "only".to_string(),
                prompt: "go".to_string(),
                expect: crate::types::FlowExpect::Text,
                branches: Vec::new(),
                default: None,
                output: None,
                if_condition: None,
                run: Vec::new(),
                needs: Vec::new(),
                runs_on: Vec::new(),
            }],
        );
        let ids: Vec<String> = (0..25).map(|_| db.flow_start("f").unwrap()).collect();
        let mut unique = ids.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "ids collided: {:?}", ids);
        assert_eq!(db.flow_executions.len(), 25, "every execution must be kept");
    }

    /// `workctl-drives-scheduled-flows`: `flow_start` must accept a scheduled
    /// flow (a step declaring `needs:`) and set `current_step` to the first
    /// ready step, not refuse it. The execution must be able to advance
    /// through all steps in the DAG via sequential `flow_advance` calls.
    #[test]
    fn flow_start_accepts_a_scheduled_flow_and_advances_through_the_dag() {
        let mut db = Database::new();
        db.register_flow(
            "needs-flow",
            "needs-flow",
            None,
            "name: needs-flow\nsteps: []",
            vec![
                crate::types::FlowStep {
                    id: "a".to_string(),
                    prompt: String::new(),
                    expect: crate::types::FlowExpect::Text,
                    branches: Vec::new(),
                    default: None,
                    output: None,
                    if_condition: None,
                    run: vec!["true".to_string()],
                    needs: Vec::new(),
                    runs_on: Vec::new(),
                },
                crate::types::FlowStep {
                    id: "b".to_string(),
                    prompt: String::new(),
                    expect: crate::types::FlowExpect::Text,
                    branches: Vec::new(),
                    default: None,
                    output: None,
                    if_condition: None,
                    run: vec!["true".to_string()],
                    needs: vec!["a".to_string()],
                    runs_on: Vec::new(),
                },
            ],
        );
        let exec_id = db.flow_start("needs-flow").unwrap();
        assert!(
            db.flow_executions.contains_key(&exec_id),
            "execution record must exist"
        );
        // First step is "a" (no dependencies)
        assert_eq!(
            db.flow_executions[&exec_id].state.current_step, "a",
            "first ready step must be a"
        );
        // Advance "a" → should move to "b"
        let next = db.flow_advance(&exec_id, "ok").unwrap();
        assert_eq!(next, Some("b".to_string()));
        // Advance "b" → should be done
        let next = db.flow_advance(&exec_id, "ok").unwrap();
        assert_eq!(next, None);
        assert!(db.flow_executions[&exec_id].state.done);
        assert_eq!(db.flow_executions[&exec_id].state.executed.len(), 2);
    }

    /// A diamond DAG (a,b independent, c needs both) must run all three
    /// steps through the sequential `flow_advance` path, with each step
    /// advancing to the next ready one.
    #[test]
    fn scheduled_diamond_dag_advances_through_all_steps() {
        let mut db = Database::new();
        db.register_flow(
            "diamond",
            "diamond",
            None,
            "name: diamond\nsteps: []",
            vec![
                crate::types::FlowStep {
                    id: "a".to_string(),
                    prompt: String::new(),
                    expect: crate::types::FlowExpect::Text,
                    branches: Vec::new(),
                    default: None,
                    output: None,
                    if_condition: None,
                    run: vec!["true".to_string()],
                    needs: Vec::new(),
                    runs_on: Vec::new(),
                },
                crate::types::FlowStep {
                    id: "b".to_string(),
                    prompt: String::new(),
                    expect: crate::types::FlowExpect::Text,
                    branches: Vec::new(),
                    default: None,
                    output: None,
                    if_condition: None,
                    run: vec!["true".to_string()],
                    needs: Vec::new(),
                    runs_on: Vec::new(),
                },
                crate::types::FlowStep {
                    id: "c".to_string(),
                    prompt: String::new(),
                    expect: crate::types::FlowExpect::Text,
                    branches: Vec::new(),
                    default: None,
                    output: None,
                    if_condition: None,
                    run: vec!["true".to_string()],
                    needs: vec!["a".to_string(), "b".to_string()],
                    runs_on: Vec::new(),
                },
            ],
        );
        let exec_id = db.flow_start("diamond").unwrap();
        // First ready step is "a" or "b" (sorted by ready_among)
        let first = &db.flow_executions[&exec_id].state.current_step;
        assert!(
            first == "a" || first == "b",
            "first ready step must be a or b, got: {first}"
        );
        let mut ran = vec![first.clone()];
        while let Some(next) = db.flow_advance(&exec_id, "ok").unwrap() {
            ran.push(next);
        }
        assert!(
            ran.contains(&"a".to_string())
                && ran.contains(&"b".to_string())
                && ran.contains(&"c".to_string()),
            "all three steps must have run: {ran:?}"
        );
        assert!(db.flow_executions[&exec_id].state.done);
        assert_eq!(db.flow_executions[&exec_id].state.executed.len(), 3);
    }

    #[test]
    fn persistence_roundtrip_after_json_flow_step() {
        let dir = std::env::temp_dir().join(scratch_name("forgectl-test-json-flow"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("plan");

        let mut db = Database::new();
        db.register_flow(
            "triage",
            "triage",
            None,
            "name: triage\nsteps: []",
            vec![
                crate::types::FlowStep {
                    id: "classify".to_string(),
                    prompt: "Classify.".to_string(),
                    expect: crate::types::FlowExpect::Json,
                    branches: vec![crate::types::FlowBranch {
                        condition: ".novel == true".to_string(),
                        goto: "research".to_string(),
                    }],
                    default: None,
                    output: Some("verdict".to_string()),
                    if_condition: None,
                    run: Vec::new(),
                    needs: Vec::new(),
                    runs_on: Vec::new(),
                },
                crate::types::FlowStep {
                    id: "research".to_string(),
                    prompt: "Research.".to_string(),
                    expect: crate::types::FlowExpect::Text,
                    branches: Vec::new(),
                    default: None,
                    output: None,
                    if_condition: None,
                    run: Vec::new(),
                    needs: Vec::new(),
                    runs_on: Vec::new(),
                },
            ],
        );
        let exec_id = db.flow_start("triage").unwrap();
        let next = db.flow_advance(&exec_id, r#"{"novel": true}"#).unwrap();
        assert_eq!(next, Some("research".to_string()));

        seed_store(&db, &store);
        let loaded = Database::load(&store).unwrap();
        let exec = &loaded.flow_executions[&exec_id];
        assert_eq!(exec.state.current_step, "research");
        assert_eq!(exec.state.executed.len(), 1);
        assert!(exec.state.executed[0]
            .parsed
            .as_ref()
            .unwrap()
            .contains("novel"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A two-step flow whose first step branches on `condition`, with a
    /// `default:` to fall through to. Routing, not the predicate, is what a
    /// flow author actually observes, so the truth table below asserts on the
    /// step `flow_advance` picks rather than on a bool.
    fn branching_flow(condition: &str) -> Vec<crate::types::FlowStep> {
        vec![
            crate::types::FlowStep {
                id: "classify".to_string(),
                prompt: "Classify.".to_string(),
                expect: crate::types::FlowExpect::Json,
                branches: vec![crate::types::FlowBranch {
                    condition: condition.to_string(),
                    goto: "matched".to_string(),
                }],
                default: Some("fell-through".to_string()),
                output: None,
                if_condition: None,
                run: Vec::new(),
                needs: Vec::new(),
                runs_on: Vec::new(),
            },
            simple_step("matched"),
            simple_step("fell-through"),
        ]
    }

    /// The same truth table `conditions.rs` checks against the bare predicate,
    /// replayed through the path a real flow takes: `flow_advance` reading the
    /// step's branches out of a registered flow and moving the execution.
    ///
    /// Testing the predicate alone is what let the precedence bug live — the
    /// evaluator that `flow_advance` reaches was the one with no tests at all,
    /// while a second copy in `forge-flow` had some. This is the assertion
    /// that the fix landed where the routing happens.
    #[test]
    fn the_condition_truth_table_routes_the_same_way_through_flow_advance() {
        for (condition, response, expected) in crate::CONDITION_TRUTH_TABLE {
            let mut db = Database::new();
            db.register_flow("t", "T", None, "raw", branching_flow(condition));
            let exec_id = db.flow_start("t").unwrap();
            let next = db.flow_advance(&exec_id, response).unwrap_or_else(|e| {
                panic!("condition {:?} against {}: {}", condition, response, e)
            });
            let want = if *expected { "matched" } else { "fell-through" };
            assert_eq!(
                next.as_deref(),
                Some(want),
                "condition {:?} against {}",
                condition,
                response
            );
            assert_eq!(db.flow_executions[&exec_id].state.current_step, want);
        }
    }

    /// `docs/architecture.md`'s own flow YAML, end to end and across a save:
    /// a classifier says the request is novel and names no existing feature,
    /// and the flow has to reach `deep-research`. Before the precedence fix it
    /// reached `quick-triage` instead — the branch condition was read as one
    /// equality against the literal string `true && .existing_feature == null`,
    /// so it never matched and the `default:` always won.
    #[test]
    fn the_documented_compound_branch_reaches_the_step_it_names() {
        let dir = std::env::temp_dir().join(scratch_name("forgectl-test-compound-branch"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("plan");

        let mut db = Database::new();
        db.register_flow(
            "feature-intake",
            "feature-intake",
            None,
            "raw",
            vec![
                crate::types::FlowStep {
                    id: "classify".to_string(),
                    prompt: "Classify.".to_string(),
                    expect: crate::types::FlowExpect::Json,
                    branches: vec![crate::types::FlowBranch {
                        condition: ".novel == true && .existing_feature == null".to_string(),
                        goto: "deep-research".to_string(),
                    }],
                    default: Some("quick-triage".to_string()),
                    output: Some("classification".to_string()),
                    if_condition: None,
                    run: Vec::new(),
                    needs: Vec::new(),
                    runs_on: Vec::new(),
                },
                simple_step("deep-research"),
                simple_step("quick-triage"),
            ],
        );

        let exec_id = db.flow_start("feature-intake").unwrap();
        let next = db
            .flow_advance(&exec_id, r#"{"novel": true, "existing_feature": null}"#)
            .unwrap();
        assert_eq!(next, Some("deep-research".to_string()));

        seed_store(&db, &store);
        let loaded = Database::load(&store).unwrap();
        assert_eq!(
            loaded.flow_executions[&exec_id].state.current_step,
            "deep-research"
        );

        // The other half of the branch: a classifier that does name an
        // existing feature must still fall through to the default, which is
        // the case the broken parse got right for the wrong reason.
        let exec_id = db.flow_start("feature-intake").unwrap();
        let next = db
            .flow_advance(&exec_id, r#"{"novel": true, "existing_feature": "auth"}"#)
            .unwrap();
        assert_eq!(next, Some("quick-triage".to_string()));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A condition carrying non-ASCII text used to panic rather than answer:
    /// the splitter walked `chars()` and then sliced the `&str` at the scalar
    /// index, which is a byte offset. A flow branching on a human-written
    /// string is the ordinary case for that, and a panic here takes down the
    /// whole `flow advance`, not just the branch.
    #[test]
    fn a_non_ascii_condition_advances_instead_of_panicking() {
        let mut db = Database::new();
        db.register_flow(
            "u",
            "U",
            None,
            "raw",
            branching_flow(".naïve == café && .emoji == 🚀"),
        );
        let exec_id = db.flow_start("u").unwrap();
        let next = db
            .flow_advance(&exec_id, r#"{"naïve": "café", "emoji": "🚀"}"#)
            .unwrap();
        assert_eq!(next, Some("matched".to_string()));
    }

    /// The whole point of persisting a truncated response instead of the
    /// full one: this repeats without the DB (and every future save of it)
    /// growing per step, since the untruncated value already went where it's
    /// actually needed (`exec.state.variables`) before this ever runs.
    #[test]
    fn flow_advance_truncates_the_persisted_response_but_not_the_captured_variable() {
        let mut db = Database::new();
        db.register_flow(
            "long",
            "Long",
            None,
            "raw",
            vec![crate::types::FlowStep {
                id: "a".to_string(),
                prompt: "Go.".to_string(),
                expect: crate::types::FlowExpect::Text,
                branches: Vec::new(),
                default: None,
                output: Some("captured".to_string()),
                if_condition: None,
                run: Vec::new(),
                needs: Vec::new(),
                runs_on: Vec::new(),
            }],
        );
        let exec_id = db.flow_start("long").unwrap();
        let huge = "x".repeat(MAX_PERSISTED_STEP_RESPONSE_CHARS * 3);
        db.flow_advance(&exec_id, &huge).unwrap();

        let exec = &db.flow_executions[&exec_id];
        let stored = &exec.state.executed[0].response;
        assert!(
            stored.chars().count() <= MAX_PERSISTED_STEP_RESPONSE_CHARS + 3,
            "stored response should be capped, got {} chars",
            stored.chars().count()
        );
        assert!(stored.ends_with("..."), "got: {}", stored);

        // The value actually used for prompt interpolation is untouched by
        // the cap above — this is the part that would silently corrupt a
        // running flow if truncation ever leaked into it.
        assert_eq!(
            exec.state
                .variables
                .get("captured")
                .map(|s| s.chars().count()),
            Some(huge.chars().count())
        );
    }

    // --- Flow versioning, feedback, and budget ---

    /// A step written with an `if:`, so the skip tests read as flows rather
    /// than as struct literals.
    fn guarded_step(id: &str, cond: &str) -> crate::types::FlowStep {
        crate::types::FlowStep {
            if_condition: Some(cond.to_string()),
            ..simple_step(id)
        }
    }

    fn json_step(id: &str, default: &str) -> crate::types::FlowStep {
        crate::types::FlowStep {
            expect: crate::types::FlowExpect::Json,
            default: Some(default.to_string()),
            ..simple_step(id)
        }
    }

    /// The outcome a prompt step yields is the object its branches always saw,
    /// unchanged: `expect: json` routes on the parsed reply itself. Asserted on
    /// the record rather than on the routing, because the routing is already
    /// covered by the truth table above and what is new here is that a
    /// *conclusion* is written beside it.
    #[test]
    fn a_prompt_step_records_a_completed_successful_outcome() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![json_step("classify", "second"), simple_step("second")],
        );
        let exec_id = db.flow_start("f").unwrap();
        let next = db
            .flow_advance_on(
                &exec_id,
                r#"{"novel": true}"#,
                Some("node-a"),
                1_700_000_000,
            )
            .unwrap();
        assert_eq!(next, Some("second".to_string()));

        let executed = &db.flow_executions[&exec_id].state.executed;
        assert_eq!(executed.len(), 1);
        assert_eq!(executed[0].status, crate::types::StepStatus::Completed);
        assert_eq!(
            executed[0].conclusion,
            crate::types::StepConclusion::Success
        );
        assert_eq!(executed[0].finished_at, Some(1_700_000_000));
        assert_eq!(executed[0].node.as_deref(), Some("node-a"));
        // Nothing observed the first step of an execution starting, and
        // recording a zero there would be a claim about the epoch.
        assert_eq!(executed[0].started_at, None);
    }

    /// The second step's start is the first step's finish, which is what makes
    /// a duration derivable from the record without a clock in the engine.
    #[test]
    fn a_later_step_starts_when_the_one_before_it_finished() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![json_step("first", "second"), simple_step("second")],
        );
        let exec_id = db.flow_start("f").unwrap();
        db.flow_advance_on(&exec_id, r#"{"a": 1}"#, None, 1_700_000_000)
            .unwrap();
        db.flow_advance_on(&exec_id, "done", None, 1_700_000_090)
            .unwrap();
        let executed = &db.flow_executions[&exec_id].state.executed;
        assert_eq!(executed[1].started_at, Some(1_700_000_000));
        assert_eq!(executed[1].finished_at, Some(1_700_000_090));
    }

    /// `if:` false means recorded-and-not-run, which is the whole distinction:
    /// the step appears in the record as `skipped`, with no response, and the
    /// execution lands on the step after it.
    #[test]
    fn a_step_whose_if_is_false_is_skipped_and_never_runs() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![
                // Routes to `triage`, which is guarded on a failure that did
                // not happen — so the skip is on the path, not off it.
                json_step("classify", "triage"),
                guarded_step("triage", "failure()"),
                simple_step("cleanup"),
            ],
        );
        let exec_id = db.flow_start("f").unwrap();
        let next = db
            .flow_advance_on(&exec_id, r#"{"novel": true}"#, None, 1_700_000_000)
            .unwrap();

        assert_eq!(
            next,
            Some("cleanup".to_string()),
            "a skipped step must not become the current step"
        );
        let executed = &db.flow_executions[&exec_id].state.executed;
        assert_eq!(executed.len(), 2, "the skip is recorded, not omitted");
        assert_eq!(executed[1].step_id, "triage");
        assert_eq!(
            executed[1].conclusion,
            crate::types::StepConclusion::Skipped
        );
        assert!(
            executed[1].response.is_empty(),
            "a skipped step produced no response because it never ran"
        );
    }

    /// `if: always()` is the cleanup idiom, and it must survive whatever the
    /// upstream step concluded.
    #[test]
    fn a_step_guarded_by_always_still_runs() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![
                json_step("classify", "cleanup"),
                guarded_step("cleanup", "always()"),
            ],
        );
        let exec_id = db.flow_start("f").unwrap();
        let next = db
            .flow_advance_on(&exec_id, r#"{"novel": true}"#, None, 1_700_000_000)
            .unwrap();
        assert_eq!(next, Some("cleanup".to_string()));
        assert_eq!(db.flow_executions[&exec_id].state.executed.len(), 1);
    }

    /// Several guarded steps in a row: each is judged against the outcome of
    /// the last step that *ran*, so a skip does not become the upstream of the
    /// step after it.
    #[test]
    fn consecutive_skips_are_all_judged_against_the_last_step_that_ran() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![
                json_step("classify", "triage"),
                guarded_step("triage", "failure()"),
                guarded_step("notify", ".novel == false"),
                simple_step("cleanup"),
            ],
        );
        let exec_id = db.flow_start("f").unwrap();
        let next = db
            .flow_advance_on(&exec_id, r#"{"novel": true}"#, None, 0)
            .unwrap();
        assert_eq!(next, Some("cleanup".to_string()));
        let skipped: Vec<&str> = db.flow_executions[&exec_id]
            .state
            .executed
            .iter()
            .filter(|e| e.conclusion == crate::types::StepConclusion::Skipped)
            .map(|e| e.step_id.as_str())
            .collect();
        assert_eq!(skipped, vec!["triage", "notify"]);
    }

    /// Every step skipping to the end finishes the execution rather than
    /// leaving it pointing at a step that will never run.
    #[test]
    fn skipping_past_the_last_step_ends_the_execution() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "f",
            None,
            "name: f\nsteps: []",
            vec![
                json_step("classify", "triage"),
                guarded_step("triage", "failure()"),
            ],
        );
        let exec_id = db.flow_start("f").unwrap();
        let next = db.flow_advance(&exec_id, r#"{"novel": true}"#).unwrap();
        assert_eq!(next, None);
        assert!(db.flow_executions[&exec_id].state.done);
    }

    /// The condition functions read the conclusion, so they route a failing
    /// outcome differently from a successful one. Asserted through the branch
    /// picker, which is what a flow's behaviour is made of.
    #[test]
    fn always_and_failure_route_on_the_conclusion() {
        use crate::types::{StepConclusion, StepOutcome};
        let branches = vec![
            crate::types::FlowBranch {
                condition: "failure()".to_string(),
                goto: "triage".to_string(),
            },
            crate::types::FlowBranch {
                condition: "always()".to_string(),
                goto: "cleanup".to_string(),
            },
        ];
        let failed = StepOutcome {
            value: serde_json::json!({"exit_code": 1}),
            conclusion: StepConclusion::Failure,
        };
        assert_eq!(
            crate::dag::evaluate_branches_on_outcome(&failed, &branches),
            Some("triage".to_string())
        );
        let ok = StepOutcome::success(serde_json::json!({"exit_code": 0}));
        assert_eq!(
            crate::dag::evaluate_branches_on_outcome(&ok, &branches),
            Some("cleanup".to_string()),
            "success() upstream must fall past the failure() branch to always()"
        );
        let halted = StepOutcome {
            value: serde_json::json!({}),
            conclusion: StepConclusion::Halted {
                reason: crate::types::HaltReason::BudgetExhausted,
            },
        };
        assert_eq!(
            crate::dag::evaluate_branches_on_outcome(&halted, &branches),
            Some("triage".to_string()),
            "halted is a failure for routing, and still names its reason in the record"
        );
    }

    /// A text step is routable at all now: its outcome is `{text}`, so a
    /// branch can read `.text`, where before only `default` could move it.
    #[test]
    fn a_text_steps_outcome_is_the_text_object() {
        use crate::types::StepOutcome;
        let outcome = StepOutcome::text("all clear");
        assert!(crate::conditions::evaluate_condition_on_outcome(
            ".text == all clear",
            &outcome
        ));
        assert!(crate::conditions::evaluate_condition_on_outcome(
            "success()",
            &outcome
        ));
    }

    /// A run step's conclusion is its exit status, and a prompt step's is not.
    ///
    /// Both executions below record the identical reply `{"success": false}`.
    /// The prompt step concludes `Success` — a reply arrived, which is all a
    /// prompt step's conclusion has ever meant — and the run step concludes
    /// `Failure`, because for a deterministic step the object *is* the verdict.
    /// Recording the same string against both is the point: if the kind were
    /// not consulted, the two conclusions could not differ.
    #[test]
    fn a_run_step_concludes_on_its_exit_status_and_a_prompt_step_does_not() {
        fn conclusion_of(step: crate::types::FlowStep) -> crate::types::StepConclusion {
            let mut db = Database::new();
            db.register_flow("f", "F", None, "name: F\nsteps: []", vec![step]);
            let exec_id = db.flow_start("f").unwrap();
            db.flow_advance(&exec_id, r#"{"success": false}"#).unwrap();
            db.flow_executions[&exec_id].state.executed[0]
                .conclusion
                .clone()
        }

        let mut run = simple_step("gates");
        run.run = vec!["cargo test".to_string()];
        run.expect = crate::types::FlowExpect::Json;
        assert_eq!(run.kind(), crate::types::StepKind::Run);
        assert_eq!(
            conclusion_of(run),
            crate::types::StepConclusion::Failure,
            "a run step that reported success=false failed"
        );

        let mut prompt = simple_step("ask");
        prompt.expect = crate::types::FlowExpect::Json;
        assert_eq!(prompt.kind(), crate::types::StepKind::Prompt);
        assert_eq!(
            conclusion_of(prompt),
            crate::types::StepConclusion::Success,
            "a prompt step concludes on having answered, not on what it said"
        );
    }

    fn simple_step(id: &str) -> crate::types::FlowStep {
        crate::types::FlowStep {
            id: id.to_string(),
            prompt: format!("step {}", id),
            expect: crate::types::FlowExpect::Text,
            branches: Vec::new(),
            default: None,
            output: None,
            if_condition: None,
            run: Vec::new(),
            needs: Vec::new(),
            runs_on: Vec::new(),
        }
    }

    #[test]
    fn flow_register_creates_version_one_live() {
        let mut db = Database::new();
        let v = db.register_flow("f", "F", None, "name: F\nsteps: []", vec![simple_step("a")]);
        assert_eq!(v, 1);
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 1);
        assert_eq!(flow.versions.len(), 1);
        assert_eq!(flow.versions[0].status, VersionStatus::Live);
        assert_eq!(flow.raw_yaml, "name: F\nsteps: []");
    }

    #[test]
    fn flow_register_again_supersedes_previous_live() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.register_flow("f", "F", None, "v2", vec![simple_step("b")]);
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 2);
        assert_eq!(flow.raw_yaml, "v2");
        assert_eq!(flow.versions[0].status, VersionStatus::Superseded);
        assert_eq!(flow.versions[1].status, VersionStatus::Live);
    }

    #[test]
    fn flow_apply_version_pending_does_not_change_live_fields() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let pending = db
            .flow_apply_version(
                "f",
                "F",
                "v2-draft",
                vec![simple_step("b")],
                NewVersionMeta {
                    status: VersionStatus::Pending,
                    origin: VersionOrigin::Human,
                    note: None,
                },
            )
            .unwrap();
        assert_eq!(pending, 2);
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 1, "a pending draft must not become live");
        assert_eq!(flow.raw_yaml, "v1");
        let exec_id = db.flow_start("f").unwrap();
        assert_eq!(
            db.flow_current_prompt(&exec_id).unwrap(),
            "step a",
            "flow_start/current_prompt must still serve the live version, not the draft"
        );
    }

    #[test]
    fn flow_apply_version_pending_for_unknown_flow_is_rejected() {
        let mut db = Database::new();
        let err = db
            .flow_apply_version(
                "ghost",
                "F",
                "v1",
                vec![simple_step("a")],
                NewVersionMeta {
                    status: VersionStatus::Pending,
                    origin: VersionOrigin::Human,
                    note: None,
                },
            )
            .unwrap_err();
        assert!(err.contains("not found"), "got: {}", err);
    }

    #[test]
    fn flow_promote_moves_pending_to_live_and_supersedes_old_live() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.flow_apply_version(
            "f",
            "F",
            "v2-draft",
            vec![simple_step("b")],
            NewVersionMeta {
                status: VersionStatus::Pending,
                origin: VersionOrigin::Human,
                note: None,
            },
        )
        .unwrap();
        db.flow_promote("f", 2).unwrap();
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 2);
        assert_eq!(flow.raw_yaml, "v2-draft");
        assert_eq!(flow.versions[0].status, VersionStatus::Superseded);
        assert_eq!(flow.versions[1].status, VersionStatus::Live);
    }

    #[test]
    fn flow_promote_rejects_non_pending() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let err = db.flow_promote("f", 1).unwrap_err();
        assert!(err.contains("not pending"), "got: {}", err);
    }

    #[test]
    fn flow_rollback_reactivates_a_superseded_version() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.register_flow("f", "F", None, "v2", vec![simple_step("b")]);
        db.flow_rollback("f", 1).unwrap();
        let flow = db.flow_get("f").unwrap();
        assert_eq!(flow.live_version, 1);
        assert_eq!(flow.raw_yaml, "v1");
        let exec_id = db.flow_start("f").unwrap();
        assert_eq!(db.flow_current_prompt(&exec_id).unwrap(), "step a");
    }

    #[test]
    fn flow_rollback_rejects_pending() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.flow_apply_version(
            "f",
            "F",
            "v2-draft",
            vec![simple_step("b")],
            NewVersionMeta {
                status: VersionStatus::Pending,
                origin: VersionOrigin::Human,
                note: None,
            },
        )
        .unwrap();
        let err = db.flow_rollback("f", 2).unwrap_err();
        assert!(err.contains("approve"), "got: {}", err);
    }

    #[test]
    fn flow_rollback_to_live_is_a_noop() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let msg = db.flow_rollback("f", 1).unwrap();
        assert!(msg.contains("already live"), "got: {}", msg);
    }

    #[test]
    fn flow_record_feedback_round_trips_through_persistence() {
        let dir = std::env::temp_dir().join(scratch_name("forgectl-test-feedback-roundtrip"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("plan");

        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db.flow_start("f").unwrap();
        db.flow_record_feedback(
            &exec_id,
            FeedbackOutcome::Success,
            "worked great",
            Some("lucas"),
        )
        .unwrap();
        seed_store(&db, &store);

        let loaded = Database::load(&store).unwrap();
        let fb = loaded.flow_executions[&exec_id].feedback.as_ref().unwrap();
        assert_eq!(fb.outcome, FeedbackOutcome::Success);
        assert_eq!(fb.note, "worked great");
        assert_eq!(fb.recorded_by.as_deref(), Some("lucas"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flow_record_feedback_overwrites_prior_feedback() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db.flow_start("f").unwrap();
        db.flow_record_feedback(&exec_id, FeedbackOutcome::Success, "first", None)
            .unwrap();
        db.flow_record_feedback(&exec_id, FeedbackOutcome::Failure, "actually no", None)
            .unwrap();
        let fb = db.flow_executions[&exec_id].feedback.as_ref().unwrap();
        assert_eq!(fb.outcome, FeedbackOutcome::Failure);
        assert_eq!(fb.note, "actually no");
    }

    #[test]
    fn flow_record_feedback_unknown_execution_errors() {
        let mut db = Database::new();
        let err = db
            .flow_record_feedback("ghost", FeedbackOutcome::Success, "", None)
            .unwrap_err();
        assert!(err.contains("not found"), "got: {}", err);
    }

    #[test]
    fn flow_record_feedback_does_not_require_done() {
        let mut db = Database::new();
        db.register_flow(
            "f",
            "F",
            None,
            "v1",
            vec![simple_step("a"), simple_step("b")],
        );
        let exec_id = db.flow_start("f").unwrap();
        assert!(!db.flow_executions[&exec_id].state.done);
        assert!(db
            .flow_record_feedback(&exec_id, FeedbackOutcome::Failure, "stalled", None)
            .is_ok());
    }

    #[test]
    fn flow_feedback_for_filters_and_sorts_ascending() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.register_flow("g", "G", None, "v1", vec![simple_step("a")]);
        let e1 = db.flow_start("f").unwrap();
        let e2 = db.flow_start("f").unwrap();
        let e3 = db.flow_start("g").unwrap();
        // Recorded out of order; flow_feedback_for must sort by recorded_at.
        db.flow_executions.get_mut(&e2).unwrap().feedback = Some(HumanFeedback {
            outcome: FeedbackOutcome::Success,
            note: "second".into(),
            recorded_at: 200,
            recorded_by: None,
        });
        db.flow_executions.get_mut(&e1).unwrap().feedback = Some(HumanFeedback {
            outcome: FeedbackOutcome::Success,
            note: "first".into(),
            recorded_at: 100,
            recorded_by: None,
        });
        db.flow_record_feedback(&e3, FeedbackOutcome::Success, "other flow", None)
            .unwrap();

        let fb = db.flow_feedback_for("f");
        assert_eq!(fb.len(), 2);
        assert_eq!(fb[0].1.feedback.as_ref().unwrap().note, "first");
        assert_eq!(fb[1].1.feedback.as_ref().unwrap().note, "second");
    }

    #[test]
    fn flow_check_budget_rejects_once_spend_exceeds_max() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db
            .flow_start_with_options(
                "f",
                StartOptions {
                    budget: Some(Budget {
                        max_tokens: Some(100),
                        max_usd: None,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(db.flow_check_budget(&exec_id).is_ok());
        db.flow_record_spend(
            &exec_id,
            Spend {
                tokens: 100,
                usd: 0.0,
            },
        );
        let err = db.flow_check_budget(&exec_id).unwrap_err();
        assert!(err.contains("budget exhausted"), "got: {}", err);
    }

    #[test]
    fn flow_record_spend_accumulates() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db.flow_start("f").unwrap();
        db.flow_record_spend(
            &exec_id,
            Spend {
                tokens: 10,
                usd: 0.5,
            },
        );
        db.flow_record_spend(
            &exec_id,
            Spend {
                tokens: 5,
                usd: 0.25,
            },
        );
        let exec = &db.flow_executions[&exec_id];
        assert_eq!(exec.spend.tokens, 15);
        assert_eq!(exec.spend.usd, 0.75);
    }

    #[test]
    fn flow_advance_rejects_a_halted_execution() {
        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        let exec_id = db.flow_start("f").unwrap();
        db.flow_set_halted(&exec_id, HaltReason::BudgetExhausted);
        let err = db.flow_advance(&exec_id, "reply").unwrap_err();
        assert!(err.contains("halted"), "got: {}", err);
    }

    #[test]
    fn referenced_flow_ids_does_not_prefix_match_a_shorter_id() {
        let mut db = Database::new();
        db.register_flow("review", "Review", None, "v1", vec![simple_step("a")]);
        db.register_flow("review-v2", "Review v2", None, "v1", vec![simple_step("a")]);

        // Only "review-v2" appears in the prompt; "review" must not be
        // detected too just because "@skill:review" is a substring of
        // "@skill:review-v2".
        let ids = db.referenced_flow_ids("use @skill:review-v2 here");
        assert_eq!(ids, vec!["review-v2".to_string()], "got: {:?}", ids);

        let ids = db.referenced_flow_ids("use @skill:review here");
        assert_eq!(ids, vec!["review".to_string()], "got: {:?}", ids);

        let ids = db.referenced_flow_ids("use both: @skill:review and @skill:review-v2");
        assert_eq!(ids.len(), 2, "got: {:?}", ids);
        assert!(ids.contains(&"review".to_string()));
        assert!(ids.contains(&"review-v2".to_string()));
    }

    #[test]
    fn persistence_roundtrip_with_a_pending_draft_alongside_a_live_version() {
        let dir = std::env::temp_dir().join(scratch_name("forgectl-test-draft-roundtrip"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("plan");

        let mut db = Database::new();
        db.register_flow("f", "F", None, "v1", vec![simple_step("a")]);
        db.flow_apply_version(
            "f",
            "F",
            "v2-draft",
            vec![simple_step("b")],
            NewVersionMeta {
                status: VersionStatus::Pending,
                origin: VersionOrigin::Rewrite {
                    vendor_id: "claude".into(),
                },
                note: Some("try this".into()),
            },
        )
        .unwrap();
        seed_store(&db, &store);

        let loaded = Database::load(&store).unwrap();
        let flow = loaded.flow_get("f").unwrap();
        assert_eq!(flow.versions.len(), 2);
        assert_eq!(flow.versions[0].status, VersionStatus::Live);
        assert_eq!(flow.versions[1].status, VersionStatus::Pending);
        assert_eq!(flow.live_version, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // --- Default branch ---

    #[test]
    fn default_branch_falls_back_to_main_when_unset() {
        let db = Database::new();
        assert_eq!(db.default_branch, "");
        assert_eq!(db.effective_default_branch(), "main");
    }

    #[test]
    fn default_branch_override_takes_effect() {
        let mut db = Database::new();
        db.default_branch = "trunk".to_string();
        assert_eq!(db.effective_default_branch(), "trunk");
    }

    #[test]
    fn default_branch_override_survives_persistence() {
        let dir = std::env::temp_dir().join(scratch_name("forgectl-default-branch-test"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("plan");
        let mut db = Database::new();
        db.default_branch = "trunk".to_string();
        seed_store(&db, &store);
        // `load_with_config` rather than `load`, and with the empty
        // configuration: what survives the round trip is the question here, and
        // a plain `load` would answer it with forgectl's own `.forgectl.yaml`,
        // which the test binary is standing inside of.
        let loaded = Database::load_with_config(&store, crate::config::Config::default()).unwrap();
        assert_eq!(loaded.effective_default_branch(), "trunk");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A configured trunk out-votes the copy left in the plan store, which is
    /// the whole of criterion 5 seen from below: two hosts reading the same
    /// committed file get the same answer even when one of them has a stale
    /// `default_branch` sitting in its ledger.
    #[test]
    fn effective_default_branch_prefers_the_config_over_the_legacy_store_field() {
        let mut db = Database::new();
        db.default_branch = "legacy".to_string();
        db.set_config(config_with_trunk("filed"));
        assert_eq!(db.effective_default_branch(), "filed");
        assert_eq!(db.trunk_source(), crate::config::Layer::Project);
    }

    /// And the migration's other half: a store written before the split, in a
    /// repository with no project file, still answers what it always did — and
    /// says where the answer came from, so `show-default-branch` can offer the
    /// one command that moves it.
    #[test]
    fn the_legacy_store_field_still_answers_when_no_layer_does() {
        let mut db = Database::new();
        db.default_branch = "legacy".to_string();
        assert_eq!(db.effective_default_branch(), "legacy");
        assert_eq!(db.trunk_source(), crate::config::Layer::PlanStore);

        let empty = Database::new();
        assert_eq!(empty.effective_default_branch(), "main");
        assert_eq!(empty.trunk_source(), crate::config::Layer::Default);
    }

    /// The same pair for the CI command. This is what keeps the workflow
    /// crate's `run_ci` tests honest without a filesystem: whichever layer they
    /// set, `effective_ci_command` is the one thing that reads it.
    #[test]
    fn effective_ci_command_prefers_the_config_over_the_legacy_store_field() {
        let mut db = Database::new();
        db.ci_command = "make legacy".to_string();
        assert_eq!(db.effective_ci_command(), "make legacy");
        assert_eq!(db.ci_command_source(), crate::config::Layer::PlanStore);

        db.set_config(crate::config::Config {
            ci_command: crate::config::Resolved {
                value: "cargo test --workspace".to_string(),
                layer: crate::config::Layer::Project,
            },
            ..Default::default()
        });
        assert_eq!(db.effective_ci_command(), "cargo test --workspace");
        assert_eq!(db.ci_command_source(), crate::config::Layer::Project);

        assert_eq!(Database::new().effective_ci_command(), "");
        assert_eq!(
            Database::new().ci_command_source(),
            crate::config::Layer::Default
        );
    }

    /// A configuration whose only setting is the trunk, at the layer a
    /// committed `.forgectl.yaml` answers from.
    fn config_with_trunk(trunk: &str) -> crate::config::Config {
        crate::config::Config {
            trunk: crate::config::Resolved {
                value: trunk.to_string(),
                layer: crate::config::Layer::Project,
            },
            ..Default::default()
        }
    }

    #[test]
    fn persistence_load_missing_file() {
        let db = Database::load(Path::new("/tmp/nonexistent-forgectl-test.db")).unwrap();
        assert!(db.features.is_empty());
    }

    // --- Gate verdict ---

    #[test]
    fn verdict_parse_roundtrip() {
        for s in &["pass", "advisory", "fail", "blocker", "none"] {
            let parsed: GateVerdict = s.parse().unwrap();
            assert_eq!(parsed.to_string(), *s);
        }
    }

    #[test]
    fn verdict_is_acceptable() {
        assert!(GateVerdict::Pass.is_acceptable());
        assert!(GateVerdict::Advisory.is_acceptable());
        assert!(!GateVerdict::Fail.is_acceptable());
        assert!(!GateVerdict::Blocker.is_acceptable());
        assert!(!GateVerdict::None.is_acceptable());
    }

    // --- Feature kind ---

    #[test]
    fn kind_parse_roundtrip() {
        // Driven off `ALL` rather than a literal list: a kind added to the
        // enum but left out of `ALL` would stop being parseable, and this
        // test would keep passing against a hand-written list that no longer
        // matched the type.
        for kind in FeatureKind::ALL {
            let parsed: FeatureKind = kind.as_str().parse().unwrap();
            assert_eq!(parsed, kind);
            assert_eq!(parsed.to_string(), kind.as_str());
        }
    }

    /// The three spellings themselves, pinned as literals once.
    ///
    /// Everything else about a kind — `Display`, `FromStr`, clap's possible
    /// values, the rejection message, the roundtrip above — now derives from
    /// `as_str`, so a renamed arm would agree with itself everywhere and stay
    /// green. These strings are not UI text: `plan::schema` writes them into
    /// `features/<id>.yaml` and parses them back out, so renaming one makes
    /// every store already on disk unreadable by the new binary. That is a
    /// deliberate migration, and this assertion is where it has to be admitted.
    #[test]
    fn kind_spellings_are_the_on_disk_format() {
        assert_eq!(FeatureKind::value_list(", "), "feature, dev-scout, chore");
    }

    /// An operator who mistypes a kind should learn what to type instead from
    /// the rejection, without having to go looking for the list.
    #[test]
    fn kind_rejection_names_every_valid_value() {
        let err = "bug".parse::<FeatureKind>().unwrap_err();
        assert!(err.contains("bug"), "{}", err);
        for kind in FeatureKind::ALL {
            assert!(err.contains(kind.as_str()), "{} omits {}", err, kind);
        }
    }

    // --- Full scenario ---

    #[test]
    fn full_scenario_waterfall_ordering() {
        let mut db = Database::new();
        let mut scout = make_feature("scout");
        scout.kind = FeatureKind::DevScout;
        scout.status = FeatureStatus::Merged;
        db.add_feature(scout);
        let mut auth = make_feature("auth");
        auth.dependencies = vec!["scout".to_string()];
        db.add_feature(auth);
        db.add_feature(make_feature("db"));
        let mut api = make_feature("api");
        api.dependencies = vec!["auth".to_string(), "db".to_string()];
        db.add_feature(api);
        let mut p_foundation = make_group("foundation");
        p_foundation.children = vec![GroupChild::Feature("scout".to_string())];
        db.add_group(p_foundation);
        let mut p_core = make_group("core");
        p_core.depends_on = vec!["foundation".to_string()];
        p_core.children = vec![
            GroupChild::Feature("auth".to_string()),
            GroupChild::Feature("db".to_string()),
        ];
        db.add_group(p_core);
        let mut p_api = make_group("api");
        p_api.depends_on = vec!["core".to_string()];
        p_api.children = vec![GroupChild::Feature("api".to_string())];
        db.add_group(p_api);
        assert!(db.group_complete("foundation"));
        assert!(db.group_blocked("core").is_empty());
        assert_eq!(db.group_blocked("api"), vec!["core"]);
        let ready = db.ready_features();
        assert!(ready.contains(&"auth".to_string()));
        assert!(ready.contains(&"db".to_string()));
        assert!(!ready.contains(&"api".to_string()));
        db.features.get_mut("auth").unwrap().status = FeatureStatus::Merged;
        db.features.get_mut("db").unwrap().status = FeatureStatus::Merged;
        assert!(db.group_complete("core"));
        assert!(db.group_blocked("api").is_empty());
        assert!(db.ready_features().contains(&"api".to_string()));
    }

    #[test]
    fn add_duplicate_dep_idempotent() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        let b = db.features.get_mut("b").unwrap();
        b.dependencies.push("a".to_string());
        b.dependencies.push("a".to_string());
        db.features.get_mut("a").unwrap().status = FeatureStatus::Merged;
        assert!(db.feature_deps_closed("b"));
    }

    // --- Release readiness (now just group_complete, recursively, on a group of groups) ---

    #[test]
    fn group_complete_release_ready_when_all_phases_complete() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        let mut p = make_group("p1");
        p.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p);
        let mut r = make_group("r1");
        r.children = vec![GroupChild::Group("p1".to_string())];
        db.add_group(r);
        // No separate "release readiness" check needed: the same group_complete
        // that answers "is this phase done" recurses into "is this release done".
        assert!(db.group_complete("r1"));
    }

    #[test]
    fn group_complete_release_not_ready() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut p = make_group("p1");
        p.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p);
        let mut r = make_group("r1");
        r.children = vec![GroupChild::Group("p1".to_string())];
        db.add_group(r);
        assert!(!db.group_complete("r1"));
    }

    #[test]
    fn group_add_child_then_group_parents_derives_link() {
        let mut db = Database::new();
        db.add_group(make_group("p1"));
        db.add_group(make_group("r1"));
        db.add_child_group("r1", "p1").unwrap();
        assert!(db.groups["r1"]
            .children
            .contains(&GroupChild::Group("p1".to_string())));
        // No stored back-pointer: the parent link is derived by scanning for it.
        assert_eq!(db.group_parents("p1"), vec!["r1".to_string()]);
        assert!(db.group_parents("r1").is_empty());
    }

    #[test]
    fn group_parents_returns_every_parent_when_shared() {
        let mut db = Database::new();
        db.add_group(make_group("child"));
        db.add_group(make_group("parent-a"));
        db.add_group(make_group("parent-b"));
        db.add_child_group("parent-a", "child").unwrap();
        db.add_child_group("parent-b", "child").unwrap();
        let mut parents = db.group_parents("child");
        parents.sort();
        assert_eq!(
            parents,
            vec!["parent-a".to_string(), "parent-b".to_string()]
        );
    }

    #[test]
    fn add_child_group_rejects_self_containment() {
        let mut db = Database::new();
        db.add_group(make_group("a"));
        assert!(db.add_child_group("a", "a").is_err());
    }

    #[test]
    fn validate_group_catches_depends_and_containment_cycles() {
        let mut db = Database::new();
        db.add_group(make_group("a"));
        let mut b = make_group("b");
        b.depends_on = vec!["a".to_string()];
        db.add_group(b);
        db.get_group_mut("a").unwrap().depends_on = vec!["b".to_string()];
        let errs = db.validate_group("a");
        assert!(
            errs.iter().any(|e| e.contains("creates a cycle")),
            "errs: {:?}",
            errs
        );
    }

    #[test]
    fn remove_dependency() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b");
        b.dependencies = vec!["a".to_string()];
        db.add_feature(b);
        db.features
            .get_mut("b")
            .unwrap()
            .dependencies
            .retain(|d| d != "a");
        assert!(db.feature_deps_closed("b"));
    }

    #[test]
    fn parallel_safe_default_is_false() {
        assert!(!make_feature("a").parallel_safe);
    }

    // --- Select next (pure DB query) ---

    #[test]
    fn select_next_returns_ready() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        let next = db.select_next(None, 0);
        assert!(next.is_some());
    }

    #[test]
    fn select_next_none_when_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.status = FeatureStatus::Merged;
        db.add_feature(a);
        assert!(db.select_next(None, 0).is_none());
    }

    #[test]
    fn select_next_respects_phase_order() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        db.add_feature(make_feature("b"));
        let mut p1 = make_group("p1");
        p1.children = vec![GroupChild::Feature("b".to_string())];
        db.add_group(p1);
        let mut p2 = make_group("p2");
        p2.children = vec![GroupChild::Feature("a".to_string())];
        db.add_group(p2);
        let next = db.select_next(None, 0).unwrap();
        assert_eq!(next, "b");
    }

    /// A feature claimed by someone else within the lease window is excluded
    /// from selection; the same caller can still reclaim it; once the lease
    /// expires it becomes selectable by anyone again.
    #[test]
    fn select_next_respects_claim_lease() {
        let mut db = Database::new();
        let mut a = make_feature("a");
        a.claimed_by = Some("agent-1".to_string());
        a.claimed_at = Some(1_000);
        db.add_feature(a);

        assert_eq!(
            db.select_next(Some("agent-2"), 1_000),
            None,
            "another caller must not be handed a freshly claimed feature"
        );
        assert_eq!(
            db.select_next(Some("agent-1"), 1_000),
            Some("a".to_string()),
            "the same caller must still be able to reclaim its own feature"
        );
        assert_eq!(
            db.select_next(None, 1_000 + 4 * 3600),
            Some("a".to_string()),
            "an expired lease must stop blocking other callers"
        );
    }

    // --- Audit ---

    #[test]
    fn audit_features_catches_empty_criteria() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.acceptance_criteria = Vec::new();
        db.add_feature(f);
        let issues = db.audit_features_pure();
        assert!(issues.iter().any(|i| i.contains("acceptance_criteria")));
    }

    /// A specced feature with no touchpoints is a feature whose conflict
    /// surface is unknowable, and the audit has to say so. Filed against a
    /// feature that also has criteria and a test plan, so the finding cannot
    /// be the old spec-gap complaints under a new name.
    #[test]
    fn audit_features_flags_a_specced_feature_with_no_touchpoints() {
        let mut db = Database::new();
        let mut f = make_feature("blind");
        f.status = FeatureStatus::Specced;
        f.expected_touchpoints = Vec::new();
        db.add_feature(f);
        assert!(
            db.audit_features_pure()
                .iter()
                .any(|i| i == "blind: missing expected_touchpoints"),
            "issues were {:?}",
            db.audit_features_pure()
        );

        // The other half of the pair: fill the list and the finding goes away,
        // so what fired was the empty list and not the feature's mere presence.
        db.features
            .get_mut("blind")
            .unwrap()
            .expected_touchpoints
            .push("src/lib.rs".to_string());
        assert!(
            !db.audit_features_pure()
                .iter()
                .any(|i| i.contains("expected_touchpoints")),
            "issues were {:?}",
            db.audit_features_pure()
        );
    }

    /// Done records are exempt, and that one exemption is the whole of the
    /// archived one: `Database::feature_archived` defines archived as
    /// `archived_at.is_some() && status.is_done()`, so an archived record is
    /// a done record with a date on it.
    ///
    /// Driven through `validate_feature`, which is the only caller that can
    /// test the exemption at all. `audit_features` `continue`s on
    /// `is_done()` before the shared body is reached, so an audit-side
    /// assertion here would stay green with the exemption deleted and would
    /// be evidence of nothing; `validate_feature` has no done-skip of its
    /// own, so the shared body's is the one that has to fire.
    #[test]
    fn validate_feature_exempts_done_and_archived_records_from_the_touchpoint_check() {
        let mut db = Database::new();
        let mut f = make_feature("filed");
        f.status = FeatureStatus::Specced;
        f.expected_touchpoints = Vec::new();
        db.add_feature(f);
        db.add_group({
            let mut g = make_group("p1");
            g.children = vec![GroupChild::Feature("filed".to_string())];
            g
        });
        assert!(
            db.validate_feature("filed")
                .iter()
                .any(|e| e == "missing expected_touchpoints"),
            "the same record must be flagged while it is live: {:?}",
            db.validate_feature("filed")
        );

        // Wontfix: dropped work nobody is going to declare touchpoints for.
        db.features.get_mut("filed").unwrap().status = FeatureStatus::Wontfix;
        assert!(
            !db.validate_feature("filed")
                .iter()
                .any(|e| e.contains("touchpoints")),
            "errs were {:?}",
            db.validate_feature("filed")
        );

        // Archived, built the way the store means it — done, with the month
        // it is filed under. This is also the shape `Feature::archived_stub`
        // hands back for a record the load did not open.
        {
            let f = db.features.get_mut("filed").unwrap();
            f.status = FeatureStatus::Merged;
            f.archived_at = Some(1);
        }
        assert!(
            !db.validate_feature("filed")
                .iter()
                .any(|e| e.contains("touchpoints")),
            "errs were {:?}",
            db.validate_feature("filed")
        );

        // The date alone is not the exemption, and must not become one: a
        // record whose status says it is live is flagged whatever
        // `archived_at` holds. That is the half `feature_archived` spells out
        // — clearing the date is not what brings a record back out.
        db.features.get_mut("filed").unwrap().status = FeatureStatus::Specced;
        assert!(
            db.validate_feature("filed")
                .iter()
                .any(|e| e == "missing expected_touchpoints"),
            "errs were {:?}",
            db.validate_feature("filed")
        );
    }

    /// The audit side of the same rule: a merged record is not reported.
    ///
    /// Stated for the record, not as evidence about the shared body —
    /// `audit_features`' own `is_done()` skip is what covers this half, and
    /// this assertion holds with the shared body's exemption deleted. What it
    /// does bite is the check itself: with `touchpoint_findings` gone or
    /// never called, the first assertion fails.
    #[test]
    fn audit_features_does_not_report_touchpoints_for_a_merged_feature() {
        let mut db = Database::new();
        let mut f = make_feature("shipped");
        f.status = FeatureStatus::Specced;
        f.expected_touchpoints = Vec::new();
        db.add_feature(f);
        assert!(
            db.audit_features_pure()
                .iter()
                .any(|i| i == "shipped: missing expected_touchpoints"),
            "issues were {:?}",
            db.audit_features_pure()
        );

        {
            let f = db.features.get_mut("shipped").unwrap();
            f.status = FeatureStatus::Merged;
            f.archived_at = Some(1);
        }
        assert!(
            !db.audit_features_pure()
                .iter()
                .any(|i| i.starts_with("shipped:")),
            "issues were {:?}",
            db.audit_features_pure()
        );
    }

    /// `parallel_safe` with nothing to check it against is its own finding,
    /// and it names the flag — an assertion of disjointness nothing can
    /// verify is a different problem from missing data.
    #[test]
    fn audit_features_names_parallel_safe_when_the_touchpoints_are_empty() {
        let mut db = Database::new();
        let mut f = make_feature("claims-safe");
        f.status = FeatureStatus::Specced;
        f.parallel_safe = true;
        f.expected_touchpoints = Vec::new();
        db.add_feature(f);
        let issues = db.audit_features_pure();
        assert!(
            issues
                .iter()
                .any(|i| i == "claims-safe: parallel_safe=true with empty expected_touchpoints"),
            "issues were {:?}",
            issues
        );
        assert!(
            issues
                .iter()
                .any(|i| i == "claims-safe: missing expected_touchpoints"),
            "the plain finding stays too, so the two are distinct lines: {:?}",
            issues
        );

        // Clear the flag and only the plain finding is left, so the second
        // line is the flag's and not a duplicate of the first.
        db.features.get_mut("claims-safe").unwrap().parallel_safe = false;
        assert!(
            !db.audit_features_pure()
                .iter()
                .any(|i| i.contains("parallel_safe")),
            "issues were {:?}",
            db.audit_features_pure()
        );
    }

    /// A proposed feature is not flagged for touchpoints, because the audit
    /// is already calling that record incomplete for a reason that subsumes
    /// it.
    ///
    /// The record is built the way a load builds one: `recompute_status`
    /// derives `Proposed` from empty `acceptance_criteria` and no branch sha,
    /// and `plan::load` re-derives every status, so a `Proposed` record with
    /// criteria filled is a shape no store can hand out. The first assertion
    /// is the one that makes the exemption honest — the audit *does* speak
    /// about this record, so the suppressed touchpoint line is a duplicate
    /// rather than a silence.
    #[test]
    fn audit_features_does_not_flag_a_proposed_feature_for_touchpoints() {
        let mut db = Database::new();
        let mut f = make_feature("idea");
        f.status = FeatureStatus::Proposed;
        f.acceptance_criteria = Vec::new();
        f.branch_sha = None;
        f.parallel_safe = true;
        f.expected_touchpoints = Vec::new();
        let mut probe = f.clone();
        db.add_feature(f);

        // The status this test hand-sets is the status the derivation would
        // reach for this record, so the exemption is being tested against a
        // record the plan can actually contain.
        probe.status = FeatureStatus::Specced;
        assert!(
            crate::dag::recompute_status(&mut probe, 0) && probe.status == FeatureStatus::Proposed,
            "recompute_status derived {:?}, so this record is not really proposed",
            probe.status
        );

        let issues = db.audit_features_pure();
        assert!(
            issues
                .iter()
                .any(|i| i == "idea: missing acceptance_criteria"),
            "the exemption's premise: the audit already reports this record \
             incomplete, so a touchpoint line would repeat it. issues were {:?}",
            issues
        );
        assert!(
            !issues.iter().any(|i| i.contains("touchpoints")),
            "issues were {:?}",
            issues
        );

        // Spec it — criteria and all, the way `forgectl set-criteria` would — and
        // the same record is flagged, so the exemption is the status and not
        // some other reason the check never ran.
        {
            let f = db.features.get_mut("idea").unwrap();
            f.status = FeatureStatus::Specced;
            f.acceptance_criteria = vec!["crit 1".to_string()];
        }
        let issues = db.audit_features_pure();
        assert!(
            issues
                .iter()
                .any(|i| i == "idea: missing expected_touchpoints")
                && issues
                    .iter()
                    .any(|i| i == "idea: parallel_safe=true with empty expected_touchpoints"),
            "issues were {:?}",
            issues
        );
    }

    /// `validate-feature` and `audit-features` answer the same question about
    /// one record, which is the whole reason the check lives in one function.
    #[test]
    fn validate_feature_reports_the_same_touchpoint_gap_as_the_audit() {
        let mut db = Database::new();
        let mut f = make_feature("blind");
        f.status = FeatureStatus::Specced;
        f.parallel_safe = true;
        f.expected_touchpoints = Vec::new();
        db.add_feature(f);
        db.add_group({
            let mut g = make_group("p1");
            g.children = vec![GroupChild::Feature("blind".to_string())];
            g
        });
        let errs = db.validate_feature("blind");
        assert!(
            errs.iter().any(|e| e == "missing expected_touchpoints")
                && errs
                    .iter()
                    .any(|e| e == "parallel_safe=true with empty expected_touchpoints"),
            "errs were {:?}",
            errs
        );

        db.features
            .get_mut("blind")
            .unwrap()
            .expected_touchpoints
            .push("crates/core/src/dag.rs".to_string());
        assert!(
            !db.validate_feature("blind")
                .iter()
                .any(|e| e.contains("touchpoints")),
            "errs were {:?}",
            db.validate_feature("blind")
        );
    }

    #[test]
    fn audit_groups_catches_missing_goal() {
        let mut db = Database::new();
        let mut p = make_group("p1");
        p.goal = String::new();
        db.add_group(p);
        let issues = db.audit_groups();
        assert!(issues.iter().any(|i| i.contains("goal")));
    }

    #[test]
    fn audit_gates_catches_stale_sha() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.branch_sha = Some("abc".to_string());
        f.review_head_sha = Some("xyz".to_string());
        db.add_feature(f);
        let issues = db.audit_gates();
        assert!(issues.iter().any(|i| i.contains("review SHA stale")));
    }

    /// The two references only a group can hold, neither of which is a
    /// `GroupChild`: the scout feature, and a named parallel group's member
    /// list. Both are feature ids stored on a `Group`, so both are places a
    /// delete can leave a dangling id, and neither is reachable through
    /// `group-remove-feature`.
    ///
    /// Two-phase in both halves: the removal is refused while the reference
    /// stands and accepted once it is cleared, so a guard that refused
    /// everything would fail the second half.
    #[test]
    fn a_scout_feature_and_a_parallel_group_membership_each_hold_the_id() {
        let mut db = Database::new();
        db.add_feature(make_feature("aa"));
        let mut group = make_group("e1-core");
        group.scout_feature_id = Some("aa".to_string());
        db.add_group(group);

        let refused = db
            .remove_feature("aa")
            .expect_err("a scout feature is a reference");
        assert!(
            refused.contains("'e1-core'") && refused.contains("scout"),
            "the refusal must say which group holds it and how: {}",
            refused
        );
        assert!(db.features.contains_key("aa"), "and must change nothing");

        db.groups.get_mut("e1-core").unwrap().scout_feature_id = None;
        db.groups
            .get_mut("e1-core")
            .unwrap()
            .parallel_groups
            .push(crate::types::ParallelGroup {
                name: "wave-1".to_string(),
                feature_ids: vec!["aa".to_string()],
                depends_on: Vec::new(),
            });

        let refused = db
            .remove_feature("aa")
            .expect_err("a parallel group membership is a reference too");
        assert!(
            refused.contains("'e1-core'") && refused.contains("'wave-1'"),
            "the refusal must name the group and the parallel group: {}",
            refused
        );
        assert!(db.features.contains_key("aa"));

        db.groups
            .get_mut("e1-core")
            .unwrap()
            .parallel_groups
            .clear();
        db.remove_feature("aa")
            .expect("with every reference cleared the same call must go through");
        assert!(!db.features.contains_key("aa"));
    }

    /// Every holder is listed, not merely the first one found, and the list
    /// reads the same whatever order the records went in.
    ///
    /// `features` and `groups` are `HashMap`s, so the natural implementation of
    /// "who points at this" reports holders in whatever order the hasher chose,
    /// and two `HashMap`s built from the same records do not have to agree. A
    /// refusal whose wording moves between runs cannot be asserted on, diffed,
    /// or pasted into a bug report, which is why `references_to` sorts.
    ///
    /// Sixteen independently built databases rather than sixteen calls against
    /// one, and the whole holder list compared rather than a `contains` per
    /// name: repeating the call on a single `HashMap` re-reads one fixed
    /// iteration order and would pass with the sort deleted, and a `contains`
    /// sweep never looks at order at all.
    #[test]
    fn the_refusal_lists_every_holder_in_a_stable_order() {
        let expected = concat!(
            "feature 'bb' depends on it; ",
            "feature 'mm' depends on it; ",
            "feature 'zz' depends on it; ",
            "group 'e1-core' lists it as a child",
        );

        for attempt in 0..16 {
            let mut db = Database::new();
            db.add_feature(make_feature("aa"));
            // Rotated, so no attempt inserts the dependents in the order the
            // refusal is supposed to print them.
            let mut dependents = ["mm", "zz", "bb"];
            dependents.rotate_left(attempt % 3);
            for dependent in dependents {
                let mut feature = make_feature(dependent);
                feature.dependencies = vec!["aa".to_string()];
                db.add_feature(feature);
            }
            let mut group = make_group("e1-core");
            group.children = vec![GroupChild::Feature("aa".to_string())];
            db.add_group(group);

            let refused = db.remove_feature("aa").expect_err("four things hold it");
            let listed = refused
                .split_once(": ")
                .expect("the refusal names the id, then its holders")
                .1
                .split(". Unwire")
                .next()
                .expect("a split always yields one piece");
            assert_eq!(
                listed, expected,
                "attempt {} listed its holders differently",
                attempt
            );
            assert!(db.features.contains_key("aa"), "and removed nothing");
        }
    }

    /// A feature that depends on *other* work is removable: the guard is about
    /// what points at the id, not about what the id points at.
    ///
    /// The edges pointing out of a deleted record go with it, so they cannot
    /// dangle. Getting this backwards would make the command refuse exactly
    /// the throwaway it exists for — a record created by a mis-run
    /// `add-feature` and immediately wired to something.
    #[test]
    fn a_feature_with_dependencies_of_its_own_is_still_removable() {
        let mut db = Database::new();
        db.add_feature(make_feature("aa"));
        let mut junk = make_feature("x");
        junk.dependencies = vec!["aa".to_string()];
        db.add_feature(junk);

        db.remove_feature("x")
            .expect("nothing points at x, so x may go");
        assert!(!db.features.contains_key("x"));
        assert!(
            db.features.contains_key("aa"),
            "and what it pointed at must stay"
        );
    }

    /// An id the plan never held is refused by name, and nothing about the
    /// database changes.
    #[test]
    fn removing_an_unknown_id_is_refused_by_name() {
        let mut db = Database::new();
        db.add_feature(make_feature("aa"));

        let refused = db
            .remove_feature("typoo")
            .expect_err("an unknown id is not a silent success");
        assert!(
            refused.contains("typoo"),
            "the refusal must name the id: {}",
            refused
        );
        assert_eq!(db.features.len(), 1, "and must remove nothing");
        assert!(db.features.contains_key("aa"));
    }

    /// Makes the crate's own near-zero-*process*-I/O boundary (see
    /// architecture.md's Overview table) an executable check rather than a
    /// claim nobody verifies. This is exactly the class of drift that let a
    /// second, dead, hardcoded-"main" copy of sync_branch/run_ci/sync_review
    /// sit undetected in this file — spawning `git`/`cargo`/CI commands
    /// belongs in forge-git/forge-ci/forge-workflow, never in forge-core.
    ///
    /// Not zero, though: `node::ssh_keygen` and `pairing::sign_over` both
    /// legitimately shell out to `ssh-keygen` for key generation and
    /// signature verification — there is no pure-Rust story for either in
    /// this codebase, and neither is `git`/`cargo`/CI, the thing this check
    /// actually guards against (see `access.rs`'s module doc, which cites
    /// this test). So this is an allowlist, not a blanket ban: exactly the
    /// two call sites below may spawn, anything else spawning is the
    /// violation.
    ///
    /// Deliberately crude (source-text substring count, not an AST walk): a
    /// false positive here just means writing `Command::new(` in a comment
    /// or string literal, which is rare and easy to reword. Matching on
    /// `Command::new(` rather than the fully-qualified `std::process::Command`
    /// is deliberate too — an earlier version of this check matched only the
    /// qualified spelling, which let `pairing::sign_over`'s spawn (added via
    /// `use std::process::{Command, Stdio}`, the same unqualified import
    /// `node.rs` already used) go uncounted; matching the shorter form
    /// catches both import styles, which is the actual risk, since a false
    /// negative (an uncounted violation) is worse than a false positive here.
    #[test]
    fn forge_core_never_spawns_a_process_outside_its_own_tests_and_the_ssh_keygen_allowlist() {
        const ALLOWED_SPAWNS: &[(&str, &str)] = &[
            ("node.rs", "Command::new(\"ssh-keygen\")"),
            ("pairing.rs", "Command::new(\"ssh-keygen\")"),
        ];

        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for entry in std::fs::read_dir(&src_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
            let contents = std::fs::read_to_string(&path).unwrap();
            // Everything from `#[cfg(test)]` onward is exempt: test helpers
            // spawning `sh`/`git` to build a fixture repo are fine, and every
            // file in this crate puts its test module last, by convention.
            let production_code = contents
                .split_once("#[cfg(test)]")
                .map(|(before, _)| before)
                .unwrap_or(&contents);

            let spawn_count = production_code.matches("Command::new(").count();
            let allowed: Vec<&(&str, &str)> = ALLOWED_SPAWNS
                .iter()
                .filter(|(f, _)| *f == file_name)
                .collect();
            assert_eq!(
                spawn_count,
                allowed.len(),
                "{} has {} process spawn(s) in production code but only {} \
                 are allowlisted in this test — spawning belongs in \
                 forge-git, forge-ci, or forge-workflow, not forge-core, \
                 unless it is `ssh-keygen` key management added to \
                 ALLOWED_SPAWNS above with the same justification as the \
                 existing two",
                path.display(),
                spawn_count,
                allowed.len()
            );
            for (_, snippet) in allowed {
                assert!(
                    production_code.contains(snippet),
                    "{} was expected to contain the allowlisted spawn `{}` \
                     but does not — the call site moved or changed; update \
                     this test's allowlist to match",
                    path.display(),
                    snippet
                );
            }
        }
    }
}
