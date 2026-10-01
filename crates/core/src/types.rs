use serde::{Deserialize, Serialize};

use crate::model::{
    ChecklistItemState, ChecklistOrdering, FeatureKind, FeatureStatus, GateVerdict,
};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Feature {
    pub id: String,
    pub problem: String,
    pub branch_name: String,
    pub status: FeatureStatus,
    /// The completion timestamp this record is filed under in the archive, or
    /// `None` while it is still part of the active set.
    ///
    /// This is *where the record lives*, not *when it finished*: a feature
    /// that has just been merged is done and still has `None` here, because
    /// nothing has filed it yet. The save resolves a date for it, writes it
    /// under `archive/<YYYY>/<MM>/`, and the next load reads this back out of
    /// the path it found the file at.
    ///
    /// It is on the model — rather than being left implicit in the path, which
    /// is where it used to live — for two reasons. A date the record carries
    /// is a date the save can pin, so an archived file cannot migrate between
    /// months when a fallback source changes its mind; and `export` now emits
    /// it, so restoring a backup into a fresh store files everything under the
    /// month it actually shipped in instead of collapsing the whole archive
    /// onto one fabricated date.
    ///
    /// `#[serde(default)]` for the same reason as the claim fields below: an
    /// export taken before this key existed must still import.
    #[serde(default)]
    pub archived_at: Option<u64>,
    pub acceptance_criteria: Vec<String>,
    /// The structured, stateful counterpart of `acceptance_criteria`: named
    /// groups of individually completable obligations, each with its own
    /// pending/completed state, completion actor and timestamp, and optional
    /// evidence.
    ///
    /// `#[serde(default)]` so a JSON export taken before this field existed
    /// still imports — the same reasoning `claimed_by` above uses. An empty
    /// vector here does not mean "no acceptance criteria": call
    /// [`Self::effective_checklist`] to read a feature's checklist for
    /// display, which synthesizes the legacy default group from
    /// `acceptance_criteria` on demand while this field is empty, without
    /// storing it — so this field itself only ever holds a checklist a
    /// caller has actually created, or the legacy group once a checklist
    /// command has actually acted on it (see
    /// `Self::require_checklist_group_mut`).
    ///
    /// Read by nothing that decides merge-readiness. `dag::check_merge_ready`
    /// looks at `acceptance_criteria` (is any text on file at all) and at the
    /// git/CI/review facts below; it does not and must not look at whether
    /// any checklist item here is completed. See `defeat_checklist_completion_does_not_grant_merge_readiness`.
    #[serde(default)]
    pub checklist: Vec<ChecklistGroup>,
    pub test_plan: Vec<String>,
    pub agent_handoff: String,

    pub dependencies: Vec<String>,
    pub parallel_safe: bool,
    pub parallel_group: Option<String>,
    pub kind: FeatureKind,
    pub risk: u8,
    /// Explicit scheduling rank among eligible work: lower first, default 0,
    /// ties broken by the legacy plan order and then by feature id. See
    /// [`crate::rank`] for the comparator and what it does and does not
    /// decide — in particular, a rank never bypasses an unsatisfied
    /// dependency or a group gate, and `risk` stays risk.
    ///
    /// `#[serde(default)]` so a JSON export taken before this key existed
    /// still imports at rank 0, the same reason `claimed_by` below gives.
    #[serde(default)]
    pub priority_rank: i64,
    /// Milestone barriers this feature waits on, by id. Readiness requires
    /// every one to be complete, exactly as it requires every `dependencies`
    /// entry to be done. See [`crate::barrier`]: a barrier is a frozen set of
    /// feature ids, never a group, so editing groups cannot change this gate.
    #[serde(default)]
    pub barriers: Vec<String>,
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
    /// gratuitously) is deliberate: it is what lets `forgectl import` accept a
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
    /// The id of the CI log run this verdict came out of, once one has been
    /// written.
    ///
    /// This is the only link from a gate verdict back to the log that explains
    /// it, and retention is what needs it: a day partition may not be deleted
    /// while a feature that is still in the active set points at a run inside
    /// it. The id carries its own date — `<YYYYMMDD>T<HHMMSS>Z-<feature-id>` —
    /// so the partition follows from the id by arithmetic, with no second
    /// timestamp field to keep in step and no directory to scan.
    ///
    /// Derived, like the rest of the CI block: written by `run_ci` from what
    /// this node just did, never by hand, and never committed to a plan file.
    ///
    /// The consequence of living in the node-local cache rather than in the
    /// plan is worth stating, because it is a *retention* consequence. A cache
    /// that is lost — or a process that wrote the log and died before its save
    /// — leaves a partition holding a verdict's evidence with nothing naming
    /// it, and retention becomes less conservative rather than more: it will
    /// eventually take that day. What still holds is the horizon itself,
    /// nothing inside `logs.retention_days` is ever a candidate, and the same
    /// lost cache also loses `ci_checks_green`, `ci_head_sha` and `ci_output`,
    /// so the run has to happen again anyway and will write a new log.
    #[serde(default)]
    pub ci_run_id: Option<String>,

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
    /// The completion timestamp this group is filed under in the archive, or
    /// `None` while it is still part of the active set. See
    /// [`Feature::archived_at`], which this is the group-shaped copy of.
    ///
    /// A group is never archived by anyone's decision: it follows its features
    /// in when every one of them is done, and comes back out the moment one is
    /// not. So this is read from the path at load and cleared by whatever
    /// makes the group incomplete again.
    #[serde(default)]
    pub archived_at: Option<u64>,
    pub children: Vec<GroupChild>,
    pub depends_on: Vec<String>,
    pub completion: CompletionRule,
    pub parallelizable: bool,
    pub serialization_reason: Option<String>,
    pub parallel_groups: Vec<ParallelGroup>,
    pub scout_feature_id: Option<String>,
    /// Path globs this group owns, relative to the code repo root. Empty means
    /// the group declares no ownership, which is how every group began. See
    /// [`crate::ownership`] for the dialect.
    #[serde(default)]
    pub paths: Vec<String>,
}

