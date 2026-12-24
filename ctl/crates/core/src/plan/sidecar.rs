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
//!   makes `sync-branch`, `run-ci`, `sync-all`,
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
//! Whole-file JSON rather than appended JSONL lines is also deliberate, and was
//! measured rather than assumed: the lost-update window that would justify
//! appending is closed by the merge-and-publish protocol below, at 24
//! concurrent writers with nothing lost. See
//! `docs/technical/store-formats.md` (M3), which also names what would reopen
//! it — a single lost update at any concurrency, or [`MERGE_ATTEMPTS`] running
//! out.
//!
//! **Losing `derived.json` is survivable, and that is what makes caching
//! safe.** Merged-ness and wontfix-ness are *not* here: they are the archive
//! directory a plan file sits in plus its `outcome` key. Delete `derived.json`
//! and you lose branch/CI/review freshness for the features still in flight,
//! which one `forgectl sync-all-features` rebuilds; you lose nothing about what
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
//!
//! **Neither file is ever rewritten wholesale from memory.** Both are merged
//! entry by entry against what is on disk, because a process holds a
//! `Database` for as long as it runs and these two files are where every one
//! of its children's syncs, claims and flow registrations land in the
//! meantime. See [`write`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::dag;
use crate::db::Database;
use crate::plan::yaml::SaveOutcome;
use crate::plan::{git, merge_driver, paths, schema, yaml};
use crate::types::{
    Feature, FlowExecution, Group, RegisteredFlow, RegisteredVendor, SandboxConfig, SelectRecord,
};

/// What a load says when there is no derived cache to read.
///
/// One line, and the same line whether the file is absent or unreadable,
/// because the remedy is identical in both cases and the state that matters —
/// what has shipped — is unaffected either way.
pub const NO_DERIVED_STATE_NOTICE: &str = "No derived state cached for this plan — branch, CI and review status will read as unknown until `forgectl sync-all-features` runs.";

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
/// Fifteen fields, and the list is exhaustive by construction: it is exactly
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
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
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
    pub ci_interrupted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_infrastructure_class: Option<String>,
    #[serde(default)]
    pub ci_tests_collected: u32,
    #[serde(default)]
    pub ci_tests_executed: u32,
    #[serde(default)]
    pub ci_tests_skipped: u32,
    #[serde(default)]
    pub ci_head_sha: Option<String>,
    #[serde(default)]
    pub ci_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_run_started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_run_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_code_sha: Option<String>,
    #[serde(default)]
    pub ci_output: Option<String>,
    #[serde(default)]
    pub adopted_ci_evidence: Option<crate::types::AdoptedCiEvidence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub superseded_merge_commits: Vec<String>,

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
    pub claim_override: Option<String>,
    #[serde(default)]
    pub claimed_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_holder: Option<crate::types::ClaimHolder>,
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
            ci_interrupted: feature.ci_interrupted,
            ci_infrastructure_class: feature.ci_infrastructure_class.clone(),
            ci_tests_collected: feature.ci_tests_collected,
            ci_tests_executed: feature.ci_tests_executed,
            ci_tests_skipped: feature.ci_tests_skipped,
            ci_head_sha: feature.ci_head_sha.clone(),
            ci_run_id: feature.ci_run_id.clone(),
            ci_run_started_at: feature.ci_run_started_at,
            ci_run_pid: feature.ci_run_pid,
            ci_code_sha: feature.ci_code_sha.clone(),
            ci_output: feature.ci_output.clone(),
            adopted_ci_evidence: feature.adopted_ci_evidence.clone(),
            superseded_merge_commits: feature.superseded_merge_commits.clone(),
            claimed_by: feature.claimed_by.clone(),
            claimed_at: feature.claimed_at,
            claim_holder: feature.claim_holder.clone(),
            claim_override: feature.claim_override.clone(),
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
        feature.ci_interrupted = self.ci_interrupted;
        feature.ci_infrastructure_class = self.ci_infrastructure_class;
        feature.ci_tests_collected = self.ci_tests_collected;
        feature.ci_tests_executed = self.ci_tests_executed;
        feature.ci_head_sha = self.ci_head_sha;
        feature.ci_run_id = self.ci_run_id;
        feature.ci_run_started_at = self.ci_run_started_at;
        feature.ci_run_pid = self.ci_run_pid;
        feature.ci_code_sha = self.ci_code_sha;
        feature.ci_output = self.ci_output;
        feature.adopted_ci_evidence = self.adopted_ci_evidence;
        feature.superseded_merge_commits = self.superseded_merge_commits;
        feature.claimed_by = self.claimed_by;
        feature.claimed_at = self.claimed_at;
        feature.claim_holder = self.claim_holder;
        feature.claim_override = self.claim_override;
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
    #[serde(default)]
    pub merge_queue: Vec<crate::types::QueueEntry>,
    #[serde(default)]
    pub composition_conflicts: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub batches: BTreeMap<String, crate::batches::BatchRecord>,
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
            merge_queue: db.merge_queue.clone(),
            composition_conflicts: db
                .composition_conflicts
                .iter()
                .map(|(id, paths)| (id.clone(), paths.clone()))
                .collect(),
            batches: db
                .batches
                .iter()
                .map(|(name, batch)| (name.clone(), batch.clone()))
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
        db.merge_queue = self.merge_queue;
        db.composition_conflicts = self.composition_conflicts.into_iter().collect();
        db.batches = self.batches.into_iter().collect();
    }
}

// --- Reading and writing ---

/// What a `local.json` that exists and will not parse says, after the parse
/// error that named the file.
///
/// A missing one is silent and an unreadable *derived* cache costs one line —
/// but this file is refused outright, and the asymmetry is the whole point.
/// `derived.json` is a cache of facts git, CI and review still hold, so losing
/// it costs one `forgectl sync-all-features`. Nothing anywhere rebuilds a flow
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
pub(super) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("could not read {}: {}", path.display(), e))?;
    serde_json::from_str(&text).map_err(|e| format!("could not parse {}: {}", path.display(), e))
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

/// What the load read out of the two sidecars.
///
/// Carried on [`crate::plan::StoreState`] beside the plan files' baseline and
/// for the same reason: it is what lets the save that follows tell the entries
/// this process actually changed from the ones it merely read and carried
/// along. Without it a save has no way to write anything without writing
/// everything, and "everything" is a snapshot that may be minutes old.
///
/// A `Database` that was never loaded has a default baseline, which says
/// "this process knows nothing about any entry" — so it changes none of them
/// and overwrites none of them.
#[derive(Debug, Default, Clone)]
pub struct Baseline {
    pub derived: DerivedState,
    pub local: LocalState,
    /// Node-local queue and batch records are on their way into the plan, and the commit that holds them has not
    /// landed. Until it has, [`write`] leaves the node-local copy as it is. See [`super::shared`].
    pub moving: bool,
    /// Node-local batches that could not join a shared plan. They stay in `local.json`.
    pub kept: BTreeMap<String, crate::batches::BatchRecord>,
}

/// What the two sidecars hold on disk right now, hydrating nothing into a
/// `Database`.
///
/// The reader for a caller that is about to *replace* the store rather than
/// continue from it: `forgectl import --force` builds its database from a JSON
/// envelope, so it never loads, so its baseline would otherwise say "this
/// process knows nothing about any entry" — and [`write`]'s merge would then
/// keep every flow, vendor and derived record the export deliberately does not
/// contain. Adopting what is on disk as the baseline is what turns that merge
/// back into the replacement the command's own message promises.
///
/// The two files are treated exactly as they are everywhere else, and the
/// asymmetry is the same one the module header explains. A `derived.json` that
/// will not parse is a cache we are about to overwrite anyway, so it reads as
/// empty and silently — this is not a load, so nobody is about to be told that
/// branch and CI status went missing. A `local.json` that exists and will not
/// parse still refuses, because this file is its own only copy and "replace
/// the store" is not consent to destroy the one thing on disk that nothing
/// rebuilds.
pub fn baseline_of(store: &Path) -> Result<Baseline, String> {
    Ok(Baseline {
        derived: read_json(&derived_path(store)).unwrap_or_default(),
        local: read_local(&local_path(store))?.unwrap_or_default(),
        ..Baseline::default()
    })
}

