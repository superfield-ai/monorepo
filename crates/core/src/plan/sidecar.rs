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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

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
    pub ci_run_id: Option<String>,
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
            ci_run_id: None,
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
            ci_run_id: feature.ci_run_id.clone(),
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
        feature.ci_run_id = self.ci_run_id;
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
fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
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
    })
}

/// Hydrate both sidecars into `db`, and hand back what they held.
///
/// Ordering note for the caller: this must happen before
/// `dag::recompute_status` runs over the features, because the claim lease it
/// restores is the only input that derives `InProgress`.
pub fn hydrate(store: &Path, db: &mut Database) -> Result<Baseline, String> {
    let derived = load_derived(store);
    let local = load_local(store)?;
    let baseline = Baseline {
        derived: derived.clone(),
        local: local.clone(),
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

    let mine = LocalState::from_database(db);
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
enum Unparseable {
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
fn publish<T: Serialize + DeserializeOwned>(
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
        crate::plan::pause_for_tests(&format!(
            "{}-{}",
            crate::plan::PAUSE_INSIDE_SIDECAR,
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

        let staged = super::stage_atomically(path, &text)?;
        if read_raw(path)? == seen {
            super::publish_staged(&staged, path)?;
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
    while !super::stages_in_flight(path).is_empty() {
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
enum Rule {
    /// A map of entities, keyed by id: merged key by key. This is the rule
    /// that matters — it is what lets a process that changed nothing about
    /// feature `x` leave `x`'s record exactly as it found it.
    Entries,
    /// One indivisible value: ours if we changed it, otherwise theirs.
    Whole,
    /// An append-only log: theirs, with whatever we appended re-appended.
    Log,
}

/// `derived.json` is one map of features and nothing else.
///
/// The catch-all is the rule for a field this build has no name for, and
/// [`Rule::Whole`] is the safe answer for one: a value we cannot have changed
/// compares equal to itself and stays as the disk has it.
fn derived_rule(field: &str) -> Rule {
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
fn local_rule(field: &str) -> Rule {
    match field {
        "flows" | "flow_executions" | "vendors" | "remediation_attempts" => Rule::Entries,
        "select_history" => Rule::Log,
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
        };
        if let Some(value) = value {
            merged.insert(field, value);
        }
    }
    Value::Object(merged)
}

/// Every key any of the three objects holds, in one order that does not depend
/// on which of them held it — these files are rewritten after every agent turn
/// and a file that reorders itself every time is a file nobody can diff.
fn union(
    base: &Map<String, Value>,
    mine: &Map<String, Value>,
    theirs: &Map<String, Value>,
) -> Vec<String> {
    let mut keys: Vec<String> = base
        .keys()
        .chain(mine.keys())
        .chain(theirs.keys())
        .cloned()
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// One entity's worth of a decision, applied to every key of a map.
///
/// The rule is the same one the plan files' baseline encodes: *we changed it*
/// means our value, and we changed it exactly when it differs from what we
/// read. Everything else — including a key that has appeared on disk since we
/// loaded, and including a key we never had at all — is theirs. A key we read
/// and no longer have is one we deleted, and it stays deleted: that is a
/// `release-claim` or a feature that went back to its defaults, and undoing it
/// would resurrect a lease.
fn merge_entries(
    base: Option<&Value>,
    mine: Option<&Value>,
    theirs: Option<&Value>,
) -> Option<Value> {
    let (Some(mine_o), Some(theirs_o)) = (object(mine), object(theirs)) else {
        return merge_whole(base, mine, theirs);
    };
    let empty = Map::new();
    let base_o = object(base).unwrap_or(&empty);
    let mut merged = Map::new();
    for key in union(base_o, mine_o, theirs_o) {
        let chosen = if mine_o.get(&key) == base_o.get(&key) {
            theirs_o.get(&key)
        } else {
            mine_o.get(&key)
        };
        if let Some(value) = chosen {
            merged.insert(key, value.clone());
        }
    }
    Some(Value::Object(merged))
}

/// Ours if we changed it, theirs otherwise. Last writer wins on a genuine
/// conflict, which for a single indivisible value is the only answer available.
fn merge_whole(
    base: Option<&Value>,
    mine: Option<&Value>,
    theirs: Option<&Value>,
) -> Option<Value> {
    if mine == base {
        theirs.cloned()
    } else {
        mine.cloned()
    }
}

/// Theirs, with the records we appended appended again.
///
/// `select_history` is written by `record_select`, which pushes onto the end
/// and drains from the front once it is over twenty. So our copy is the one we
/// loaded, minus a prefix, plus a suffix — and the suffix is everything after
/// the last record we read. Splicing that onto their copy keeps both
/// processes' selections, which whole-value last-writer-wins would not: two
/// agents selecting at the same moment is the *expected* case, not a race.
///
/// Length is left to `record_select`, which re-applies its own cap on the next
/// selection. The merge can only ever push it over by the number of records
/// another process added while we held the file.
fn merge_log(base: Option<&Value>, mine: Option<&Value>, theirs: Option<&Value>) -> Option<Value> {
    let (Some(mine_a), Some(theirs_a)) = (array(mine), array(theirs)) else {
        return merge_whole(base, mine, theirs);
    };
    let empty: Vec<Value> = Vec::new();
    let base_a = array(base).unwrap_or(&empty);
    if mine_a == base_a {
        return theirs.cloned();
    }
    let appended: &[Value] = match base_a.last() {
        // We loaded an empty log, so all of ours is new.
        None => mine_a,
        Some(last) => match mine_a.iter().rposition(|record| record == last) {
            Some(at) => &mine_a[at + 1..],
            // The last record we read is not in our log any more, so this was
            // not an append — it was a replacement, and there is no suffix to
            // splice. Ours stands.
            None => return mine.cloned(),
        },
    };
    let mut merged = theirs_a.clone();
    merged.extend(appended.iter().cloned());
    Some(Value::Array(merged))
}

fn object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(|value| value.as_object())
}

fn array(value: Option<&Value>) -> Option<&Vec<Value>> {
    value.and_then(|value| value.as_array())
}

// --- Tests ---

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FeatureKind, FeatureStatus};
    use crate::plan::test_support::scratch_name;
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
        let path = std::env::temp_dir().join(scratch_name(name));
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
            archived_at: None,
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
            ci_run_id: None,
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
            if_condition: None,
            run: Vec::new(),
            needs: Vec::new(),
            runs_on: Vec::new(),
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
                        status: crate::types::StepStatus::Completed,
                        conclusion: crate::types::StepConclusion::Success,
                        started_at: None,
                        finished_at: Some(1_700_000_100),
                        node: None,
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
            docker_args: vec!["--shm-size".to_string(), "1g".to_string()],
            env: vec!["ANTHROPIC_API_KEY".to_string()],
            network: "bridge".to_string(),
            cpus: "2".to_string(),
            memory: "2g".to_string(),
            pids: "512".to_string(),
        };

        db.select_history.push(SelectRecord {
            feature_id: "auth".to_string(),
            branch_sha: "abc123".to_string(),
            timestamp: 1_700_000_300,
        });

        db.remediation_attempts.insert("auth".to_string(), 2);

        write(&path, &db, &mut Baseline::default()).unwrap();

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
        assert_eq!(loaded.sandbox.docker_args, vec!["--shm-size", "1g"]);
        assert_eq!(loaded.sandbox.env, vec!["ANTHROPIC_API_KEY"]);
        // The confinement knobs are as load-bearing as the image: a run that
        // came back with an empty `network` would silently reopen the network.
        assert_eq!(loaded.sandbox.network, "bridge");
        assert_eq!(loaded.sandbox.cpus, "2");
        assert_eq!(loaded.sandbox.memory, "2g");
        assert_eq!(loaded.sandbox.pids, "512");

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
        f.ci_run_id = Some("20260823T141530Z-auth".to_string());
        f.ci_output = Some("test result: FAILED. 1 failed".to_string());
        f.review_verdict = GateVerdict::Advisory;
        f.review_head_sha = Some("dddd444".to_string());
        f.claimed_by = Some("agent-7".to_string());
        f.claimed_at = Some(1_700_000_400);
        db.add_feature(f);

        write(&path, &db, &mut Baseline::default()).unwrap();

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
            got.ci_run_id.as_deref(),
            Some("20260823T141530Z-auth"),
            "the link from a gate verdict to its CI log is cached, not committed"
        );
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

    fn selection(feature_id: &str) -> SelectRecord {
        SelectRecord {
            feature_id: feature_id.to_string(),
            branch_sha: String::new(),
            timestamp: 1_700_000_000,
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
        write(&path, &db, &mut Baseline::default()).expect("the first write lays the file down");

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
        write(&path, &fresh, &mut Baseline::default())
            .expect_err("a save must not overwrite a local.json it could not read");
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
    ///
    /// Both files have to be given something new to say between the two
    /// writes, and that is not scaffolding: a save whose merge comes out
    /// byte-identical to what is already on disk now writes nothing at all, so
    /// a second `write` of an unchanged `derived.json` would leave its inode
    /// alone for an honest reason rather than the one this test is hunting.
    #[test]
    fn both_sidecars_are_written_all_or_nothing() {
        use std::os::unix::fs::MetadataExt;
        let path = store("forgectl-plan-sidecar-atomic");

        let mut db = Database::new();
        db.flows.insert("triage".to_string(), flow("triage"));
        let mut auth = feature("auth");
        auth.branch_sha = Some("aaa".to_string());
        db.features.insert(auth.id.clone(), auth);
        let mut baseline = Baseline::default();
        write(&path, &db, &mut baseline).unwrap();

        let inodes = |path: &Path| {
            (
                std::fs::metadata(derived_path(path)).unwrap().ino(),
                std::fs::metadata(local_path(path)).unwrap().ino(),
            )
        };
        let before = inodes(&path);
        db.flows.insert("release".to_string(), flow("release"));
        db.features.get_mut("auth").unwrap().branch_sha = Some("bbb".to_string());
        write(&path, &db, &mut baseline).unwrap();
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

    /// Two processes, two different collections, one `local.json`.
    ///
    /// The same lost update the derived cache had, in the file where losing an
    /// entry is unrecoverable: `workctl loop` holds a `Database` for minutes
    /// while its own children register flows and record executions into the
    /// file it is holding a snapshot of. A wholesale rewrite from that
    /// snapshot deleted every one of them.
    #[test]
    fn a_flow_another_process_registered_survives_our_save() {
        let path = store("forgectl-plan-sidecar-local-merge");

        let mut seed = Database::new();
        seed.flows.insert("triage".to_string(), flow("triage"));
        write(&path, &seed, &mut Baseline::default()).unwrap();

        // A is the long-lived process; it loads and then holds.
        let mut a = Database::new();
        let mut a_baseline = hydrate(&path, &mut a).expect("A loads the sidecars");

        // B is a child of it: `forgectl flow register release`.
        let mut b = Database::new();
        let mut b_baseline = hydrate(&path, &mut b).expect("B loads the sidecars");
        b.flows.insert("release".to_string(), flow("release"));
        b.remediation_attempts.insert("auth".to_string(), 2);
        write(&path, &b, &mut b_baseline).expect("B's registration saves");

        // A now changes something else entirely.
        a.sandbox.image = "ubuntu:24.04".to_string();
        write(&path, &a, &mut a_baseline).expect("A's unrelated save must not fail");

        let mut back = Database::new();
        hydrate(&path, &mut back).expect("the sidecars must reload");
        assert!(
            back.flows.contains_key("release"),
            "the flow B registered must survive A's save of something unrelated"
        );
        assert!(back.flows.contains_key("triage"), "and so must the old one");
        assert_eq!(
            back.remediation_attempts.get("auth"),
            Some(&2),
            "so must every other collection B touched"
        );
        assert_eq!(
            back.sandbox.image, "ubuntu:24.04",
            "and A's own work must land"
        );

        cleanup(&path);
    }

    /// Two processes each recording a selection keep both records.
    ///
    /// `select_history` is a log, so "ours or theirs" is the wrong question
    /// for it: two agents being handed work at the same moment is the
    /// expected case, and dropping one of the records makes `is_spinning`
    /// under-count exactly when two agents are churning on one feature.
    #[test]
    fn two_processes_selecting_at_once_keep_both_records() {
        let path = store("forgectl-plan-sidecar-select-log");

        let mut seed = Database::new();
        seed.select_history.push(selection("already-picked"));
        write(&path, &seed, &mut Baseline::default()).unwrap();

        let mut a = Database::new();
        let mut a_baseline = hydrate(&path, &mut a).expect("A loads the sidecars");
        let mut b = Database::new();
        let mut b_baseline = hydrate(&path, &mut b).expect("B loads the sidecars");

        b.select_history.push(selection("b-picked"));
        write(&path, &b, &mut b_baseline).unwrap();
        a.select_history.push(selection("a-picked"));
        write(&path, &a, &mut a_baseline).unwrap();

        let mut back = Database::new();
        hydrate(&path, &mut back).expect("the sidecars must reload");
        let picked: Vec<&str> = back
            .select_history
            .iter()
            .map(|record| record.feature_id.as_str())
            .collect();
        assert_eq!(
            picked,
            vec!["already-picked", "b-picked", "a-picked"],
            "both selections must survive, in the order they were recorded"
        );

        cleanup(&path);
    }

    /// The two halves of the merge that are not about somebody else's entry:
    /// what this process removed stays removed, and where both processes
    /// changed the *same* entry the last writer wins.
    ///
    /// Neither is a regression — the wholesale rewrite got both right for free
    /// — and that is exactly why they are pinned here. The unit of the merge
    /// is one *entry*, not one field: two processes that both changed feature
    /// `auth`'s derived record are in genuine conflict and the last one to
    /// write is the one whose record stands, whole. Removal is the case a
    /// merge is most likely to get wrong by unioning the two sides, and it is
    /// the case that matters most: giving up a claim — `release-claim`, or
    /// `merge-feature` releasing on the way through — nulls both claim fields,
    /// and on a feature the claim was the only derived fact about,
    /// `from_database` then drops the whole entry rather than writing a block
    /// of nulls. A merge that resurrected it would hand one feature to two
    /// agents. Last-writer-wins on a contended entry is the documented limit
    /// of what this shape can offer, and the store's write lock does not lift
    /// it: being advisory, it excludes forgectl processes from this window and
    /// leaves everything else — a human's editor, an older `forgectl` — inside
    /// it.
    #[test]
    fn a_removal_survives_the_merge_and_a_contended_entry_is_last_writer_wins() {
        let path = store("forgectl-plan-sidecar-merge-edges");

        let mut seed = Database::new();
        seed.flows.insert("triage".to_string(), flow("triage"));
        seed.add_feature(feature("auth"));
        seed.get_feature_mut("auth").unwrap().claimed_by = Some("agent-a".to_string());
        write(&path, &seed, &mut Baseline::default()).unwrap();

        let mut a = Database::new();
        a.add_feature(feature("auth"));
        let mut a_baseline = hydrate(&path, &mut a).expect("A loads the sidecars");
        let mut b = Database::new();
        b.add_feature(feature("auth"));
        let mut b_baseline = hydrate(&path, &mut b).expect("B loads the sidecars");

        // A drops the flow and releases the claim; B, which did neither,
        // saves first.
        a.flows.remove("triage");
        a.get_feature_mut("auth").unwrap().claimed_by = None;
        b.get_feature_mut("auth").unwrap().ci_checks_green = true;
        write(&path, &b, &mut b_baseline).unwrap();
        write(&path, &a, &mut a_baseline).unwrap();

        let mut back = Database::new();
        back.add_feature(feature("auth"));
        hydrate(&path, &mut back).expect("the sidecars must reload");
        assert!(
            !back.flows.contains_key("triage"),
            "a flow this process removed must not come back out of the merge"
        );
        assert_eq!(
            back.features["auth"].claimed_by, None,
            "and neither must a claim it released"
        );
        assert!(
            !back.features["auth"].ci_checks_green,
            "the entry is the unit: A changed auth's record too, so A's record is what \
             lands and B's CI result on that one feature is lost. That is the \
             last-writer-wins limit, and pinning it here is the point — a merge that \
             tried to be cleverer, field by field, would have to decide whether a false \
             ci_checks_green is a value or an absence, and it cannot"
        );

        cleanup(&path);
    }

    /// Saving twice from one process must not turn our own first write into a
    /// change we then re-apply over everybody else's.
    ///
    /// The baseline a write adopts is *our projection*, not the merged file:
    /// if it adopted the merge, then every entry another process owns would
    /// read as one of ours on the next save and we would write our stale
    /// snapshot of it back — the original bug, one save later. `run_flow_auto`
    /// saves after every step, so "twice from one process" is the norm.
    #[test]
    fn a_second_save_from_one_process_still_leaves_other_entries_alone() {
        let path = store("forgectl-plan-sidecar-second-save");

        let mut seed = Database::new();
        seed.add_feature(feature("auth"));
        write(&path, &seed, &mut Baseline::default()).unwrap();

        let mut a = Database::new();
        a.add_feature(feature("auth"));
        a.add_feature(feature("storage"));
        let mut a_baseline = hydrate(&path, &mut a).expect("A loads the sidecars");

        a.get_feature_mut("storage").unwrap().branch_sha = Some("first".to_string());
        write(&path, &a, &mut a_baseline).unwrap();

        // Somebody else claims auth in between A's two saves.
        let mut b = Database::new();
        b.add_feature(feature("auth"));
        let mut b_baseline = hydrate(&path, &mut b).expect("B loads the sidecars");
        b.get_feature_mut("auth").unwrap().claimed_by = Some("agent-b".to_string());
        write(&path, &b, &mut b_baseline).unwrap();

        a.get_feature_mut("storage").unwrap().branch_sha = Some("second".to_string());
        write(&path, &a, &mut a_baseline).unwrap();

        let mut back = Database::new();
        back.add_feature(feature("auth"));
        back.add_feature(feature("storage"));
        hydrate(&path, &mut back).expect("the sidecars must reload");
        assert_eq!(
            back.features["auth"].claimed_by.as_deref(),
            Some("agent-b"),
            "A's second save must still leave an entry it never touched alone"
        );
        assert_eq!(
            back.features["storage"].branch_sha.as_deref(),
            Some("second")
        );

        cleanup(&path);
    }
}