impl Feature {
    /// The record an archived feature is represented by until somebody asks
    /// for its contents.
    ///
    /// A load reads the *names* of the files under `archive/<YYYY>/<MM>/` and
    /// stops there, so what it knows about a finished feature is its id and
    /// the month it is filed under — and that is enough for every question the
    /// selection algorithms ask, because all of them ask only whether a
    /// dependency is done. Reading the body is deferred to the commands that
    /// genuinely need it (`show-feature`, `export`, `plan-position`,
    /// `reopen`), which is what keeps the cost of a plan proportional to the
    /// work still open in it.
    ///
    /// `at` is the first second of the month named by the path rather than the
    /// real completion instant, because the path carries a month and nothing
    /// finer. That is only ever used to *bucket* the record by month and to
    /// decide that it is archived at all; the true timestamp comes back with
    /// the body when the record is thawed, and until then nothing may write
    /// this value back to disk.
    ///
    /// The status is `Merged` for a stub that may in truth be `Wontfix`. Both
    /// are `is_done()`, which is the only property anything asks of a stub,
    /// and the real outcome arrives with the body. This is why a stub must
    /// never be projected onto a file: it would record the wrong outcome.
    ///
    /// Written out rather than derived from a `Default` impl on purpose. A
    /// `Feature::default()` in scope is an invitation to build a half-populated
    /// feature at a call site that has no business making one, and the fields
    /// this leaves empty are empty because nobody has read them yet — not
    /// because they are empty on disk.
    pub fn archived_stub(id: &str, at: u64) -> Self {
        Feature {
            id: id.to_string(),
            problem: String::new(),
            branch_name: String::new(),
            status: FeatureStatus::Merged,
            archived_at: Some(at),
            acceptance_criteria: Vec::new(),
            checklist: Vec::new(),
            test_plan: Vec::new(),
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            parallel_safe: false,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 0,
            priority_rank: 0,
            barriers: Vec::new(),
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

    /// The checklist this feature should be read as holding: `checklist`
    /// verbatim once anything has been added to it, or the synthesized
    /// legacy group built from `acceptance_criteria` while it has not. See
    /// [`checklist_with_legacy_migration`].
    pub fn effective_checklist(&self) -> Vec<ChecklistGroup> {
        checklist_with_legacy_migration(self.checklist.clone(), &self.acceptance_criteria)
    }

    pub fn checklist_group(&self, group_id: &str) -> Option<&ChecklistGroup> {
        self.checklist.iter().find(|g| g.id == group_id)
    }

    fn checklist_group_mut(&mut self, group_id: &str) -> Option<&mut ChecklistGroup> {
        self.checklist.iter_mut().find(|g| g.id == group_id)
    }

    fn known_checklist_groups(&self) -> Vec<String> {
        self.checklist.iter().map(|g| g.id.clone()).collect()
    }

    /// Look up a group to mutate, materializing the synthesized legacy
    /// default group into `self.checklist` first if `group_id` names it and
    /// it is not there yet.
    ///
    /// This is the one place the legacy migration is ever written to
    /// `self.checklist` rather than merely computed on demand by
    /// [`Self::effective_checklist`] — and it fires only when a caller is
    /// about to successfully act on that exact group, e.g.
    /// `complete-checklist-item <id> legacy-acceptance-criteria legacy-1`.
    /// A refusal for an unrelated or misspelled group id never reaches this
    /// branch, so a failed command never leaves a materialized group sitting
    /// in memory for an unrelated later save to pick up — see
    /// `crate::plan::schema::FeatureFileV1::into_feature`'s doc comment for
    /// why an *unconditional* materialize-on-load was rejected.
    fn require_checklist_group_mut(
        &mut self,
        group_id: &str,
    ) -> Result<&mut ChecklistGroup, ChecklistError> {
        if group_id == LEGACY_CHECKLIST_GROUP_ID
            && !self.checklist.iter().any(|g| g.id == group_id)
            && !self.acceptance_criteria.is_empty()
        {
            self.checklist
                .push(legacy_checklist_group(&self.acceptance_criteria));
        }
        let known = self.known_checklist_groups();
        self.checklist_group_mut(group_id)
            .ok_or(ChecklistError::GroupNotFound {
                group: group_id.to_string(),
                known,
            })
    }

    /// Create a new checklist group. Refused if `group_id` is already taken
    /// on this feature.
    pub fn add_checklist_group(
        &mut self,
        group_id: impl Into<String>,
        title: impl Into<String>,
        ordering: ChecklistOrdering,
    ) -> Result<(), ChecklistError> {
        let group_id = group_id.into();
        if self.checklist.iter().any(|g| g.id == group_id) {
            return Err(ChecklistError::DuplicateGroup { group: group_id });
        }
        self.checklist
            .push(ChecklistGroup::new(group_id, title, ordering));
        Ok(())
    }

    pub fn add_checklist_item(
        &mut self,
        group_id: &str,
        item_id: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<(), ChecklistError> {
        self.require_checklist_group_mut(group_id)?
            .add_item(item_id, text)
    }

    pub fn complete_checklist_item(
        &mut self,
        group_id: &str,
        item_id: &str,
        actor: &str,
        now: u64,
        evidence: Option<String>,
    ) -> Result<(), ChecklistError> {
        self.require_checklist_group_mut(group_id)?
            .complete_item(item_id, actor, now, evidence)
    }

    pub fn reopen_checklist_item(
        &mut self,
        group_id: &str,
        item_id: &str,
    ) -> Result<(), ChecklistError> {
        self.require_checklist_group_mut(group_id)?
            .reopen_item(item_id)
    }

    pub fn set_checklist_item_evidence(
        &mut self,
        group_id: &str,
        item_id: &str,
        evidence: Option<String>,
    ) -> Result<(), ChecklistError> {
        self.require_checklist_group_mut(group_id)?
            .set_item_evidence(item_id, evidence)
    }
}

impl Group {
    /// The record an archived group is represented by until somebody asks for
    /// its contents. See [`Feature::archived_stub`] for why a stub exists at
    /// all and what `at` means.
    ///
    /// `children` is empty, which makes `dag::group_complete` vacuously true
    /// of it — and that is the answer that keeps an active group depending on
    /// a finished phase unblocked. A group is only ever archived once every
    /// feature beneath it is, so an archived group holds no open work for an
    /// empty child list to hide.
    ///
    /// `name` is the id rather than the empty string. Nothing should print an
    /// unread group's name — the commands that describe a group read its file
    /// first, and the listings skip it — but if one ever does, an id names the
    /// group it came from and a blank does not.
    pub fn archived_stub(id: &str, at: u64) -> Self {
        Group {
            id: id.to_string(),
            name: id.to_string(),
            goal: String::new(),
            archived_at: Some(at),
            children: Vec::new(),
            depends_on: Vec::new(),
            completion: CompletionRule::AllChildrenDone,
            parallelizable: true,
            serialization_reason: None,
            parallel_groups: Vec::new(),
            scout_feature_id: None,
            paths: Vec::new(),
        }
    }
}

// --- Checklists ---
//
// A feature's `acceptance_criteria` is prose: a list of strings nothing can
// mark done. `checklist` is its stateful replacement — one or more named
// `ChecklistGroup`s, each holding `ChecklistItem`s with their own
// pending/completed state, completion actor and timestamp, and optional
// evidence. See `crate::plan::schema::ChecklistGroupFile` for the on-disk
// shape and `checklist_with_legacy_migration` for how an old plan's prose
// criteria become one.
//
// The one rule every mutation here upholds, and the one
// `defeat_checklist_completion_does_not_grant_merge_readiness` exists to
// catch a regression of: nothing in this module is consulted by
// `dag::check_merge_ready` or `dag::recompute_status`. A checklist records an
// agent's or operator's own account of what it has done; merge-readiness
// stays exactly what it always was — CI, review, branch and merge facts read
// back from git and CI, never a claim recorded here.

/// Reasons a checklist mutation is refused, each carrying enough of the
/// group/item shape to print an actionable diagnostic without a second
/// lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChecklistError {
    /// No group with this id on the feature.
    GroupNotFound { group: String, known: Vec<String> },
    /// A group with this id already exists on the feature.
    DuplicateGroup { group: String },
    /// No item with this id in the named group.
    ItemNotFound {
        group: String,
        item: String,
        known: Vec<String>,
    },
    /// An item with this id already exists in the named group.
    DuplicateItem { group: String, item: String },
    /// The item is already completed; completing it again is refused rather
    /// than treated as a no-op, so a caller who thinks they are completing
    /// something for the first time is told otherwise.
    AlreadyComplete { group: String, item: String },
    /// The item is not completed, so there is nothing for `reopen` to undo.
    AlreadyPending { group: String, item: String },
    /// The group is `Ordered` and an earlier item is still pending.
    OutOfOrder {
        group: String,
        item: String,
        next_required: String,
    },
}

impl std::fmt::Display for ChecklistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChecklistError::GroupNotFound { group, known } => write!(
                f,
                "no checklist group '{}' (known groups: {})",
                group,
                known_list(known)
            ),
            ChecklistError::DuplicateGroup { group } => {
                write!(f, "checklist group '{}' already exists", group)
            }
            ChecklistError::ItemNotFound { group, item, known } => write!(
                f,
                "checklist group '{}' has no item '{}' (known items: {})",
                group,
                item,
                known_list(known)
            ),
            ChecklistError::DuplicateItem { group, item } => write!(
                f,
                "checklist group '{}' already has an item '{}'",
                group, item
            ),
            ChecklistError::AlreadyComplete { group, item } => write!(
                f,
                "checklist item '{}' in group '{}' is already complete",
                item, group
            ),
            ChecklistError::AlreadyPending { group, item } => write!(
                f,
                "checklist item '{}' in group '{}' is not complete, so there is nothing to reopen",
                item, group
            ),
            ChecklistError::OutOfOrder {
                group,
                item,
                next_required,
            } => write!(
                f,
                "checklist group '{}' is ordered: '{}' cannot be completed before '{}', \
                 which is still pending",
                group, item, next_required
            ),
        }
    }
}