/// Hydrate both sidecars into `db`, and hand back what they held.
///
/// Ordering note for the caller: this must happen before
/// `dag::recompute_status` runs over the features, because the claim lease it
/// restores is the only input that derives `InProgress`.
pub fn hydrate(store: &Path, db: &mut Database) -> Result<Baseline, String> {
    let mut derived = load_derived(store);
    let mut on_disk = derived.clone();
    super::repair::restore_interrupted_save(store, db, &mut derived, &mut on_disk);
    let local = load_local(store)?;
    let baseline = Baseline {
        derived: on_disk,
        local: local.clone(),
        ..Baseline::default()
    };
    derived.apply(db);
    local.apply(db);
    Ok(baseline)
}

/// Write both sidecars from `db`, keeping whatever another process recorded in
/// the meantime.
///
/// Called on every save, including the ones whose plan-file diff is empty —
/// which is every sync, every claim and all fifteen of workctl's. Those saves
/// end here: nothing is staged and nothing is committed.
///
/// **This is also the only concurrency guard those saves get**, and it has to
/// be, because the empty-change-set path returns before the plan files' own
/// per-entity re-read is ever reached. It used to be a wholesale rewrite from
/// this process's in-memory snapshot, and that made the ordinary shape of a
/// forgectl session a lost update: `workctl loop` holds a `Database` open for
/// minutes while its own `forgectl` children sync branches, record CI results and
/// take claims into these same two files, and the loop's next save — of one
/// unrelated field — put every one of those back the way they were at load.
/// Silently, with no commit and exit 0. Two agents holding the same claim is
/// the same bug wearing its worst hat.
///
/// So each file is a three-way merge instead: what this process read at load,
/// what it would write now, and what is on disk. An entry this process did not
/// change is left as the disk has it; an entry it did change is written.
/// Where both changed the same entry the last writer wins, which is all this
/// shape can honestly offer — but *losing an entry nobody was contending for*
/// is not a tradeoff, it is a bug, and it is the one this fixes. The store's
/// write lock narrows who can still be in this window to the writers it does
/// not exclude (see [`crate::plan::lock`]); it does not make last-writer-wins
/// on a contended entry into anything better.
///
/// The cost is one extra read and one extra parse of each file per save, on a
/// path that already serialises and writes both of them in full. No git
/// subprocess is added, which is what the empty-change-set path is protecting.
///
/// **The merge on its own is not enough, and this is where the rest of it
/// is.** A three-way merge answers "which entries are mine to write"; it says
/// nothing about *when*, and read-merge-render-rename is a read-modify-write
/// with a window in the middle of it. That protected the long-lived process
/// the paragraphs above are about and did nothing at all for the shape this
/// store actually runs — short-lived `forgectl` children, several at a time, which
/// is the whole `workctl`/sync fan-out. Ten concurrent `forgectl set-branch`
/// processes lost nine of the ten branch shas, every round, every process
/// exiting 0 with no message and no git subprocess involved; staggering the
/// same ten writes by 30 ms dropped the loss to one, which is the signature of
/// a window rather than of a merge that gets its answer wrong. The same shape
/// reaches the claim lease, which lives in `derived.json`: six agents each
/// told they hold `f1`, one record on disk.
///
/// So each file is published with a compare-and-swap, in [`publish`]: the
/// exact bytes the merge was computed from are kept, the file is re-read
/// immediately before the `rename`, and a merge computed from bytes that are
/// no longer there is thrown away and recomputed. It costs one extra read on
/// the uncontended path and nothing else, and it needs no lock file and no new
/// dependency.
pub fn write(store: &Path, db: &Database, baseline: &mut Baseline) -> Result<(), String> {
    // Read `local.json` before writing anything, so that the one refusal this
    // function has — a `local.json` that exists and will not parse — leaves
    // both files exactly as it found them. A save that refuses is a save the
    // caller will re-run. `publish` asks the same question again for itself,
    // on every attempt; this first ask is the one that keeps a refusal from
    // arriving after `derived.json` has already been written.
    let local_at = local_path(store);
    read_local(&local_at)?;

    // `derived.json` next, and note what an unreadable one does here: it is
    // overwritten, not refused. That is the same disposable-cache doctrine
    // the load follows — a cache we cannot read has nothing worth preserving,
    // and refusing would put a corrupt cache between a sync and its result.
    let derived_at = derived_path(store);
    let mine = DerivedState::from_database(db);
    publish(
        &derived_at,
        &baseline.derived,
        &mine,
        derived_rule,
        Unparseable::Overwrite,
    )?;
    // Adopt *our projection*, not the merged result: the question this
    // baseline answers on the next save is "did this process change this
    // entry", and the answer to that comes from what we last wrote, never
    // from what somebody else's entry now says. Adopting the merge instead
    // would make every one of another process's entries read as a change of
    // ours the next time round, and we would clobber them all — which is the
    // bug, one save later.
    baseline.derived = mine;

    let mut mine = LocalState::from_database(db);
    if db.records_shared {
        let held = &baseline.local;
        (mine.merge_queue, mine.composition_conflicts, mine.batches) = if baseline.moving {
            (
                held.merge_queue.clone(),
                held.composition_conflicts.clone(),
                held.batches.clone(),
            )
        } else {
            (Vec::new(), BTreeMap::new(), baseline.kept.clone())
        };
    }
    publish(
        &local_at,
        &baseline.local,
        &mine,
        local_rule,
        Unparseable::Refuse,
    )?;
    baseline.local = mine;
    Ok(())
}

/// How many times one sidecar write goes round the merge-publish-verify loop
/// before it accepts what is on disk.
///
/// Every extra round is provoked by another process having *succeeded*, so a
/// run of them is a run of other people's work landing rather than a spin, and
/// each one costs a read plus, at most, a few hundred microseconds of JSON.
/// Set well above the fan-out this store sees — `workctl loop` drives a
/// handful of `forgectl` children at once, and the reviewer's worst measured case
/// was ten concurrent processes — because one more round costs nothing and
/// running out costs an entry.
const MERGE_ATTEMPTS: usize = 32;

/// What to do about a sidecar that is there and will not parse.
///
/// The two files answer this differently and the asymmetry is the module's
/// oldest rule: `derived.json` is a cache that one `forgectl sync-all-features`
/// rebuilds, so an unreadable one is overwritten; `local.json` is the only
/// copy of every flow, execution transcript, vendor and the sandbox, in no
/// tree and on no ref, so an unreadable one stops the process rather than
/// being written over.
pub(super) enum Unparseable {
    Overwrite,
    Refuse,
}

/// Merge `mine` into whatever is on disk, publish the result, and then make
/// sure it is still there.
///
/// # Why a compare-and-swap is not enough on its own
///
/// The obvious fix for a read-modify-write is to keep the bytes the merge was
/// computed from, re-read immediately before the `rename`, and redo the merge
/// if they moved. That check is in the loop below and it is worth having: it
/// is what stops a merge computed from bytes that are already gone from being
/// renamed over the process that replaced them. The temporary is written and
/// flushed *before* that second read, which is the only reason the check is
/// worth taking at all — what remains between "the file still holds what I
/// merged" and the publish is one `rename` syscall rather than a create, a
/// write and an `fsync`. Bytes rather than `(mtime, size)`, because mtime
/// granularity is coarser than the window being measured on several
/// filesystems and these files are kilobytes.
///
/// It does **not** fix the failure this loop exists for, and measuring it is
/// the only way to see why. Ten concurrent `forgectl set-branch` processes against
/// one store still lost one to eight of the ten branch shas per round with the
/// compare-and-swap and nothing else — against nine or ten lost with neither.
/// The reason is that the window is not *independent* between processes: ten
/// short-lived processes started together run the same code at the same speed,
/// so they arrive at the re-read in phase. Every one of them reads, sees the
/// same unchanged bytes, and renames — and the interleaving the check is
/// supposed to catch (`A` reads, `A` renames, `B` reads) is precisely the one
/// that does not happen. A window being one syscall wide says nothing about
/// how often it is hit when the arrivals are correlated, and here they are
/// correlated almost perfectly. `ten_concurrent_processes_lose_no_derived_state`
/// is that measurement kept as a test.
///
/// # What does work: publish, then read back
///
/// So the publish is followed by a verification, and that is where the
/// guarantee actually lives. After the `rename` the file is read again. If it
/// no longer reflects what this process contributed — because another writer
/// merged from the same stale bytes and renamed over us — the contribution is
/// re-applied to what is there now, and published again. The check is a real
/// read of the published state, *after* the fact, so it does not care how the
/// two processes were interleaved or whether they were in phase.
///
/// The repair is a three-way merge with its arguments rotated, and this is the
/// part worth reading twice, because getting it wrong turns a lost update into
/// a resurrected one. [`merge`] is asked: *base* is what the disk held before
/// our write, *mine* is what it holds now, and *theirs* is what we published.
/// Per entry that yields:
///
/// - the entry is as it was before we wrote → nobody has touched it since, so
///   ours goes back on. This is the lost update, and it is the whole point.
/// - the entry now holds something else again → a *later* writer has moved it
///   on purpose, and it stays theirs. Last writer wins, which is the
///   granularity this file has always offered and still offers.
///
/// That second arm is what stops the repair from becoming a fight: two
/// processes claiming the same feature do not take turns reverting each other
/// for thirty-two rounds, they settle on the second one, exactly as they did
/// before any of this. Only an entry that has gone *back* to its pre-write
/// value is treated as lost.
///
/// The read-back is taken after a short [`settle`], and that is the third part
/// of the mechanism rather than a hedge: the processes that lose to each other
/// are in phase, so the writer about to overwrite us renames within
/// *microseconds* of our own rename. A read-back taken instantly can run
/// before that and see our own bytes; the same read a couple of milliseconds
/// later sees what actually happened. Reading later can only ever find more,
/// never less.
///
/// The loop ends when the disk agrees with what this process wants — usually
/// on the first read-back, because usually nobody else was writing.
///
/// # What this still does not promise
///
/// It is not mutual exclusion and it is not meant to be. Mutual exclusion is
/// [`crate::plan::lock`]'s job and it is held across the whole of a save — but
/// it is advisory, so what it excludes is other forgectl processes and not a
/// human's editor, an older `forgectl` on the same machine, or a hand-typed `git
/// -C <store>`. Against those, two writers touching *the same entry* still
/// settle on the last one to write, with neither told — that is the granularity this
/// file has always offered, and it is what six agents claiming the same
/// feature will still get. What is fixed here is narrower and is the thing
/// that was a bug rather than a tradeoff: an entry **nobody was contending
/// for** is no longer lost because somebody else happened to be writing a
/// different entry at the same moment. Ten concurrent processes writing ten
/// different features lost nine of ten before, and none of four hundred after.
///
/// A process killed between its publish and its read-back also leaves the
/// window it was about to check unchecked. Nothing here is a transaction.
///
/// # Cost, and the durability underneath
///
/// One extra read per sidecar per save, and one directory scan before it that
/// finds nothing whenever nobody else is saving; the render, the merge and the
/// write are the same ones this function always did. Both fall at the end of a
/// save, no read path pays either, and neither costs a lock file, a new
/// dependency or a git subprocess — which is what the empty-change-set path is
/// protecting. Under contention the scan repeats until the other writers have
/// landed, which is time spent waiting for work that is actually in flight
/// rather than a sleep taken on the chance that some is. See [`settle`].
///
/// The tmp + `sync_all` + `rename` underneath all of it is what makes a reader
/// see either all of one sidecar or none of it, and it matters more here than
/// it does for a plan file: a plan file torn by a crash is one entity, it is
/// on a ref, and `git checkout` brings it back, whereas `local.json` torn by a
/// crash is every flow, every execution transcript and the sandbox at once,
/// with no second copy anywhere. This was once a bare `std::fs::write`, which
/// truncates the one inode and then writes into it, so a crash, an OOM kill or
/// an ENOSPC anywhere inside the write the flow engine performs after *every
/// agent turn* left a truncated JSON object on disk. Pretty-printed because
/// the only reader who ever opens one by hand is doing so because something
/// has already gone wrong.
pub(super) fn publish<T: Serialize + DeserializeOwned>(
    path: &Path,
    base: &T,
    mine: &T,
    rule: fn(&str) -> Rule,
    unparseable: Unparseable,
) -> Result<(), String> {
    let base = value_of(path, base)?;
    let mine = value_of(path, mine)?;

    // What the disk held immediately before this process's last write, and
    // what that write put there. `None` until we have written anything, which
    // is what tells the first pass from all the ones after it.
    let mut published: Option<(Value, Value)> = None;

    for round in 1..=MERGE_ATTEMPTS {
        settle(&published, path);
        let seen = read_raw(path)?;

        // A test-only stop, so that a regression test can put a real
        // concurrent writer exactly in the window this loop exists to catch.
        // Nothing in a release build reads this.
        git::pause_for_tests(&format!(
            "{}-{}",
            git::PAUSE_INSIDE_SIDECAR,
            path.file_name().unwrap_or_default().to_string_lossy()
        ));

        // Read through `T` and re-serialise, never straight into a `Value`.
        // Everything the merge compares has to have been written by *this*
        // build, the disk copy included, or a field this build defaults and an
        // older one omitted would read as a difference in every entry — and
        // every entry would then be taken as ours to overwrite.
        let theirs: Option<Value> = match seen.as_deref() {
            None => None,
            Some(text) => match serde_json::from_str::<T>(text) {
                Ok(state) => Some(value_of(path, &state)?),
                Err(e) => match unparseable {
                    Unparseable::Overwrite => None,
                    Unparseable::Refuse => {
                        return Err(format!(
                            "could not parse {}: {}. {}",
                            path.display(),
                            e,
                            UNREADABLE_LOCAL_STATE_NOTICE
                        ))
                    }
                },
            },
        };

        let wanted = match &published {
            // The first pass: this process's state merged into the disk's.
            None => match &theirs {
                None => mine.clone(),
                Some(theirs) => merge(&base, &mine, theirs, rule),
            },
            // Every pass after it: the read-back. See the rotation of the
            // arguments in this function's docs — `was` is the base, what the
            // disk holds *now* is "mine", and what we published is "theirs".
            Some((was, ours)) => {
                let now = theirs.clone().unwrap_or_else(|| Value::Object(Map::new()));
                if &now == ours {
                    // The disk holds exactly what we put there.
                    return Ok(());
                }
                let repair = merge(was, &now, ours, rule);
                if repair == now {
                    // The disk has moved on, but not by reverting anything of
                    // ours: every difference is a later writer's own, and
                    // last writer wins is the granularity this file offers.
                    return Ok(());
                }
                repair
            }
        };

        let text = render(path, &wanted)?;
        if seen.as_deref() == Some(text.as_str()) {
            // Nothing to write — and on the first pass this is the ordinary
            // outcome for a command that changed nothing node-local.
            return Ok(());
        }

        let staged = yaml::stage_atomically(path, &text)?;
        if read_raw(path)? == seen {
            yaml::publish_staged(&staged, path)?;
            published = Some((theirs.unwrap_or_else(|| Value::Object(Map::new())), wanted));
            continue;
        }
        // The bytes we merged from are already gone. Publishing now would
        // rename our merge over the process that replaced them, which is the
        // lost update in its purest form.
        let _ = std::fs::remove_file(&staged);

        // Different per process and growing with the round, so that two savers
        // arriving together do not keep re-colliding in step. Short: the work
        // being repeated is a parse and a render, not a subprocess.
        std::thread::sleep(std::time::Duration::from_micros(
            200 * round as u64 + u64::from(std::process::id() % 97) * 10,
        ));
    }

    // Out of rounds. Everything this process contributed has been written at
    // least once and none of it belongs to the plan files, so the honest
    // report is that the node-local state may be a round behind — not that the
    // save failed and not that the ledger is at risk.
    eprintln!(
        "forgectl: {} is being rewritten by other forgectl or workctl processes faster \
         than this one can merge into it, so some of this command's node-local state \
         (branch, CI and review freshness, or a claim) may not have been recorded. \
         Nothing in the plan itself is affected.",
        path.display()
    );
    Ok(())
}

/// How long [`settle`] will wait for the store to go quiet before reading back
/// anyway.
///
/// Nothing is timed by this: the wait ends the instant the last writer
/// disposes of its staged bytes, and this only decides how long a wait that
/// will never end is allowed to look like one that has not ended yet. What
/// would never end is a temporary left by a process that died between staging
/// and renaming while its pid was reused by something still running — rare
/// twice over, and the reason the expiry is not an error: reading back anyway
/// is exactly what this function did before it could wait at all, so an expiry
/// is as good as the old behaviour and never worse.
const SETTLE_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