fn known_list(known: &[String]) -> String {
    if known.is_empty() {
        "none".to_string()
    } else {
        known.join(", ")
    }
}

/// One obligation inside a [`ChecklistGroup`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChecklistItem {
    pub id: String,
    pub text: String,
    pub state: ChecklistItemState,
    /// Who completed this item — the same caller id `claim`/`release-claim`
    /// record — or `None` while pending.
    pub completed_by: Option<String>,
    /// Unix seconds at completion, or `None` while pending.
    pub completed_at: Option<u64>,
    /// A reference to what proves this item done — a PR url, a test name, a
    /// log path, free text. Optional, and independent of completion: it may
    /// be attached before, at, or after the item is marked complete, and
    /// `reopen` does not clear it, since it is a record of what was pointed
    /// to and not a claim that lives or dies with the item's state.
    pub evidence: Option<String>,
}

impl ChecklistItem {
    pub fn new(id: impl Into<String>, text: impl Into<String>) -> Self {
        ChecklistItem {
            id: id.into(),
            text: text.into(),
            state: ChecklistItemState::Pending,
            completed_by: None,
            completed_at: None,
            evidence: None,
        }
    }

    pub fn is_complete(&self) -> bool {
        self.state.is_complete()
    }
}

/// A named, stateful set of checklist items belonging to a feature.
///
/// `ordering` decides how its items may be completed: see
/// [`ChecklistOrdering`]. A group's own completion — [`Self::is_complete`] —
/// is derived from its items and is never itself a stored flag, the same
/// reason `Group::completion` in `crate::types` is a rule over children
/// rather than a settable bit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChecklistGroup {
    pub id: String,
    pub title: String,
    pub ordering: ChecklistOrdering,
    pub items: Vec<ChecklistItem>,
}