/// Let the other writers land before reading back what we published.
///
/// Not a lock: it is a wait for an observable fact, which is that nobody is
/// part-way through publishing this file. It is here because of *when* a lost
/// update happens rather than how often. The processes that lose to each other
/// are short-lived children started together, running the same code at the
/// same speed — they arrive at the publish in phase, within microseconds of
/// one another. A read-back taken immediately can therefore run before the
/// writer that is about to overwrite us has renamed, see our own bytes, and
/// conclude we are safe.
///
/// The fact this waits on is a staged temporary: one exists for exactly as
/// long as some process is between writing its bytes and either renaming them
/// into place or throwing them away, so [`super::stages_in_flight`] finding
/// none means no rename still to come can have been decided before ours
/// landed. Every rename after that point is settled by [`publish`]'s own
/// compare-and-swap against what the file holds *now*, and what it holds includes
/// our entries. The read taken next is therefore conclusive, and it is
/// conclusive because of something that was observed rather than because
/// enough of a second went by.
///
/// It used to sleep a jittered couple of milliseconds instead, on the
/// reasoning that a writer needs only microseconds to get from its check to
/// its rename. That is true of the writer and false of the machine: under a
/// saturated `cargo test --workspace` a thread sits off-CPU for tens of
/// milliseconds at a time, the read-back ran before the overwrite rather than
/// after it, and `ten_concurrent_processes_lose_no_derived_state` reported
/// real lost entries — the store's own guarantee resting on how much of the
/// next millisecond this process happened to get.
///
/// Nothing before the first publish waits at all, so no read path pays for
/// this and an uncontended save sees an empty directory scan.
fn settle(published: &Option<(Value, Value)>, path: &Path) {
    if published.is_none() {
        return;
    }
    let deadline = std::time::Instant::now() + SETTLE_BOUND;
    // Doubling, and jittered by pid so that two savers polling together do not
    // keep looking in step. It is a poll interval and not a window: shrinking
    // it only spends more scans noticing the same instant sooner.
    let mut poll = std::time::Duration::from_micros(100 + u64::from(std::process::id() % 61));
    while !yaml::stages_in_flight(path).is_empty() {
        if std::time::Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(poll);
        poll = (poll * 2).min(std::time::Duration::from_millis(5));
    }
}

/// One sidecar's bytes, pretty-printed and newline-terminated, so that the
/// same value always renders to the same text and a byte comparison against
/// the disk means what it says.
fn render(path: &Path, value: &Value) -> Result<String, String> {
    let mut text = serde_json::to_string_pretty(value)
        .map_err(|e| format!("could not render {}: {}", path.display(), e))?;
    text.push('\n');
    Ok(text)
}

/// The bytes of one sidecar as they are right now, or `None` when it is not
/// there.
///
/// Any read failure other than "not there" is an error rather than an absence,
/// and that matters for exactly one of the two files: reading a `None` off a
/// `local.json` that exists but cannot be read would send the merge down the
/// nothing-to-reconcile-with path and write this process's snapshot over the
/// one copy of every flow and transcript in the store.
fn read_raw(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read {}: {}", path.display(), e)),
    }
}

// --- The merge ---

/// How one top-level field of a sidecar is reconciled with the copy on disk.
pub(super) enum Rule {
    /// A map of entities, keyed by id: merged key by key. This is the rule
    /// that matters — it is what lets a process that changed nothing about
    /// feature `x` leave `x`'s record exactly as it found it.
    Entries,
    /// One indivisible value: ours if we changed it, otherwise theirs.
    Whole,
    /// An append-only log: theirs, with whatever we appended re-appended.
    Log,
    /// The merge queue: an ordered list of tickets, merged ticket by ticket.
    Line,
}

/// `derived.json` is one map of features and nothing else.
///
/// The catch-all is the rule for a field this build has no name for, and
/// [`Rule::Whole`] is the safe answer for one: a value we cannot have changed
/// compares equal to itself and stays as the disk has it.
pub(super) fn derived_rule(field: &str) -> Rule {
    match field {
        "features" => Rule::Entries,
        _ => Rule::Whole,
    }
}

/// `local.json`'s six collections, and what each of them is.
///
/// `sandbox` is one configuration, not a set of entries, so it merges whole.
/// `select_history` is the only append-only log in either file: two processes
/// each recording a selection is not a conflict, and losing one of them would
/// make `is_spinning` under-count exactly when two agents are churning.
///
/// `merge_queue` and `composition_conflicts` hold one entry per ticket. They once merged whole, and that lost
/// tickets. A command reads the line before its save takes the write lock, so the second of two `queue-add`
/// commands held a line without the first one's ticket. It wrote that line over the first, and both had said yes.
/// The lock cannot fix that without being held from load to save, which [`crate::plan::lock`] rules out: a parent
/// would wait for its own child. The merge fixes it, under the lock the save already holds.
// Plan: no feature id yet; "Lost tickets" in docs/prototypes/forge-build-checklist.md
// Intent: two writers of one unshared plan never lose a ticket that neither of them removed.
// Approach: the three-way merge every other collection of this file has, one ticket at a time, in line order.
// Status: implemented, compile only, untested. It is on for every plan. The file's format is the same.
fn local_rule(field: &str) -> Rule {
    match field {
        "flows"
        | "flow_executions"
        | "vendors"
        | "remediation_attempts"
        | "batches"
        | "composition_conflicts" => Rule::Entries,
        "select_history" => Rule::Log,
        "merge_queue" => Rule::Line,
        _ => Rule::Whole,
    }
}

fn value_of<T: Serialize>(path: &Path, value: &T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|e| format!("could not render {}: {}", path.display(), e))
}

/// Three-way merge of one sidecar object: `base` is what the caller read
/// before, `mine` what it would write now, `theirs` what is on disk.
///
/// It runs on `serde_json::Value` rather than on the typed states because
/// comparing two `RegisteredFlow`s or two `FlowExecution`s means deriving
/// `PartialEq` down a dozen runtime types in `types.rs` — a change to the
/// model, which criterion 8 keeps out of this feature. JSON equality of two
/// values serialised by the same build is the same question and needs no new
/// derive on anything. All three sides *are* serialised by this build, the
/// disk copy included; [`publish`] reads it through the typed state first, and
/// the reason that matters is spelled out there.
///
/// The names are the ordinary ones for the ordinary call, and [`publish`]'s
/// second pass deliberately rotates them — read the argument list, not the
/// parameter names, when following that path.
fn merge(base: &Value, mine: &Value, theirs: &Value, rule: fn(&str) -> Rule) -> Value {
    let (Some(base_o), Some(mine_o), Some(theirs_o)) =
        (base.as_object(), mine.as_object(), theirs.as_object())
    else {
        // Ours is always an object, so this is a disk copy that is not one at
        // all. There is nothing to merge with; write what we have.
        return mine.clone();
    };
    let mut merged = Map::new();
    for field in union(base_o, mine_o, theirs_o) {
        let (b, m, t) = (base_o.get(&field), mine_o.get(&field), theirs_o.get(&field));
        let value = match rule(&field) {
            Rule::Entries => merge_entries(b, m, t),
            Rule::Whole => merge_whole(b, m, t),
            Rule::Log => merge_log(b, m, t),
            Rule::Line => merge_line(b, m, t),
        };
        if let Some(value) = value {
            merged.insert(field, value);
        }
    }
    Value::Object(merged)
}

// The three-way merge helpers `publish` applies to one sidecar object —
// `union`, `merge_entries` (with the lease rule of
// `sync-all-clobbers-renewed-claim`), `merge_whole`, `merge_log`, `merge_line`. One module
// with this file; split out only for the navigation ceiling.
include!("sidecar_merge.rs");

// --- Tests ---

#[cfg(test)]
mod tests {
    include!("tests/sidecar.rs");
}
use crate::plan::schema::FileRead;

#[derive(Debug, Default)]
pub struct StoreState {
    pub baseline: BTreeMap<PathBuf, String>,
    /// Where this state was read from, so that a later question about an
    /// archived id can open the one file that answers it. See [`thaw_feature`].
    pub root: PathBuf,
    /// The archived entities this load will not project: where each one's
    /// file sits, and its bytes once something has asked to see them.
    ///
    /// Dormancy is deliberately *not* a field on `Feature`. The two look alike
    /// and mean different things: `Feature::archived_at` says "this record
    /// belongs in the archive", which is equally true of one imported from a
    /// JSON envelope with a full body, while this says "this file is not this
    /// save's to write". Only the second may be withheld from the projection,
    /// and conflating them would have `forgectl import` write empty files over
    /// history.
    pub dormant: Dormancy,
    /// The dates the last successful [`save`] filed things under.
    ///
    /// The top rung of the completion-date ladder, and the reason it is a rung
    /// at all is `workctl loop`: it holds one database open across a dozen
    /// saves, and the fallback sources are not stable across them — the plan
    /// repository's own HEAD date moves every time this store commits. Without
    /// a pin, a feature archived by one save is re-dated by the next and its
    /// file walks between months for the rest of the run.
    pub completed: schema::CompletedAt,
    /// The same idea for the two node-local sidecars: what they held when this
    /// database was loaded, so that the save which follows can write the
    /// entries this process changed without writing over the ones another
    /// process changed while it was thinking. See [`self::write`].
    pub sidecars: self::Baseline,
    pub upgraded: usize,
    pub poison: Option<String>,
    /// What the most recent [`save`] against this store did, as a fact a
    /// caller can branch on rather than a sentence it has to read.
    ///
    /// It lives on the store's state and not in the error because
    /// `Database::save` returns `Result<(), String>` and must keep doing so;
    /// see [`SaveOutcome`] for why that constraint is worth honouring and what
    /// the two failing arms mean. Every call to `save` sets it, success
    /// included, so it can never be read as stale news from an earlier one.
    pub last_save: SaveOutcome,
    /// Sets of `(kind, id)` entities a [`save`] writes together or not at all:
    /// one contested member refuses the whole save. A set is kept until a save
    /// lands.
    pub bound: Vec<BTreeSet<(String, String)>>,
    /// Set when a save refused a bound set as a whole, and cleared by
    /// [`crate::Database::take_refused_binding`]. The bound set stays, so a
    /// retry of the same in-memory change is refused again. A session that
    /// has to go on reloads from the disk instead.
    pub bound_refused: bool,
    /// What the next plan commit says about itself. See [`super::note`].
    pub note: Option<super::note::CommitNote>,
}

/// The archived entities a save must leave exactly where it found them, by
/// id: the features in one map and the groups in the other.
///
/// Two maps keyed by id rather than one keyed by `(kind, id)` because every
/// question asked of this is asked with a `&str` in hand, on a path this
/// feature exists to keep proportional to *open* work. A tuple key has no
/// `Borrow<(&str, &str)>`, so each of those lookups would allocate two
/// `String`s to ask about history.
///
/// [`schema::render`] is handed the whole of it and projects nothing that is
/// in it, which is what makes "an archived file is never rewritten" a property
/// of the projection rather than a rule someone has to remember. The deletes
/// fall out of the same fact: `Changes::between` only removes paths the
/// baseline holds, and [`thaw_feature`] deliberately does not put one there.
#[derive(Debug, Default)]
pub struct Dormancy {
    pub features: BTreeMap<String, DormantFile>,
    pub groups: BTreeMap<String, DormantFile>,
}

/// One archived file the load listed but did not project.
#[derive(Debug)]
pub struct DormantFile {
    /// Where the file sits relative to the store — the path the load read off
    /// the archive's directory names, and the baseline key it will take if
    /// this record is ever woken.
    pub relative: PathBuf,
    /// The file's own bytes, once a [`thaw_feature`] has read them, so that
    /// the [`wake_feature`] which may follow adopts exactly the text the
    /// record in memory was built from rather than re-reading a file that
    /// might have moved underneath it in between.
    text: Option<String>,
}

impl StoreState {
    /// Record that `relative` is written in a format this build does not
    /// produce. The first such file wins: it is the one to name, and a second
    /// message about a second file adds nothing a human would act on
    /// differently.
    fn poison_with(&mut self, relative: &Path, format_version: u32) {
        if self.poison.is_none() {
            self.poison = Some(format!(
                "{} is at plan format version {}, and this forgectl writes version {}. \
                 The plan loaded, but it cannot be written back: rewriting a newer file \
                 at an older version would silently drop whatever this build could not \
                 parse. Upgrade forgectl.",
                relative.display(),
                format_version,
                schema::PLAN_FORMAT_VERSION
            ));
        }
    }
}

/// Read a whole plan store.
///
/// `Database::load` is a delegation to this, and the contract it has always
/// had is the first line of it: a store that does not exist is an empty
/// `Database` and nothing is created. A read-only invocation in an unrelated
/// repository must not leave a plan store behind, and `forgectl tree-status`
/// running from the Stop hook is exactly that invocation.
///
/// The order of the rest is forced by what depends on what:
///
/// 1. list the archive's directories — names only, not one file opened — and
///    put a stub in the map for each id found there;
/// 2. `plan.yaml` for the project settings;
/// 3. read every *active* entity file, dispatching on its declared format
///    version and stashing its bytes in the baseline;
/// 4. the sidecars, which restore the derived facts *and the claim lease*;
/// 5. `dag::recompute_status` over every feature — which is step 5 precisely
///    because the claim lease from step 4 is the only input that derives
///    `InProgress`.
///
/// **Step 1 is what keeps the cost of a load proportional to open work.** A
/// finished feature is still an answer the DAG needs — an active feature is
/// allowed to depend on one, and `feature_deps_closed` reads an id it cannot
/// find as *not done*, which stalls the whole plan — but the only thing it
/// needs to know is that the id is done. Presence under `archive/` is proof
/// of exactly that, because [`schema::FeatureFileV1::from_feature`] refuses to
/// archive a feature with no outcome to record. So the id and its month come
/// out of the path, the body stays on disk, and a store whose archive is
/// larger than its active set costs one `read_dir` per month instead of a
/// parse per file. What needs the body — `show-feature`, `export`,
/// `plan-position`, `reopen` — asks for it by name; see [`thaw_feature`].
///
/// What that does and does not buy, stated plainly so nobody reads more into
/// it: no archived file is opened, parsed or held. The residual cost of
/// history is one stub per archived id — a map entry the DAG passes over — so
/// a load is O(open work) in I/O and still O(total ids) in iteration. Taking
/// the second half as well would mean threading a done-set through every
/// mutually recursive function in `dag.rs`, and a map entry is not worth that.
///
/// Not one git subprocess anywhere in it. The Stop hook runs `forgectl
/// tree-status` under a 15-second timeout and exits 0 on every path, so
/// anything slow or blocking here degrades to trunk protection quietly
/// switching itself off.
pub fn load(store: &Path) -> Result<(Database, StoreState), String> {
    if !store.exists() {
        return Ok((Database::new(), StoreState::default()));
    }

    let mut state = StoreState {
        root: store.to_path_buf(),
        ..StoreState::default()
    };
    let mut db = Database::new();

    // The archive first, and by name only. Doing it before the active set is
    // also what preserves the tie-break the two-tree layout has always had:
    // an id present in both trees resolves to the archived copy, because the
    // archive is where merged-ness is recorded and an active file cannot say
    // anything about it.
    for (slot, at) in archive_slots(store, "features")? {
        db.features
            .insert(slot.id.clone(), Feature::archived_stub(&slot.id, at));
        state.dormant.features.insert(
            slot.id,
            DormantFile {
                relative: slot.relative,
                text: None,
            },
        );
    }
    for (slot, at) in archive_slots(store, "groups")? {
        db.groups
            .insert(slot.id.clone(), Group::archived_stub(&slot.id, at));
        state.dormant.groups.insert(
            slot.id,
            DormantFile {
                relative: slot.relative,
                text: None,
            },
        );
    }

    // `plan.yaml`. Absent is not an error: it is what a store looks like
    // between `bootstrap` and the save that triggered it, and both settings it
    // carries already mean "unset" when empty.
    let plan_rel = PathBuf::from("plan.yaml");
    if let Some(text) = read_into_baseline(store, &plan_rel, &mut state)? {
        let read = schema::read_plan_file(&text).map_err(|d| corruption(&plan_rel, d))?;
        if let Some(file) = accept(read, &plan_rel, &mut state) {
            file.apply(&mut db);
        }
    }

    // `.gitattributes`: not part of the `Database` model at all (nothing here
    // ever calls `.apply()` on it) — this exists only so `state.baseline`
    // agrees with disk the moment this store is loaded, the same reason
    // `plan.yaml` is read this way just above. Without it, every *fresh*
    // `load()` of an already-configured store would see this path as absent
    // from its own baseline while `render()` still wants to write it, and
    // `Inspection::of` would read the file already sitting there (written by
    // whichever save put it there first) as somebody else's concurrent
    // creation — a false conflict on every second load of a healthy store,
    // not a race at all.
    let _ = read_into_baseline(store, &PathBuf::from(".gitattributes"), &mut state)?;

    for slot in index_active(store, "features")? {
        if let Some(winner) = state.dormant.features.get(&slot.id) {
            warn_duplicate("feature", &slot.id, &winner.relative);
            // Into the baseline all the same, and that is what heals the
            // duplicate. The archived copy wins, so nothing is projected at
            // this path; a path the baseline holds and the projection does
            // not is a delete, so the next save removes the stale file rather
            // than leaving it to warn on every invocation forever. Reading it
            // is also what keeps it out of `Inspection`'s "I did not read this
            // and it already exists" arm, which would otherwise contest the
            // whole entity and make a `reopen` of this id impossible.
            read_into_baseline(store, &slot.relative, &mut state)?;
            continue;
        }
        let Some(text) = read_into_baseline(store, &slot.relative, &mut state)? else {
            continue;
        };
        let read = schema::read_feature_file(&text).map_err(|d| corruption(&slot.relative, d))?;
        let Some(file) = accept(read, &slot.relative, &mut state) else {
            continue;
        };
        if let Some(at) = file.completed_at {
            state.completed.features.insert(slot.id.clone(), at);
            if file.completion_guessed {
                state.completed.guessed_features.insert(slot.id.clone());
            }
        }
        let feature = file
            .into_feature(&slot.id)
            .map_err(|e| format!("{}: {}", slot.relative.display(), e))?;
        db.features.insert(slot.id.clone(), feature);
    }

    for slot in index_active(store, "groups")? {
        if let Some(winner) = state.dormant.groups.get(&slot.id) {
            warn_duplicate("group", &slot.id, &winner.relative);
            read_into_baseline(store, &slot.relative, &mut state)?;
            continue;
        }
        let Some(text) = read_into_baseline(store, &slot.relative, &mut state)? else {
            continue;
        };
        let read = schema::read_group_file(&text).map_err(|d| corruption(&slot.relative, d))?;
        let Some(file) = accept(read, &slot.relative, &mut state) else {
            continue;
        };
        let group = file
            .into_group(&slot.id)
            .map_err(|e| format!("{}: {}", slot.relative.display(), e))?;
        db.groups.insert(slot.id.clone(), group);
    }

    // Barriers are never archived, so there is no dormant half to consult.
    for slot in index_active(store, "barriers")? {
        let Some(text) = read_into_baseline(store, &slot.relative, &mut state)? else {
            continue;
        };
        let read = schema::read_barrier_file(&text).map_err(|d| corruption(&slot.relative, d))?;
        let Some(file) = accept(read, &slot.relative, &mut state) else {
            continue;
        };
        let barrier = file
            .into_barrier(&slot.id)
            .map_err(|e| format!("{}: {}", slot.relative.display(), e))?;
        db.barriers.insert(slot.id.clone(), barrier);
    }

    // Flake audits are never archived either.
    for slot in index_active(store, crate::flake_audit::STORE_KIND)? {
        let Some(text) = read_into_baseline(store, &slot.relative, &mut state)? else {
            continue;
        };
        let read =
            schema::read_flake_audit_file(&text).map_err(|d| corruption(&slot.relative, d))?;
        let Some(file) = accept(read, &slot.relative, &mut state) else {
            continue;
        };
        let audit = file
            .into_audit(&slot.id)
            .map_err(|e| format!("{}: {}", slot.relative.display(), e))?;
        db.flake_audits.insert(slot.id.clone(), audit);
    }

    state.sidecars = self::hydrate(store, &mut db)?;
    super::shared::load(store, &mut db, &mut state)?;

    let now = now_secs();
    for feature in db.features.values_mut() {
        dag::recompute_status(feature, now);
    }

    Ok((db, state))
}