impl ChecklistGroup {
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        ordering: ChecklistOrdering,
    ) -> Self {
        ChecklistGroup {
            id: id.into(),
            title: title.into(),
            ordering,
            items: Vec::new(),
        }
    }

    fn known_items(&self) -> Vec<String> {
        self.items.iter().map(|item| item.id.clone()).collect()
    }

    pub fn find_item(&self, item_id: &str) -> Option<&ChecklistItem> {
        self.items.iter().find(|item| item.id == item_id)
    }

    fn find_item_index(&self, item_id: &str) -> Result<usize, ChecklistError> {
        self.items
            .iter()
            .position(|item| item.id == item_id)
            .ok_or_else(|| ChecklistError::ItemNotFound {
                group: self.id.clone(),
                item: item_id.to_string(),
                known: self.known_items(),
            })
    }

    /// Append a new, pending item. Refused if `item_id` is already taken in
    /// this group.
    pub fn add_item(
        &mut self,
        item_id: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<(), ChecklistError> {
        let item_id = item_id.into();
        if self.items.iter().any(|item| item.id == item_id) {
            return Err(ChecklistError::DuplicateItem {
                group: self.id.clone(),
                item: item_id,
            });
        }
        self.items.push(ChecklistItem::new(item_id, text));
        Ok(())
    }

    /// Completed items over total items.
    pub fn progress(&self) -> (usize, usize) {
        let done = self.items.iter().filter(|item| item.is_complete()).count();
        (done, self.items.len())
    }

    /// A group is complete only when it holds at least one item and every
    /// item is complete — an empty group is never "done" on its own, the same
    /// way `dag::group_completion` never archives a `Group` with nothing
    /// beneath it (`crate::plan::schema::group_completion`'s doc comment
    /// explains why for that sibling case).
    pub fn is_complete(&self) -> bool {
        !self.items.is_empty() && self.items.iter().all(ChecklistItem::is_complete)
    }

    /// The item that would be completed next: for an `Ordered` group this is
    /// the *only* item `complete_item` will currently accept; for
    /// `Unordered` it is simply the first pending item by list position, for
    /// display purposes only — any other pending item may be completed
    /// instead.
    pub fn next_actionable(&self) -> Option<&ChecklistItem> {
        self.items.iter().find(|item| !item.is_complete())
    }

    /// Mark `item_id` complete, recording `actor`, `now` and optional
    /// `evidence`.
    ///
    /// `Ordered` groups refuse unless every item before `item_id` in list
    /// order is already complete — [`ChecklistError::OutOfOrder`] names the
    /// earliest one still pending. `Unordered` groups accept any pending
    /// item.
    pub fn complete_item(
        &mut self,
        item_id: &str,
        actor: &str,
        now: u64,
        evidence: Option<String>,
    ) -> Result<(), ChecklistError> {
        let idx = self.find_item_index(item_id)?;
        if self.items[idx].is_complete() {
            return Err(ChecklistError::AlreadyComplete {
                group: self.id.clone(),
                item: item_id.to_string(),
            });
        }
        if self.ordering == ChecklistOrdering::Ordered {
            if let Some(blocker) = self.items[..idx].iter().find(|item| !item.is_complete()) {
                return Err(ChecklistError::OutOfOrder {
                    group: self.id.clone(),
                    item: item_id.to_string(),
                    next_required: blocker.id.clone(),
                });
            }
        }
        let item = &mut self.items[idx];
        item.state = ChecklistItemState::Completed;
        item.completed_by = Some(actor.to_string());
        item.completed_at = Some(now);
        if let Some(evidence) = evidence {
            item.evidence = Some(evidence);
        }
        Ok(())
    }

    /// Move `item_id` back to pending, clearing who completed it and when.
    ///
    /// In an `Ordered` group this cascades forward: every later item that is
    /// also complete is reopened too, because it could only have been
    /// completed *because* `item_id` was — leaving it marked complete while
    /// the item before it goes back to pending would let the group show an
    /// order that never actually happened. `Unordered` groups reopen only the
    /// one item named.
    ///
    /// Evidence is left untouched either way: it is a reference to what was
    /// looked at, not a claim that lives or dies with completion — see
    /// [`ChecklistItem::evidence`].
    pub fn reopen_item(&mut self, item_id: &str) -> Result<(), ChecklistError> {
        let idx = self.find_item_index(item_id)?;
        if !self.items[idx].is_complete() {
            return Err(ChecklistError::AlreadyPending {
                group: self.id.clone(),
                item: item_id.to_string(),
            });
        }
        let end = if self.ordering == ChecklistOrdering::Ordered {
            self.items.len()
        } else {
            idx + 1
        };
        for item in &mut self.items[idx..end] {
            if item.is_complete() {
                item.state = ChecklistItemState::Pending;
                item.completed_by = None;
                item.completed_at = None;
            }
        }
        Ok(())
    }

    /// Set or clear an item's evidence without touching its state.
    pub fn set_item_evidence(
        &mut self,
        item_id: &str,
        evidence: Option<String>,
    ) -> Result<(), ChecklistError> {
        let idx = self.find_item_index(item_id)?;
        self.items[idx].evidence = evidence;
        Ok(())
    }
}