/// Adopt whatever is at `store` right now as `state`'s baseline, so that the
/// save which follows **replaces** the store instead of merging into it.
///
/// A save writes the files its projection wants and deletes the ones the
/// baseline holds and the projection does not. That second half is the whole
/// of "replace", and it is why a database which never loaded — whose baseline
/// is therefore empty — cannot express one: it computes zero deletes, so every
/// entity already on disk survives whatever it is asked to write over it.
/// `forgectl import --force` is exactly that database, built by `serde_json` from
/// an export envelope, and it is the one command that exists for disaster
/// recovery: restoring a backup taken after a feature was deleted used to
/// silently resurrect that feature, while the command's own refusal message
/// promised to "overwrite" the store.
///
/// **This reads bytes, not plan files.** No YAML is parsed, no format version
/// is judged, no id is checked. The store this runs against is by definition
/// one somebody is trying to recover — half-written, at a version this build
/// cannot read, corrupt in a file that has nothing to do with the export — and
/// a replacement that first insists on understanding what it is replacing is
/// no recovery at all. Every file the projection can produce is enumerated the
/// same way [`load`] enumerates them, so the delete set is exactly the set of
/// files this writer owns; anything else in the checkout is somebody else's
/// and is left alone.
///
/// Fetch and merge `branch` from `url` into `store`'s checkout — [`git::pull`]
/// — and then refuse the result if it would leave the plan with a dependency
/// cycle.
///
/// This exists because of a real hole in git's own merge-driver dispatch,
/// established empirically and recorded in [`merge_driver`]'s module docs: a
/// cycle formed by two *different* feature files (A gains a dependency on B
/// in one branch, B gains a dependency on A in the other, neither branch
/// touching the other's file) never produces a content conflict on either
/// path, so no per-file merge driver is ever invoked for it — git merges both
/// files cleanly on its own. [`merge_driver`] can therefore only catch a
/// feature depending on itself; every cycle spanning more than one file has
/// to be caught here, after the fact, over the whole merged graph, which is
/// the only point in the pipeline that ever loads more than one file at once.
///
/// A cycle caught here means git's own opinion of the merge (success, clean,
/// exit 0) disagrees with the plan's — so this is the one case where the
/// merge is unwound after git already accepted it, with `git reset --hard`
/// back to the branch's pre-pull tip (verified end to end: `git merge
/// --abort` looks like the obvious tool but does not work here — by the time
/// this runs, `git pull` has already made a real merge *commit*, `MERGE_HEAD`
/// is already gone, and `merge --abort` fails with "There is no merge to
/// abort"; `reset --hard` is the operation that actually undoes a committed
/// merge). Contrast a driver-level conflict ([`merge_driver::run_driver`]
/// exiting non-zero), which is left exactly as git leaves any failed merge —
/// conflicted, with markers in the working tree — because that is criterion
/// 6's own contract, not a bug to unwind.
pub fn sync_plan_from(store: &Path, url: &str, branch: &str) -> Result<(), String> {
    let bare = paths::bare_dir(store);
    if bare.is_dir() {
        // Best-effort, same reasoning as the call in `attempt`: a sync should
        // not depend on some earlier mutating command having already
        // configured this node's driver.
        let _ = merge_driver::configure(&bare, &merge_driver::this_forgectl_exe());
    }
    // Recorded *before* the pull, not read back from a ref the pull might
    // clear: `git merge --abort` only works while a merge is mid-flight
    // (conflicted, uncommitted) — once `git pull` has made a real merge
    // commit, which is exactly what happens on the success path this
    // function is guarding, `MERGE_HEAD` is already gone and `merge --abort`
    // fails outright ("There is no merge to abort"). Confirmed by running
    // this end to end before trusting the claim: the first version of this
    // function used `merge --abort` here and it did not work. `reset --hard`
    // back to the sha this branch pointed at a moment ago is the operation
    // that actually undoes a *committed* merge, on both the ref and the
    // working tree the caller reads next.
    let before = git::output(store, &["rev-parse", "HEAD"])?;
    git::pull(store, url, branch)?;

    let (db, _state) = load(store)?;
    if let Some(cycle) = first_dependency_cycle(&db) {
        git::output(store, &["reset", "--hard", &before])?;
        return Err(format!(
            "sync from {url} ({branch}) would create a dependency cycle and was \
             refused: {cycle}. The merge has been undone; the plan is unchanged."
        ));
    }
    Ok(())
}

/// The first dependency edge, in feature-id order, whose target can already
/// reach its source — i.e. the edge that closes a cycle — or `None` if the
/// graph is acyclic. Built on [`dag::has_cycle`], which already answers "does
/// `dep` reach `feature_id`" by walking the very edges this checks, so a
/// cycle spanning any number of features and any number of files is found
/// the same way a single self-loop would be.
fn first_dependency_cycle(db: &Database) -> Option<String> {
    let mut ids: Vec<&String> = db.features.keys().collect();
    ids.sort();
    for id in ids {
        let feature = &db.features[id];
        let mut deps = feature.dependencies.clone();
        deps.sort();
        for dep in deps {
            if dag::has_cycle(&db.features, id, &dep) {
                return Some(format!("{id} -> {dep}"));
            }
        }
    }
    None
}