/// The id every plan predating the checklist model gets its synthesized
/// default group under. Fixed and well-known — rather than derived from the
/// feature id — so a second load of the same unmigrated plan produces byte-
/// identical output and `emit`'s read-back check stays meaningful.
pub const LEGACY_CHECKLIST_GROUP_ID: &str = "legacy-acceptance-criteria";

/// Build the default, backward-compatible checklist group for a feature's
/// existing `acceptance_criteria` prose: one `Unordered` group, one pending
/// item per criterion, in the same order, with the criterion's full text
/// preserved verbatim as the item's `text`.
pub fn legacy_checklist_group(criteria: &[String]) -> ChecklistGroup {
    ChecklistGroup {
        id: LEGACY_CHECKLIST_GROUP_ID.to_string(),
        title: "Acceptance Criteria (legacy)".to_string(),
        ordering: ChecklistOrdering::Unordered,
        items: criteria
            .iter()
            .enumerate()
            .map(|(i, text)| ChecklistItem::new(format!("legacy-{}", i + 1), text.clone()))
            .collect(),
    }
}

/// The checklist a feature should read once its legacy `acceptance_criteria`
/// are accounted for.
///
/// Idempotent and side-effect-free: `checklist` is returned unchanged
/// whenever it already holds any group of its own, or `criteria` is empty —
/// so it is safe to call on every plan-file load
/// (`crate::plan::schema::FeatureFileV1::into_feature`) and every command
/// that rewrites `acceptance_criteria` while it might still be empty
/// (`add-feature`, `set-criteria`), and it never overwrites a checklist a
/// caller has actually started using. This is criterion 4's "migrate
/// losslessly into one backward-compatible default unordered checklist
/// group": legacy text is never dropped and never silently reinterpreted —
/// every criterion becomes one pending item, verbatim, and nothing is marked
/// done that nobody said was done.
pub fn checklist_with_legacy_migration(
    checklist: Vec<ChecklistGroup>,
    criteria: &[String],
) -> Vec<ChecklistGroup> {
    if !checklist.is_empty() || criteria.is_empty() {
        return checklist;
    }
    vec![legacy_checklist_group(criteria)]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectRecord {
    pub feature_id: String,
    pub branch_sha: String,
    pub timestamp: u64,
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
/// Two kinds and not the three `docs/technical/statemachine-dsl-unification.md`
/// names: `flow:` (a step that nest-runs another flow) is not implemented
/// here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepKind {
    #[serde(rename = "prompt")]
    Prompt,
    #[serde(rename = "run")]
    Run,
}

impl std::fmt::Display for StepKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            StepKind::Prompt => "prompt",
            StepKind::Run => "run",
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
    pub cache: Vec<crate::cache::CacheMount>,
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
        if self.run.is_empty() {
            StepKind::Prompt
        } else {
            StepKind::Run
        }
    }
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
    #[serde(rename = "halted")]
    Halted { reason: HaltReason },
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
    /// Events permitted to start this flow. Empty retains the pre-trigger
    /// manual-start behaviour.
    #[serde(default)]
    pub triggers: Vec<FlowTrigger>,
    /// Last observed branch SHA for `on: push`, so receiving the same ref
    /// again is not mistaken for a new push.
    #[serde(default)]
    pub last_push_sha: Option<String>,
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