/// The sidecars are adopted too, for the same reason and with the same effect:
/// see [`self::baseline_of`].
pub fn adopt_baseline(store: &Path, state: &mut StoreState) -> Result<(), String> {
    state.baseline.clear();
    read_into_baseline(store, Path::new("plan.yaml"), state)?;
    // Same reasoning as `load`'s own read of this path: it is not part of
    // the `Database` model, but it is part of what `render()` always wants
    // to write, so a baseline that omits it reads the file this very save
    // put there as somebody else's concurrent creation.
    read_into_baseline(store, Path::new(".gitattributes"), state)?;
    read_into_baseline(store, Path::new(super::shared::MARKER), state)?;
    let kinds = [
        "features",
        "groups",
        "barriers",
        crate::flake_audit::STORE_KIND,
    ];
    for kind in kinds.into_iter().chain(super::shared::KINDS) {
        for slot in index(store, kind)? {
            read_into_baseline(store, &slot.relative, state)?;
        }
    }
    state.sidecars = self::baseline_of(store)?;
    Ok(())
}

/// One entity file the index found.
pub(super) struct Slot {
    /// Where the file sits relative to the store. Also its baseline key, and
    /// the name every diagnostic about it uses — an absolute path in an error
    /// about a plan file tells the reader nothing they did not already know.
    pub(super) relative: PathBuf,
    /// The file's stem, which *is* the entity's id. The body's own `id` key is
    /// checked against this rather than trusted, so a `git mv` that renamed
    /// the file without renaming the entity is an error rather than a
    /// resurrection under a new id.
    pub(super) id: String,
}

/// Every `<kind>/*.yaml` in the store, active files first and then the
/// archive, each group sorted by id.
///
/// Order matters twice. Sorting makes the load deterministic where `read_dir`
/// is not, and putting the archive last means that when the same id somehow
/// exists in both trees the archived copy is the one that survives — which is
/// the safe direction, because the archive is where merged-ness is recorded
/// and an active file cannot say anything about it.
///
/// [`load`] no longer uses this: it wants the two trees separately, because it
/// reads one and only lists the other. What is left is [`adopt_baseline`],
/// which must keep enumerating the whole of both — `forgectl import --force`
/// deletes the files its baseline holds and its projection does not, so an
/// archive missing from that baseline is an archive a restore cannot replace.
pub(super) fn index(store: &Path, kind: &str) -> Result<Vec<Slot>, String> {
    let mut slots = Vec::new();
    collect(store, &PathBuf::from(kind), &mut slots)?;
    for (month, _) in archive_months(store)? {
        collect(store, &month.join(kind), &mut slots)?;
    }
    Ok(slots)
}

/// Every `<kind>/*.yaml` in the active set, sorted by id.
pub(super) fn index_active(store: &Path, kind: &str) -> Result<Vec<Slot>, String> {
    let mut slots = Vec::new();
    collect(store, &PathBuf::from(kind), &mut slots)?;
    Ok(slots)
}

/// Every archived `<kind>/*.yaml`, each paired with the first second of the
/// month its path names.
///
/// **Nothing here opens a file.** One `read_dir` for `archive/`, one per year,
/// one per month, and one per month's `<kind>/` — and what comes back is a
/// list of ids and months, which is the whole of what a load needs to know
/// about work that finished. The date is the month's start rather than the
/// instant in the file's `completed_at` key, because that is the resolution
/// the path carries; the exact value arrives with the body when the record is
/// thawed, and until then nothing may write it back.
fn archive_slots(store: &Path, kind: &str) -> Result<Vec<(Slot, u64)>, String> {
    let mut out = Vec::new();
    for (month, at) in archive_months(store)? {
        let mut slots = Vec::new();
        collect(store, &month.join(kind), &mut slots)?;
        out.extend(slots.into_iter().map(|slot| (slot, at)));
    }
    Ok(out)
}

/// The `archive/<YYYY>/<MM>` directories, in order and with each one's month
/// resolved to a timestamp, or nothing at all if the store has never archived
/// anything.
///
/// A directory whose name is not a year or not a month in `1..=12` is not one
/// this writer produced, so it is skipped rather than guessed at — the same
/// answer [`subdirectories`] already gives a name that is not UTF-8. Guessing
/// would be worse than ignoring: a month this code could not name would come
/// back with some fallback date, and the next save would move every file under
/// it into whatever month that date fell in.
fn archive_months(store: &Path) -> Result<Vec<(PathBuf, u64)>, String> {
    let archive = PathBuf::from("archive");
    let mut months = Vec::new();
    for year_name in subdirectories(&store.join(&archive))? {
        let Ok(year) = year_name.parse::<i64>() else {
            continue;
        };
        let year_rel = archive.join(&year_name);
        for month_name in subdirectories(&store.join(&year_rel))? {
            let Ok(month) = month_name.parse::<u32>() else {
                continue;
            };
            if !(1..=12).contains(&month) {
                continue;
            }
            months.push((year_rel.join(month_name), schema::month_start(year, month)));
        }
    }
    Ok(months)
}

/// The sorted names of `dir`'s subdirectories, or an empty list when `dir`
/// does not exist.
fn subdirectories(dir: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for entry in dir_entries(dir)? {
        if !entry.path().is_dir() {
            continue;
        }
        // A directory whose name is not valid UTF-8 cannot be part of an
        // `archive/<YYYY>/<MM>` path this writer produced, so it is somebody
        // else's and is left alone rather than refused.
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// Append every `*.yaml` in `<store>/<dir_rel>` to `slots`, sorted by id.
fn collect(store: &Path, dir_rel: &Path, slots: &mut Vec<Slot>) -> Result<(), String> {
    let dir = store.join(dir_rel);
    let mut found = Vec::new();
    for entry in dir_entries(&dir)? {
        let path = entry.path();
        if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                format!(
                    "{} has a name that is not valid UTF-8, so the id it claims cannot \
                     be read. Rename it to match the entity inside it.",
                    path.display()
                )
            })?
            .to_string();
        found.push(Slot {
            relative: dir_rel.join(format!("{}.yaml", id)),
            id,
        });
    }
    found.sort_by(|a, b| a.id.cmp(&b.id));
    slots.append(&mut found);
    Ok(())
}

/// Every entry of `dir`, treating a missing directory as an empty one.
///
/// Every directory in the layout is optional: a store with no groups has no
/// `groups/`, and one that has never archived anything has no `archive/`.
/// Collecting rather than returning the iterator is what lets the missing case
/// be an empty `Vec` instead of a second return type at every call site.
fn dir_entries(dir: &Path) -> Result<Vec<std::fs::DirEntry>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("could not read {}: {}", dir.display(), e)),
    };
    entries
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("could not read {}: {}", dir.display(), e))
}

/// Read one file into the baseline and hand back its text, or `None` when the
/// file is not there.
pub(super) fn read_into_baseline(
    store: &Path,
    relative: &Path,
    state: &mut StoreState,
) -> Result<Option<String>, String> {
    let path = store.join(relative);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            state.baseline.insert(relative.to_path_buf(), text.clone());
            Ok(Some(text))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read {}: {}", path.display(), e)),
    }
}

// --- Reading an archived record ---

/// Read an archived feature's file and hand back the real record, or `None`
/// when that id is not dormant at all.
///
/// `None` is the answer for an active feature, for one that has already been
/// thawed, and for a database that never loaded — which is what lets every
/// caller thaw unconditionally instead of first asking whether it needs to.
///
/// **A thaw is a read and only a read.** The record stays dormant, so it is
/// still not projected and its bytes are still not in the baseline, and the
/// save that follows leaves the file exactly as it found it. That separation
/// is the whole reason `show-feature`, `plan-position` and `export` may thaw
/// freely: the alternative — adopting the text into the baseline here — makes
/// the record projectable, and a projected record is re-emitted from the model
/// rather than copied, so its file is rewritten to whatever this build's
/// emitter produces. For a file written by an older `format_version`, touched
/// by a human, or moved by the `git mv` criterion 2 promises works, that is a
/// read silently rewriting history — and one whose `completed_at` disagreed
/// with its directory would be *relocated* by an `forgectl export`.
///
/// [`wake_feature`] is the other half, and mutation is what calls it.
pub fn thaw_feature(state: &mut StoreState, id: &str) -> Result<Option<Feature>, String> {
    let Some((relative, text)) = dormant_text(&mut state.dormant.features, &state.root, id)? else {
        return Ok(None);
    };
    let read = schema::read_feature_file(&text).map_err(|d| archive_corruption(&relative, d))?;
    let Some(file) = accept(read, &relative, state) else {
        return Err(illegible_archive("feature", id, &relative));
    };
    if let Some(at) = file.completed_at {
        state.completed.features.insert(id.to_string(), at);
        if file.completion_guessed {
            state.completed.guessed_features.insert(id.to_string());
        }
    }
    let feature = file
        .into_feature(id)
        .map_err(|e| format!("{}: {}", relative.display(), e))?;
    Ok(Some(feature))
}