/// The deliberately small observable subset of GitHub Actions' `on:` events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlowTrigger {
    Push,
    PullRequest,
    WorkflowDispatch,
}

impl RegisteredFlow {
    /// Whether the live version is a **scheduled** flow — any step declares
    /// `needs:` (`docs/technical/statemachine-dsl-unification.md` §3). Same
    /// rule as [`forge_flow::Flow::is_scheduled`]/[`FlowStep::is_scheduled`];
    /// `forge_flow::parse_flow_yaml` has already refused a flow where this is
    /// true and some step also routes, so this and "has a `branches:`/
    /// `default:` step" are mutually exclusive by the time a flow reaches the
    /// database at all.
    ///
    /// [`Database::flow_start_with_options`](crate::Database::flow_start_with_options)
    /// reads this to dispatch a scheduled flow through the DAG scheduler:
    /// `current_step` is set to the first ready step (using
    /// [`crate::dag::ready_among`]), and each `flow_advance` walks to the
    /// next ready step in the DAG after recording the current one's result.
    pub fn is_scheduled(&self) -> bool {
        self.steps.iter().any(|s| s.is_scheduled())
    }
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

/// How agents are confined while they work — and, since `ci-runs-unconfined`,
/// the same struct a CI command is confined by (`run_ci` and `forgectl ci-exec`
/// each build one from resolved configuration; see
/// `forge_sandbox::docker_argv`).
///
/// A working directory says where an agent *starts*; it has a shell and can
/// write anywhere it has permission to. Confinement has to come from the OS, so
/// the vendor runs inside a container.
///
/// Docker is the only mechanism, deliberately: one mechanism that is actually
/// exercised, by both callers, beats several that are not. See
/// `docs/technical/universal-isolation.md`, "one policy, one implementation."
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SandboxConfig {
    /// Image the confined process runs in. It must contain whatever the
    /// command needs — an agent image needs the agent CLI, a CI image needs
    /// the project's toolchain — since a host-installed binary will not run
    /// inside a stock image. Empty means no sandbox is configured. A value
    /// prefixed `dockerfile:<path>` names a Dockerfile for
    /// `forge_sandbox::docker_argv` to build rather than an image reference
    /// to pull; see `forge_sandbox::resolve_image`.
    pub image: String,
    /// Extra flags for `docker run`, inserted before the image. An escape
    /// hatch for anything the fields below do not cover; a flag named here
    /// suppresses the default this crate would otherwise supply for it.
    pub docker_args: Vec<String>,
    /// Environment variable **names** forwarded from the host into the
    /// container — how an agent receives its credentials.
    ///
    /// Names only, never values: `docker run -e NAME` passes the host's value
    /// at run time, so the secret is read from the caller's environment and
    /// never written into the database.
    #[serde(default)]
    pub env: Vec<String>,
    /// Docker network mode for the container. Empty means the harness's
    /// default, which is `none`.
    ///
    /// A sandboxed agent is an untrusted process holding whatever credentials
    /// were forwarded to it, so egress is something to be asked for rather
    /// than something to be left at Docker's default. An older `local.json`
    /// with no value here therefore comes back deny-by-default rather than
    /// keeping the open network it used to have.
    #[serde(default)]
    pub network: String,
    /// `docker run --cpus` value. Empty means the harness's default; the
    /// literal `unlimited` emits no flag at all.
    #[serde(default)]
    pub cpus: String,
    /// `docker run --memory` value, also applied as `--memory-swap` so the
    /// limit is not something the container can swap past. Empty means the
    /// harness's default; `unlimited` emits no flag.
    #[serde(default)]
    pub memory: String,
    /// `docker run --pids-limit` value. Empty means the harness's default;
    /// `unlimited` emits no flag.
    #[serde(default)]
    pub pids: String,
    /// Grants the confined container the underlying kernel privilege a
    /// nested container engine needs to run containers of its own — its own
    /// isolated, ephemeral namespace/cgroup capability. Serde default
    /// `false`, so an existing `local.json`/`.forgectl.yaml` with no opinion
    /// here keeps today's guarantee that nothing inside a confined container
    /// can start a container of its own (`sandbox-docker-in-docker`).
    ///
    /// Never grants, mounts, or proxies the host's `/var/run/docker.sock`,
    /// and never makes the host daemon reachable from inside the container —
    /// that guarantee holds identically whether this is `false` or `true`,
    /// because it comes entirely from what `forge_sandbox` never wires up,
    /// not from this flag. See `forge_sandbox::docker_argv`'s module doc for
    /// exactly what setting this relaxes.
    ///
    /// A generic capability grant only — privileged mode / the raw
    /// namespace-cgroup capability a nested engine needs, full stop. It does
    /// not choose, install, or manage a container engine for the caller.
    /// `forge_workflow::run_ci`'s own trusted test-suite container is the
    /// one caller that also concretely bootstraps and manages an inner
    /// `dockerd` on top of this grant (`ci/docker-entrypoint.sh`), because
    /// the operator has chosen Docker as this project's own CI isolation
    /// tool — that bootstrap lives entirely in that image's own entrypoint,
    /// not in `forge_sandbox`. Every other caller that can set this —
    /// `forge_ci`'s per-repo `ci-exec`/`ci-worker` steps (requested via the
    /// `nested_containers` capability and operator-granted the same way
    /// `network` is, see `forge_flowd::capability`) and `workctl
    /// sandbox set --nested-containers` for the agent execution sandbox —
    /// runs an arbitrary, user-supplied image: `forge_sandbox` never assumes
    /// Docker specifically for those two paths, and the image is entirely
    /// responsible for including or self-bootstrapping whichever container
    /// tool it wants (Docker, Podman, or anything else) and for
    /// running/managing that tool's own daemon or engine itself, inside its
    /// own entrypoint.
    #[serde(default)]
    pub nested_containers: bool,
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

#[cfg(test)]
mod tests {
    include!("types_tests/checklist.rs");
}