/// [`thaw_feature`] for a group, on identical terms.
pub fn thaw_group(state: &mut StoreState, id: &str) -> Result<Option<Group>, String> {
    let Some((relative, text)) = dormant_text(&mut state.dormant.groups, &state.root, id)? else {
        return Ok(None);
    };
    let read = schema::read_group_file(&text).map_err(|d| archive_corruption(&relative, d))?;
    let Some(file) = accept(read, &relative, state) else {
        return Err(illegible_archive("group", id, &relative));
    };
    let group = file
        .into_group(id)
        .map_err(|e| format!("{}: {}", relative.display(), e))?;
    Ok(Some(group))
}

/// Give an archived feature back to the save: its file's bytes join the
/// baseline and it stops being dormant, so from here on it is projected like
/// any other record.
///
/// This is what a *mutation* of an archived record needs and what a read of
/// one must not do. Both halves matter and neither is optional. Without the
/// projection the change is written nowhere, silently; without the baseline
/// entry a record that moves out of the archive is written to its new path
/// and never deleted from its old one, which is the same id in two trees at
/// once.
///
/// The bytes adopted are the ones [`thaw_feature`] read, remembered on the
/// dormant record: the caller has always thawed first, and adopting a fresh
/// read instead would put a baseline in the state that no record in memory was
/// ever built from — which is precisely what the conflict check compares
/// against.
pub fn wake_feature(state: &mut StoreState, id: &str) -> Result<(), String> {
    wake(
        &mut state.dormant.features,
        &mut state.baseline,
        &state.root,
        id,
    )
}

/// [`wake_feature`] for a group.
pub fn wake_group(state: &mut StoreState, id: &str) -> Result<(), String> {
    wake(
        &mut state.dormant.groups,
        &mut state.baseline,
        &state.root,
        id,
    )
}

fn wake(
    dormant: &mut BTreeMap<String, DormantFile>,
    baseline: &mut BTreeMap<PathBuf, String>,
    root: &Path,
    id: &str,
) -> Result<(), String> {
    let Some((relative, text)) = dormant_text(dormant, root, id)? else {
        return Ok(());
    };
    dormant.remove(id);
    baseline.insert(relative, text);
    Ok(())
}

/// Every dormant feature id, so a caller that needs all of them — `export`,
/// and `cleanup-worktrees`' search by branch name — can ask for them by name.
pub fn dormant_feature_ids(state: &StoreState) -> Vec<String> {
    state.dormant.features.keys().cloned().collect()
}

/// [`dormant_feature_ids`] for groups. `plan-position` needs the whole of this
/// one: a feature's parent is found by scanning every group's children.
pub fn dormant_group_ids(state: &StoreState) -> Vec<String> {
    state.dormant.groups.keys().cloned().collect()
}

/// The text behind a dormant record, remembered on the record so that a
/// [`wake_feature`] which follows adopts the same bytes rather than re-reading.
///
/// Nothing about the baseline happens here, and that is deliberate: a text in
/// the baseline whose record never made it into the database is a file the
/// next save deletes, because the projection has nothing to put at that path.
/// A thaw that fails must leave the archive exactly as it found it.
fn dormant_text(
    dormant: &mut BTreeMap<String, DormantFile>,
    root: &Path,
    id: &str,
) -> Result<Option<(PathBuf, String)>, String> {
    let Some(record) = dormant.get(id) else {
        return Ok(None);
    };
    if let Some(text) = &record.text {
        return Ok(Some((record.relative.clone(), text.clone())));
    }
    let relative = record.relative.clone();
    let text = read_archived(root, &relative)?;
    if let Some(record) = dormant.get_mut(id) {
        record.text = Some(text.clone());
    }
    Ok(Some((relative, text)))
}

/// One archived file, with the message a missing one deserves: the record is
/// still in git, so it is restored rather than re-created.
fn read_archived(root: &Path, relative: &Path) -> Result<String, String> {
    let path = root.join(relative);
    std::fs::read_to_string(&path).map_err(|e| {
        format!(
            "{} was in the archive when this plan was loaded and cannot be read now: \
             {}. The record is still in git — `git -C {} show HEAD:{}` — so restore it \
             rather than re-creating it under the same id.",
            path.display(),
            e,
            root.display(),
            relative.display()
        )
    })
}

/// The message for an archived file this build cannot make sense of.
///
/// [`accept`] has already said what is wrong with it and poisoned the store
/// against being rewritten; what it cannot do is answer the question the
/// caller asked, and returning a stub in place of the record would answer it
/// with a fabrication.
fn illegible_archive(kind: &str, id: &str, relative: &Path) -> String {
    format!(
        "the archived {} '{}' is in {}, which this forgectl cannot read. Its id and \
         the month it completed in are known from the path, but nothing else about \
         it is — upgrade forgectl to see the record itself.",
        kind,
        id,
        relative.display()
    )
}

/// Fold one version dispatch into the store state, yielding the file to use or
/// `None` for an entity that is to be skipped.
///
/// Three of the four arms load the file. That is criterion 7 taken literally:
/// a file at a newer format version is read by the newest reader this build
/// has, unknown keys ignored, and what it loses is not its contents but the
/// right to be rewritten.
pub(super) fn accept<T>(read: FileRead<T>, relative: &Path, state: &mut StoreState) -> Option<T> {
    match read {
        FileRead::Current(file) => Some(file),
        FileRead::Upgraded(file) => {
            state.upgraded += 1;
            Some(file)
        }
        FileRead::Newer {
            file,
            format_version,
        } => {
            state.poison_with(relative, format_version);
            Some(file)
        }
        FileRead::Unreadable {
            format_version,
            diagnostic,
        } => {
            eprintln!(
                "{} is at plan format version {} and this forgectl cannot make sense \
                 of it, so it is being skipped. Upgrade forgectl to see it.\n{}",
                relative.display(),
                format_version,
                diagnostic
            );
            state.poison_with(relative, format_version);
            None
        }
    }
}

/// The message for a file that will not parse at a version this build writes.
///
/// It refuses the whole load, and that is the point: src/lib.rs exits 1 on a
/// load error precisely so a half-read plan is never handed to a save, because
/// a save writes what it holds and deletes what it does not.
///
/// The parser's own diagnostic goes underneath, verbatim, caret diagram and
/// all. Collapsing it into a one-line summary throws away the line, the column
/// and the offending text — everything a human needs to fix the file.
pub(super) fn corruption(relative: &Path, diagnostic: String) -> String {
    format!(
        "{} is not a readable plan file, and it declares a format version this \
         forgectl writes, so it is damaged rather than merely new. Refusing to load \
         the plan: loading half of it and then saving is how the other half gets \
         deleted.\n{}",
        relative.display(),
        diagnostic
    )
}

/// [`corruption`] for a file the load deliberately left unread.
///
/// The wording has to differ, because the situation does. A damaged *active*
/// file refuses the whole load, since a plan read in half and then saved is a
/// plan half deleted. A damaged *archived* file refuses only the command that
/// asked for that record: the plan itself loaded, the DAG has every answer it
/// needs from the path, and no save will write over a file it never read. Say
/// so, rather than telling a human their plan would not load when it plainly
/// did.
fn archive_corruption(relative: &Path, diagnostic: String) -> String {
    format!(
        "{} is in the archive and will not parse, at a format version this forgectl \
         writes — so it is damaged rather than merely new. Only commands that need \
         this one record are refused; the rest of the plan loaded and is unaffected.\n{}",
        relative.display(),
        diagnostic
    )
}

fn warn_duplicate(kind: &str, id: &str, winner: &Path) {
    eprintln!(
        "{} '{}' exists in both the active set and the archive; {} is the copy that \
         wins, and the next save removes the other one.",
        kind,
        id,
        winner.display()
    );
}

pub(super) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
