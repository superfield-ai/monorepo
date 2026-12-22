//! The on-disk shape of a plan file, and the conversions between it and
//! `forge_core::types`.
//!
//! These types are deliberately *not* the model types. A plan file holds what
//! a human authored and nothing else: the authored `Feature` fields, every
//! `Group` field but `archived_at`, and the `format_version` that says how to read
//! them. Everything derived — `status`, `branch_sha`, `merge_commit`,
//! `draft`, `mergeable`, `branch_behind`, the claims, all five `ci_*` and both
//! `review_*` — is absent by construction, which is what makes a sync
//! mechanically incapable of rewriting a file a human is editing. There is no
//! flag to forget and no command arm to audit: the field is not in the struct.
//!
//! The one exception, and it is the decision the whole archive rests on: a
//! file under `archive/<YYYY>/<MM>/` carries `outcome` and `completed_at`, plus
//! `completion_guessed` when [`Dates::resolve`] could not establish a merged
//! feature's instant. Merged-ness, wontfix-ness, completion time and its
//! provenance must survive losing every cache and every git object, because
//! three `SCHEMA_VERSION` wipes have already erased the terminal facts once
//! each. The optional keys are omitted from active files, so an archive move
//! stays a move — `plan-archive-completed` asks for "content byte-identical"
//! across it apart from the archive facts.
//!
//! ## Version dispatch
//!
//! Every entity file declares `format_version`. [`read_feature_file`] and
//! [`read_group_file`] turn that number into one of four outcomes, and the
//! asymmetry between them is the point of criterion 7:
//!
//! - `== PLAN_FORMAT_VERSION` — read with the current reader.
//! - `< PLAN_FORMAT_VERSION`, or the key absent — read with the
//!   [`FeatureFileV0`] ancestor,
//!   whose every key is optional, and upgrade forward. v0 exists from day one
//!   so that the upgrade path has a rung that is actually exercised rather
//!   than an imaginary future one.
//! - `> PLAN_FORMAT_VERSION` — read with the current reader *anyway*: unknown
//!   keys are ignored, missing keys default, and the file loads. A version
//!   bump never refuses to load again. What a newer file loses is the right to
//!   be rewritten, which the store enforces by refusing to save while one is
//!   present.
//! - `> PLAN_FORMAT_VERSION` and unreadable even so — skipped, with the
//!   parser's diagnostic carried out for the caller to print.
//!
//! A file at *our* version that does not parse is not any of those: it is
//! corruption, and it returns `Err`. A partial load followed by a save is how
//! you delete a plan.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize, Serializer};

use crate::barrier::{Barrier, BarrierCondition};
use crate::dag;
use crate::db::Database;
use crate::model::{ChecklistItemState, ChecklistOrdering, FeatureKind, FeatureStatus};
use crate::plan::yaml;
use crate::plan::{git, Dormancy, StoreState};
use crate::types::{
    ChecklistGroup, ChecklistItem, CompletionRule, ExternalDependency, Feature, ForceClose, Group,
    GroupChild,
};

fn is_false(value: &bool) -> bool {
    !*value
}

/// Version of the per-file plan format.
///
/// Distinct from `SCHEMA_VERSION`, which now means only "export envelope
/// version". This one is stamped into every plan file and is
/// what [`read_feature_file`] dispatches on. Bumping it is an ordinary
/// change: older files upgrade forward, newer files still load.
///
/// History: 2 added the archive keys; 3 added `priority_rank` to feature
/// files; 4 added `barriers` to feature files and the `barriers/<id>.yaml`
/// family. A v2 feature file has no `priority_rank` key and upgrades forward
/// through [`FeatureFileV0`] at rank 0, which is the rank every feature had
/// before the key existed; a v3 file has no `barriers` key and upgrades
/// forward waiting on nothing, which is what every feature did before.
/// 5 added `external_dependencies` to feature files
/// (`forgectl-external-plan-dependency`); a v4 file has no such key and
/// upgrades forward with none.
/// 6 removed keys rather than adding one (`forgectl-same-group-parallel-by-default`,
/// owner decisions of 12 November 2026 in `ctl/docs/decisions.md`): feature
/// files lose `parallel_safe` and `parallel_group`, group files lose
/// `parallelizable`, `serialization_reason` and `parallel_groups`. A v5 file
/// still carries them and upgrades forward through [`FeatureFileV0`] and
/// [`GroupFileV0`], which no longer name them, so serde drops them on read and
/// the next save writes the file without them. Every feature is presumed
/// parallel safe, and `depends_on` is the only thing that orders work.
pub const PLAN_FORMAT_VERSION: u32 = 6;

/// The version of a feature file that carries `pending_merge`, and of no other
/// file (`adopt-merged-respects-open-criteria`). Only such a file takes it, so
/// a store with no feature in that state stays writable by an older build.
pub const PENDING_MERGE_FORMAT_VERSION: u32 = 7;

/// What a version 7 feature file writes as its `format_version`, in place of
/// the number (`forgectl-waiting-state-followups`).
///
/// A build up to 0.23.0 reads a higher *number* leniently: it loads the file
/// without `pending_merge`, offers the feature as ready, and its plan merge
/// driver drops the key. It reads this text as no number at all, so it takes
/// the file for a damaged one of its own version: it refuses the whole load by
/// the file's name, quotes this line, saves nothing, and its merge driver
/// leaves a conflict. The text is short because that build's diagnostic cuts a
/// long line off.
pub const PENDING_MERGE_FORMAT_MARKER: &str =
    "7 upgrade forgectl past 0.23.0: open criteria, not damaged";

/// The version of a feature file that carries `force_closes`
/// (`forgectl-force-close-unattested`), whether or not it also carries
/// `pending_merge`. A build that reads only up to version 7 must not load such
/// a file and save it again without the key: that would turn an unattested
/// close into what reads as a plain merge or wontfix.
pub const FORCE_CLOSE_FORMAT_VERSION: u32 = 8;

/// What a version 8 feature file writes as its `format_version`. A build up to
/// 0.23.0 takes the text for a damaged file and refuses the load by the file's
/// name, as it does for [`PENDING_MERGE_FORMAT_MARKER`].
pub const FORCE_CLOSE_FORMAT_MARKER: &str =
    "8 upgrade forgectl past 0.23.0: force-closed, not damaged";

/// The version of a `plan.yaml` that carries `queue_split_budget`, and of no other file
/// (`ctl-failed-batch-split-wired`). A plan that never sets one keeps [`PLAN_FORMAT_VERSION`] and its bytes.
///
/// A build that does not know the key would ignore it and drop it at its next save. It reads this number as a newer
/// file instead: it loads the plan, and refuses every save by the file's name until it is upgraded.
pub const QUEUE_POLICY_FORMAT_VERSION: u32 = 9;

/// What every textual `format_version` carries after its number.
const FORMAT_MARKER_PHRASE: &str = " upgrade forgectl ";

/// `format_version` as a number, or as a marker that begins with one.
mod format_version {
    use serde::de::{Error, Unexpected, Visitor};
    use serde::{Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(version: &u32, out: S) -> Result<S::Ok, S::Error> {
        if *version == super::PENDING_MERGE_FORMAT_VERSION {
            out.serialize_str(super::PENDING_MERGE_FORMAT_MARKER)
        } else if *version == super::FORCE_CLOSE_FORMAT_VERSION {
            out.serialize_str(super::FORCE_CLOSE_FORMAT_MARKER)
        } else {
            out.serialize_u32(*version)
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<u32, D::Error> {
        input.deserialize_any(Version)
    }

    struct Version;

    impl Visitor<'_> for Version {
        type Value = u32;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a plan format version")
        }

        fn visit_u64<E: Error>(self, v: u64) -> Result<u32, E> {
            u32::try_from(v).map_err(|_| E::invalid_value(Unexpected::Unsigned(v), &self))
        }

        fn visit_i64<E: Error>(self, v: i64) -> Result<u32, E> {
            u32::try_from(v).map_err(|_| E::invalid_value(Unexpected::Signed(v), &self))
        }

        fn visit_str<E: Error>(self, v: &str) -> Result<u32, E> {
            v.split_once(super::FORMAT_MARKER_PHRASE)
                .and_then(|(number, _)| number.parse().ok())
                .ok_or_else(|| E::invalid_value(Unexpected::Str(v), &self))
        }
    }
}

/// The version a feature file is written at: the lowest that reads every key
/// it carries.
pub(super) fn feature_format_version(pending_merge: Option<&str>, force_closed: bool) -> u32 {
    match (pending_merge, force_closed) {
        (_, true) => FORCE_CLOSE_FORMAT_VERSION,
        (Some(_), false) => PENDING_MERGE_FORMAT_VERSION,
        (None, false) => PLAN_FORMAT_VERSION,
    }
}

// --- plan.yaml ---

/// `plan.yaml`: the settings that belong to the project rather than to a node.
///
/// `ci_command` and `default_branch` are now the **lowest configuration
/// layer** and nothing writes them. `set-ci-command` and `set-default-branch`
/// edit the committed `.forgectl.yaml` at the code repo root instead — see
/// [`crate::config`] — and clear the copy here the first time they supersede
/// it. These two keys stay readable so that a store written before that split
/// keeps answering, and they leave when the last such store has been migrated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanFile {
    pub format_version: u32,
    pub ci_command: String,
    pub default_branch: String,
    /// The most flowd runs a split of a failed candidate may spend. Absent until someone sets it. See
    /// [`QUEUE_POLICY_FORMAT_VERSION`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_split_budget: Option<u32>,
}

/// The `plan.yaml` ancestor: every key optional, because a v0 file predates
/// the guarantee that any of them is written.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PlanFileV0 {
    #[serde(default)]
    pub ci_command: String,
    #[serde(default)]
    pub default_branch: String,
}

impl From<PlanFileV0> for PlanFile {
    fn from(v0: PlanFileV0) -> Self {
        PlanFile {
            format_version: PLAN_FORMAT_VERSION,
            ci_command: v0.ci_command,
            default_branch: v0.default_branch,
            queue_split_budget: None,
        }
    }
}

impl PlanFile {
    pub fn from_database(db: &Database) -> Self {
        PlanFile {
            format_version: match db.queue_split_budget {
                Some(_) => QUEUE_POLICY_FORMAT_VERSION,
                None => PLAN_FORMAT_VERSION,
            },
            ci_command: db.ci_command.clone(),
            default_branch: db.default_branch.clone(),
            queue_split_budget: db.queue_split_budget,
        }
    }

    /// Copy the project settings back onto a `Database`, into the legacy layer.
    ///
    /// Both are "empty means unset" by the convention `ci_command` already
    /// uses, so a missing `plan.yaml` and an empty one mean the same thing and
    /// `effective_default_branch()` still answers `"main"`. Anything
    /// `.forgectl.yaml`, the environment or a flag has to say out-votes what
    /// lands here.
    pub fn apply(&self, db: &mut Database) {
        db.ci_command = self.ci_command.clone();
        db.default_branch = self.default_branch.clone();
        db.queue_split_budget = self.queue_split_budget;
    }
}

// --- features/<id>.yaml ---

/// One feature, as it is written down.
///
/// Field order here is the field order in the file, and it is chosen to be
/// read top to bottom: what this is, how it is classified, what it waits on,
/// then the spec itself, longest last.
///
/// `id` is redundant with the file name on purpose. It costs one line and it
/// catches a `git mv` that renamed the file without renaming the feature —
/// which would otherwise resurrect the feature under a new id and silently
/// orphan every `dependencies` entry pointing at the old one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeatureFileV1 {
    /// Written as [`PENDING_MERGE_FORMAT_MARKER`] at version 7 and as
    /// [`FORCE_CLOSE_FORMAT_MARKER`] at version 8.
    #[serde(with = "format_version")]
    pub format_version: u32,
    pub id: String,
    #[serde(serialize_with = "yaml::prose")]
    pub problem: String,
    pub branch_name: String,
    /// `feature` | `dev-scout` | `chore` — the spelling the CLI uses, not the
    /// Rust variant name. A plan file is read by humans; `DevScout` is not.
    pub kind: String,
    pub risk: u8,
    /// Explicit scheduling rank, lower first; see [`crate::rank`]. `#[serde(default)]`
    /// is what lets a file written at format version 3 by a build that omits
    /// the key — or a v2 file read through the ancestor — load at rank 0.
    #[serde(default)]
    pub priority_rank: i64,
    /// Milestone barriers this feature waits on, by id; see
    /// [`crate::barrier`]. Absent from every file before format version 4,
    /// and `#[serde(default)]` reads those as waiting on nothing.
    #[serde(default)]
    pub barriers: Vec<String>,
    /// Dependencies on another plan's features, `<plan-or-repo>:<feature-id>`
    /// plus the evidence that resolved each one; see
    /// [`crate::types::ExternalDependency`]. Absent from every file before
    /// format version 5, and omitted when empty so a feature without any
    /// writes the same bytes it always did.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_dependencies: Vec<ExternalDependency>,
    pub spec_quality: Option<String>,
    pub adhoc: bool,
    pub bumped_now: bool,
    pub dependencies: Vec<String>,
    #[serde(serialize_with = "yaml::prose_list")]
    pub acceptance_criteria: Vec<String>,
    /// The structured checklist groups belonging to this feature — see
    /// [`crate::types::ChecklistGroup`]. `#[serde(default)]` on the ancestor
    /// ([`FeatureFileV0`]) is what lets a file written before this key
    /// existed still parse; a current-version file that predates the
    /// checklist feature falls into the same default, since the key is
    /// simply absent. Neither case loses anything a reader would notice:
    /// [`crate::types::Feature::effective_checklist`] synthesizes the legacy
    /// default group from `acceptance_criteria` on demand whenever this comes
    /// back empty — see [`FeatureFileV1::into_feature`]'s doc comment for why
    /// that synthesis is deliberately *not* done here, at load.
    #[serde(default)]
    pub checklist: Vec<ChecklistGroupFile>,
    #[serde(serialize_with = "yaml::prose_list")]
    pub test_plan: Vec<String>,
    #[serde(serialize_with = "yaml::prose")]
    pub agent_handoff: String,
    pub expected_touchpoints: Vec<String>,
    pub test_surfaces: Vec<String>,
    /// `merged` | `wontfix`, and only in the archive. See the module docs:
    /// this key plus the directory it sits in is the whole persisted record of
    /// what shipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// The trunk commit of a merge recorded with checklist items still open.
    /// Absent otherwise. See [`PENDING_MERGE_FORMAT_VERSION`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_merge: Option<String>,
    /// Every `force-close` of this feature, oldest first. Absent when there
    /// was none. See [`FORCE_CLOSE_FORMAT_VERSION`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub force_closes: Vec<ForceClose>,
    /// Unix seconds, and the source of the `<YYYY>/<MM>` in the path, so the
    /// two can never disagree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<u64>,
    /// Whether [`Dates::resolve`] had to use its fallback for a merged
    /// feature. Persisting the decision keeps later readers from presenting
    /// an invented instant as one established by git.
    #[serde(default, skip_serializing_if = "is_false")]
    pub completion_guessed: bool,
}

/// The feature-file ancestor: the same keys, none of them required.
///
/// Only ever deserialised. Its whole job is to give [`upgrade`](Self::upgrade)
/// something real to convert, so the forward-upgrade path is exercised by a
/// test today instead of being written blind at the first bump.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FeatureFileV0 {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub problem: String,
    #[serde(default)]
    pub branch_name: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub risk: u8,
    /// Absent from every file written before format version 3, and 0 is the
    /// rank those files are read at.
    #[serde(default)]
    pub priority_rank: i64,
    #[serde(default)]
    pub barriers: Vec<String>,
    #[serde(default)]
    pub external_dependencies: Vec<ExternalDependency>,
    #[serde(default)]
    pub spec_quality: Option<String>,
    #[serde(default)]
    pub adhoc: bool,
    #[serde(default)]
    pub bumped_now: bool,
    // `parallel_safe` and `parallel_group` are not named here on purpose. A
    // v5 file still holds both, and serde ignores a key no field names (no
    // plan type sets `deny_unknown_fields`), so naming neither is what drops
    // them at the upgrade to format version 6.
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub checklist: Vec<ChecklistGroupFile>,
    #[serde(default)]
    pub test_plan: Vec<String>,
    #[serde(default)]
    pub agent_handoff: String,
    #[serde(default)]
    pub expected_touchpoints: Vec<String>,
    #[serde(default)]
    pub test_surfaces: Vec<String>,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub completed_at: Option<u64>,
    #[serde(default)]
    pub completion_guessed: bool,
}

impl FeatureFileV0 {
    /// Upgrade forward. A missing `kind` becomes `feature`, which is what
    /// every feature written before the key existed was.
    pub fn upgrade(self) -> FeatureFileV1 {
        FeatureFileV1 {
            format_version: PLAN_FORMAT_VERSION,
            id: self.id,
            problem: self.problem,
            branch_name: self.branch_name,
            kind: self
                .kind
                .unwrap_or_else(|| FeatureKind::Feature.to_string()),
            risk: self.risk,
            priority_rank: self.priority_rank,
            barriers: self.barriers,
            external_dependencies: self.external_dependencies,
            spec_quality: self.spec_quality,
            adhoc: self.adhoc,
            bumped_now: self.bumped_now,
            dependencies: self.dependencies,
            acceptance_criteria: self.acceptance_criteria,
            checklist: self.checklist,
            test_plan: self.test_plan,
            agent_handoff: self.agent_handoff,
            expected_touchpoints: self.expected_touchpoints,
            test_surfaces: self.test_surfaces,
            outcome: self.outcome,
            completed_at: self.completed_at,
            completion_guessed: self.completion_guessed,
            // No file older than version 7 holds one.
            pending_merge: None,
            // No file older than version 8 holds one.
            force_closes: Vec::new(),
        }
    }
}

impl From<FeatureFileV0> for FeatureFileV1 {
    fn from(v0: FeatureFileV0) -> Self {
        v0.upgrade()
    }
}

impl FeatureFileV1 {
    /// Project a `Feature` onto its file.
    ///
    /// `completed_at` is the caller's decision, not this function's: passing
    /// `Some` places the file in the archive and adds the two keys, passing
    /// `None` writes the active form. `save()` owns the policy (which features
    /// are done) and the date resolution (git's merge commit date, the trunk
    /// scan, the fallbacks); all this knows is that a date means archived.
    ///
    /// Archiving a feature that is not done is refused rather than written:
    /// `outcome` would have nothing honest to say, and a file in the archive
    /// with no outcome is a feature that comes back from the next load as
    /// `Proposed`.
    pub fn from_feature(feature: &Feature, completed_at: Option<u64>) -> Result<Self, String> {
        Self::from_feature_with_completion(feature, completed_at, false)
    }

    pub fn from_feature_with_completion(
        feature: &Feature,
        completed_at: Option<u64>,
        completion_guessed: bool,
    ) -> Result<Self, String> {
        let outcome = match completed_at {
            None => None,
            Some(_) => Some(outcome_of(feature.status).ok_or_else(|| {
                format!(
                    "feature {} cannot be archived: its status is {}, and only a \
                     merged or wontfix feature has an outcome to record",
                    feature.id, feature.status
                )
            })?),
        };
        Ok(FeatureFileV1 {
            format_version: feature_format_version(
                feature.pending_merge.as_deref(),
                !feature.force_closes.is_empty(),
            ),
            pending_merge: feature.pending_merge.clone(),
            force_closes: feature.force_closes.clone(),
            id: feature.id.clone(),
            problem: feature.problem.clone(),
            branch_name: feature.branch_name.clone(),
            kind: feature.kind.to_string(),
            risk: feature.risk,
            priority_rank: feature.priority_rank,
            barriers: feature.barriers.clone(),
            external_dependencies: feature.external_dependencies.clone(),
            spec_quality: feature.spec_quality.clone(),
            adhoc: feature.adhoc,
            bumped_now: feature.bumped_now,
            dependencies: feature.dependencies.clone(),
            acceptance_criteria: feature.acceptance_criteria.clone(),
            checklist: feature
                .checklist
                .iter()
                .map(ChecklistGroupFile::from_group)
                .collect(),
            test_plan: feature.test_plan.clone(),
            agent_handoff: feature.agent_handoff.clone(),
            expected_touchpoints: feature.expected_touchpoints.clone(),
            test_surfaces: feature.test_surfaces.clone(),
            outcome: outcome.map(|o| o.to_string()),
            completed_at,
            completion_guessed: completed_at.is_some() && completion_guessed,
        })
    }

    /// Rebuild a `Feature`, checking the body `id` against the file's own name.
    ///
    /// Every derived field comes back at its zero value. That is not a loss:
    /// the sidecar cache re-hydrates them immediately after, and
    /// `dag::recompute_status` runs over the whole map at the end of every
    /// load. The two facts that must *not* be re-derived — merged and
    /// wontfix — arrive as `outcome`, and `recompute_status` short-circuits on
    /// both, so nothing downstream can overturn them.
    pub fn into_feature(self, file_id: &str) -> Result<Feature, String> {
        if self.id != file_id {
            return Err(format!(
                "the plan file for '{}' carries id '{}' — a plan file's name and its \
                 `id` key must agree. A `git mv` that renamed the file without \
                 renaming the feature is the usual cause; fix whichever one is wrong.",
                file_id, self.id
            ));
        }
        let kind: FeatureKind = self
            .kind
            .parse()
            .map_err(|e| format!("plan file for '{}': {}", file_id, e))?;
        let status = match self.outcome.as_deref() {
            None => FeatureStatus::Proposed,
            Some(other) => status_from_outcome(other)
                .ok_or_else(|| format!("plan file for '{}': {}", file_id, outcome_error(other)))?,
        };
        let mut checklist = Vec::with_capacity(self.checklist.len());
        for group in self.checklist {
            checklist.push(
                group
                    .into_group()
                    .map_err(|e| format!("plan file for '{}': {}", file_id, e))?,
            );
        }
        // Deliberately *not* migrated here. A plan file that predates the
        // checklist model — or one that has simply never had a group added —
        // comes back with `checklist` genuinely empty, and stays that way
        // until something actually acts on it. Synthesizing the legacy
        // default group at every load and handing it straight back would
        // make `checklist` differ from what is on disk the instant a file is
        // read, so an idle load-then-save (`a_no_op_save_is_ok_and_commits_nothing`
        // and its siblings — reopen, archive, sync with nothing to sync) would
        // stop being a no-op: the very first save after upgrading to this
        // feature would rewrite and commit every feature file that has any
        // acceptance criteria at all, for a change nobody asked for. Reading a
        // feature's checklist — display, `show-feature`, `show-checklist`,
        // the dashboard — goes through [`Feature::effective_checklist`]
        // instead, which computes the same synthesized view on demand without
        // storing it; storing it happens only when a checklist command
        // actually mutates the feature (see
        // `Feature::require_checklist_group_mut`'s handling of
        // [`crate::types::LEGACY_CHECKLIST_GROUP_ID`]), which is already a
        // real, save-worthy change.
        Ok(Feature {
            id: self.id,
            problem: self.problem,
            branch_name: self.branch_name,
            status,
            // Straight back off the file, so a record that has been read is
            // pinned to the date it was filed under and cannot be re-resolved
            // into a different month by the save that follows.
            archived_at: self.completed_at,
            acceptance_criteria: self.acceptance_criteria,
            checklist,
            test_plan: self.test_plan,
            agent_handoff: self.agent_handoff,
            dependencies: self.dependencies,
            kind,
            risk: self.risk,
            priority_rank: self.priority_rank,
            barriers: self.barriers,
            external_dependencies: self.external_dependencies,
            expected_touchpoints: self.expected_touchpoints,
            test_surfaces: self.test_surfaces,
            adhoc: self.adhoc,
            bumped_now: self.bumped_now,
            spec_quality: self.spec_quality,
            // Derived, and therefore never read from a plan file.
            branch_sha: None,
            merge_commit: None,
            pending_merge: self.pending_merge,
            draft: false,
            mergeable: false,
            branch_behind: false,
            claimed_by: None,
            claim_override: None,
            claimed_at: None,
            claim_holder: None,
            ci_checks_green: false,
            ci_interrupted: false,
            ci_infrastructure_class: None,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_tests_skipped: 0,
            ci_head_sha: None,
            ci_run_id: None,
            ci_run_started_at: None,
            ci_run_pid: None,
            ci_code_sha: None,
            ci_output: None,
            adopted_ci_evidence: None,
            superseded_merge_commits: Vec::new(),
            force_closes: self.force_closes,
        })
    }

    /// Where this file belongs, relative to the plan checkout.
    pub fn path(&self) -> PathBuf {
        entity_path("features", &self.id, self.completed_at)
    }
}

// --- checklists (nested inside features/<id>.yaml) ---

/// One checklist item, as it is written down.
///
/// `state` is a plain `pending`/`completed` string rather than the domain
/// [`crate::model::ChecklistItemState`] serialized directly, for the same
/// reason [`CompletionSpec::rule`] is a `String` and not `CompletionRule`
/// itself: a plan file is read by humans, and a Rust variant name is not the
/// spelling one types.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChecklistItemFile {
    pub id: String,
    #[serde(serialize_with = "yaml::prose")]
    pub text: String,
    /// `pending` | `completed`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "prose_opt"
    )]
    pub evidence: Option<String>,
}

impl ChecklistItemFile {
    fn from_item(item: &ChecklistItem) -> Self {
        ChecklistItemFile {
            id: item.id.clone(),
            text: item.text.clone(),
            state: item.state.as_str().to_string(),
            completed_by: item.completed_by.clone(),
            completed_at: item.completed_at,
            evidence: item.evidence.clone(),
        }
    }

    fn into_item(self) -> Result<ChecklistItem, String> {
        let state: ChecklistItemState = self
            .state
            .parse()
            .map_err(|e| format!("checklist item '{}': {}", self.id, e))?;
        Ok(ChecklistItem {
            id: self.id,
            text: self.text,
            state,
            completed_by: self.completed_by,
            completed_at: self.completed_at,
            evidence: self.evidence,
        })
    }
}

/// One checklist group, as it is written down. See
/// [`crate::types::ChecklistGroup`] for the stateful domain shape this
/// converts to and from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChecklistGroupFile {
    pub id: String,
    #[serde(serialize_with = "yaml::prose")]
    pub title: String,
    /// `ordered` | `unordered`.
    pub ordering: String,
    pub items: Vec<ChecklistItemFile>,
}

impl ChecklistGroupFile {
    fn from_group(group: &ChecklistGroup) -> Self {
        ChecklistGroupFile {
            id: group.id.clone(),
            title: group.title.clone(),
            ordering: group.ordering.as_str().to_string(),
            items: group
                .items
                .iter()
                .map(ChecklistItemFile::from_item)
                .collect(),
        }
    }

    fn into_group(self) -> Result<ChecklistGroup, String> {
        let ordering: ChecklistOrdering = self
            .ordering
            .parse()
            .map_err(|e| format!("checklist group '{}': {}", self.id, e))?;
        let mut items = Vec::with_capacity(self.items.len());
        for item in self.items {
            items.push(
                item.into_item()
                    .map_err(|e| format!("checklist group '{}': {}", self.id, e))?,
            );
        }
        Ok(ChecklistGroup {
            id: self.id,
            title: self.title,
            ordering,
            items,
        })
    }
}

// --- groups/<id>.yaml ---

/// A child of a group, as it is written down.
///
/// Two keys rather than a one-key map (`feature: <id>`) because a list of
/// uniform two-key maps diffs cleanly and reads as a table; and because the
/// `GroupChild` enum's own serialisation is a Rust variant name, which is not
/// a thing to put in a file a human edits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChildRef {
    /// `feature` | `group`.
    pub kind: String,
    pub id: String,
}

/// How a group decides it is done, as it is written down.
///
/// `rule` uses the CLI's own vocabulary — `all`, `any`, `n-of-m` — so the
/// value in the file is the value someone typed into `add-group
/// --completion`. `count` is present only for `n-of-m`, where it is the whole
/// content of the rule; carrying a `null` on every other group would be one
/// more line of noise on 14 files to say nothing. It is spelled `count`
/// rather than `n` because `n` is a YAML 1.1 boolean, so `quote_all` renders
/// that key as `"n"` — correct, and jarring next to every other bare key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletionSpec {
    pub rule: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
}

impl CompletionSpec {
    pub fn from_rule(rule: CompletionRule) -> Self {
        match rule {
            CompletionRule::AllChildrenDone => CompletionSpec {
                rule: "all".to_string(),
                count: None,
            },
            CompletionRule::AnyChildDone => CompletionSpec {
                rule: "any".to_string(),
                count: None,
            },
            CompletionRule::NOfM(n) => CompletionSpec {
                rule: "n-of-m".to_string(),
                count: Some(n),
            },
        }
    }

    pub fn into_rule(self) -> Result<CompletionRule, String> {
        match self.rule.as_str() {
            "all" => Ok(CompletionRule::AllChildrenDone),
            "any" => Ok(CompletionRule::AnyChildDone),
            "n-of-m" => match self.count {
                Some(n) => Ok(CompletionRule::NOfM(n)),
                None => Err(
                    "completion rule 'n-of-m' needs a `count` saying how many children \
                     must be done"
                        .to_string(),
                ),
            },
            other => Err(format!(
                "unknown completion rule: {} (expected 'all', 'any' or 'n-of-m')",
                other
            )),
        }
    }
}

/// One group, as it is written down: **all eight** `Group` fields.
/// (`paths` is the eighth and is optional on disk.)
///
/// The count is worth stating: `scout_feature_id` and `paths` each have a
/// live setter command, so omitting either destroys real data at migration
/// and no test catches it unless the round-trip fixture populates every one.
/// The round-trip test populates every one. `parallelizable`,
/// `serialization_reason` and `parallel_groups` were removed at format
/// version 6 by owner decision (see [`PLAN_FORMAT_VERSION`]);
/// [`GroupFileV0`] drops them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupFileV1 {
    pub format_version: u32,
    pub id: String,
    pub name: String,
    #[serde(serialize_with = "yaml::prose")]
    pub goal: String,
    pub children: Vec<ChildRef>,
    pub depends_on: Vec<String>,
    pub completion: CompletionSpec,
    pub scout_feature_id: Option<String>,
    /// Optional, and left out of the file while empty: a group that owns no
    /// paths writes the same bytes it always did, and a file without the key
    /// loads as one that owns none. That is why the format version is not
    /// bumped for it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<u64>,
}

/// The group-file ancestor: the same keys, none of them required.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GroupFileV0 {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub children: Vec<ChildRef>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub completion: Option<CompletionSpec>,
    // `parallelizable`, `serialization_reason` and `parallel_groups` are not
    // named, so serde drops them from a v5 file at the upgrade to version 6.
    #[serde(default)]
    pub scout_feature_id: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub completed_at: Option<u64>,
}

impl GroupFileV0 {
    /// Upgrade forward. A missing `completion` becomes `all`, which is both
    /// the CLI's default and the rule `add_group_simple` has always used.
    pub fn upgrade(self) -> GroupFileV1 {
        GroupFileV1 {
            format_version: PLAN_FORMAT_VERSION,
            id: self.id,
            name: self.name,
            goal: self.goal,
            children: self.children,
            depends_on: self.depends_on,
            completion: self
                .completion
                .unwrap_or_else(|| CompletionSpec::from_rule(CompletionRule::AllChildrenDone)),
            scout_feature_id: self.scout_feature_id,
            paths: self.paths,
            outcome: self.outcome,
            completed_at: self.completed_at,
        }
    }
}

impl From<GroupFileV0> for GroupFileV1 {
    fn from(v0: GroupFileV0) -> Self {
        v0.upgrade()
    }
}

impl GroupFileV1 {
    /// Project a `Group` onto its file.
    ///
    /// A group has no status of its own, so an archived one records
    /// `outcome: 'merged'`: it is archived exactly when `dag::group_complete`
    /// holds and every entity beneath it is archived, which is the group-level
    /// reading of "this shipped". As with a feature, `save()` decides; this
    /// only places.
    pub fn from_group(group: &Group, completed_at: Option<u64>) -> Self {
        GroupFileV1 {
            format_version: PLAN_FORMAT_VERSION,
            id: group.id.clone(),
            name: group.name.clone(),
            goal: group.goal.clone(),
            children: group.children.iter().map(child_ref).collect(),
            depends_on: group.depends_on.clone(),
            completion: CompletionSpec::from_rule(group.completion),
            scout_feature_id: group.scout_feature_id.clone(),
            paths: group.paths.clone(),
            outcome: completed_at.map(|_| "merged".to_string()),
            completed_at,
        }
    }

    /// Rebuild a `Group`, checking the body `id` against the file's own name.
    pub fn into_group(self, file_id: &str) -> Result<Group, String> {
        if self.id != file_id {
            return Err(format!(
                "the plan file for '{}' carries id '{}' — a plan file's name and its \
                 `id` key must agree. A `git mv` that renamed the file without \
                 renaming the group is the usual cause; fix whichever one is wrong.",
                file_id, self.id
            ));
        }
        let completion = self
            .completion
            .into_rule()
            .map_err(|e| format!("plan file for '{}': {}", file_id, e))?;
        let mut children = Vec::with_capacity(self.children.len());
        for child in self.children {
            children.push(group_child(&child).ok_or_else(|| {
                format!(
                    "plan file for '{}': unknown child kind: {} (expected 'feature' \
                     or 'group')",
                    file_id, child.kind
                )
            })?);
        }
        Ok(Group {
            id: self.id,
            name: self.name,
            goal: self.goal,
            archived_at: self.completed_at,
            children,
            depends_on: self.depends_on,
            completion,
            scout_feature_id: self.scout_feature_id,
            paths: self.paths,
        })
    }

    /// Where this file belongs, relative to the plan checkout.
    pub fn path(&self) -> PathBuf {
        entity_path("groups", &self.id, self.completed_at)
    }
}

fn child_ref(child: &GroupChild) -> ChildRef {
    match child {
        GroupChild::Feature(id) => ChildRef {
            kind: "feature".to_string(),
            id: id.clone(),
        },
        GroupChild::Group(id) => ChildRef {
            kind: "group".to_string(),
            id: id.clone(),
        },
    }
}

fn group_child(child: &ChildRef) -> Option<GroupChild> {
    match child.kind.as_str() {
        "feature" => Some(GroupChild::Feature(child.id.clone())),
        "group" => Some(GroupChild::Group(child.id.clone())),
        _ => None,
    }
}

// --- barriers/<id>.yaml ---

/// One milestone barrier, as it is written down. Barriers are never
/// archived: a complete barrier is still the gate its dependents name, and
/// its file stays where it is.
///
/// This struct is its own ancestor: it was born at format version 4 with
/// every key `#[serde(default)]`, so a file from any earlier or later version
/// reads through the same shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BarrierFile {
    #[serde(default)]
    pub format_version: u32,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// Sorted and distinct, because the model holds a `BTreeSet`.
    #[serde(default)]
    pub prerequisites: Vec<String>,
    /// `all-complete`; see [`BarrierCondition::as_str`].
    #[serde(default = "default_barrier_condition")]
    pub condition: String,
}

fn default_barrier_condition() -> String {
    BarrierCondition::AllComplete.as_str().to_string()
}

impl BarrierFile {
    pub fn from_barrier(barrier: &Barrier) -> Self {
        BarrierFile {
            format_version: PLAN_FORMAT_VERSION,
            id: barrier.id.clone(),
            name: barrier.name.clone(),
            prerequisites: barrier.prerequisites.iter().cloned().collect(),
            condition: barrier.condition.as_str().to_string(),
        }
    }

    /// Rebuild a `Barrier`, checking the body `id` against the file's name.
    pub fn into_barrier(self, file_id: &str) -> Result<Barrier, String> {
        if self.id != file_id {
            return Err(format!(
                "the plan file for '{}' carries id '{}' — a plan file's name and its \
                 `id` key must agree. A `git mv` that renamed the file without \
                 renaming the barrier is the usual cause; fix whichever one is wrong.",
                file_id, self.id
            ));
        }
        let condition = BarrierCondition::parse(&self.condition)
            .map_err(|e| format!("plan file for '{}': {}", file_id, e))?;
        Ok(Barrier {
            id: self.id,
            name: self.name,
            prerequisites: self.prerequisites.into_iter().collect(),
            condition,
        })
    }

    pub fn path(&self) -> PathBuf {
        entity_path("barriers", &self.id, None)
    }
}

pub fn read_barrier_file(text: &str) -> Result<FileRead<BarrierFile>, String> {
    read_versioned::<BarrierFile, BarrierFile>(text)
}

// --- flake-audits/<id>.yaml ---

/// `flake-audits/<id>.yaml`: one flake audit (`ci-flake-audit-and-recheck-log`,
/// [`crate::flake_audit`]). Never archived: a closed audit stays where it is,
/// with its receipts and its recheck log, as the record of what a skip let
/// through.
///
/// Born at format version 4 and its own ancestor, like [`BarrierFile`]. The
/// record sits under one `audit` key rather than flattened beside
/// `format_version`, because the model type is the shape and a flatten would
/// buffer every number through serde's untyped content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlakeAuditFile {
    #[serde(default)]
    pub format_version: u32,
    pub audit: crate::flake_audit::FlakeAudit,
}

impl FlakeAuditFile {
    pub fn from_audit(audit: &crate::flake_audit::FlakeAudit) -> Self {
        FlakeAuditFile {
            format_version: PLAN_FORMAT_VERSION,
            audit: audit.clone(),
        }
    }

    /// The audit, checking the body `id` against the file's name.
    pub fn into_audit(self, file_id: &str) -> Result<crate::flake_audit::FlakeAudit, String> {
        if self.audit.id != file_id {
            return Err(format!(
                "the plan file for flake audit '{}' carries id '{}' — a plan file's name and its \
                 `id` key must agree; fix whichever one is wrong.",
                file_id, self.audit.id
            ));
        }
        Ok(self.audit)
    }

    pub fn path(&self) -> PathBuf {
        entity_path(crate::flake_audit::STORE_KIND, &self.audit.id, None)
    }
}

pub fn read_flake_audit_file(text: &str) -> Result<FileRead<FlakeAuditFile>, String> {
    read_versioned::<FlakeAuditFile, FlakeAuditFile>(text)
}

// --- Outcomes ---

/// The `outcome` spelling for a status, or `None` for a status that is not
/// done and therefore has no outcome to record.
fn outcome_of(status: FeatureStatus) -> Option<&'static str> {
    match status {
        FeatureStatus::Merged => Some("merged"),
        FeatureStatus::Wontfix => Some("wontfix"),
        _ => None,
    }
}

fn status_from_outcome(outcome: &str) -> Option<FeatureStatus> {
    match outcome {
        "merged" => Some(FeatureStatus::Merged),
        "wontfix" => Some(FeatureStatus::Wontfix),
        _ => None,
    }
}

fn outcome_error(outcome: &str) -> String {
    format!(
        "unknown outcome: {} (expected 'merged' or 'wontfix')",
        outcome
    )
}

// --- Paths ---

/// Whether an entity id may be interpolated into a store path.
///
/// Under the blob store an id was a `HashMap` key and could be any string at
/// all. Here it *is* a file name, and that changed what a bad one costs.
/// `forgectl add-feature '../../pwned' …` used to render to
/// `features/../../pwned.yaml`, which the atomic write resolves to a file one
/// level *above* the store — outside the checkout entirely. Two things follow
/// from that and both are bad: an id is agent-supplied text, so a long enough
/// `../` prefix writes anywhere the user can write; and the entity is then
/// silently lost, because `git add -A` inside the checkout sees nothing
/// changed, the save reports success, and the feature is simply gone on the
/// next load. A merely nested `sub/f` stays inside the store and is lost the
/// same way, since the index does not recurse.
///
/// So: one path component, of a charset that means the same thing to git, to
/// a shell and to every filesystem. The first character must be alphanumeric,
/// which is what rules out `.` and `..` themselves, a `.hidden` file the index
/// would skip, a name that collides with the `.{name}.tmp` an atomic write
/// puts beside its target, and a leading `-` that the next tool to be handed
/// this id reads as a flag.
///
/// This is checked in two places on purpose. The CLI checks it when an entity
/// is *added*, so a human gets the message before anything happens. [`render`]
/// checks it again on every save, because that is the boundary no caller can
/// go around — `import`, `workctl`, and whatever arm is written next all pass
/// through it — and because failing the whole projection means a bad id can
/// never put a byte on disk anywhere.
pub fn validate_entity_id(kind: &str, id: &str) -> Result<(), String> {
    let acceptable = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    let starts_well = id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
    if starts_well && id.chars().all(acceptable) {
        return Ok(());
    }
    Err(format!(
        "'{}' is not a usable {} id. An id is the name of a file in the plan store, \
         so it must start with a letter or a digit and hold only letters, digits, \
         '.', '_' and '-'. Anything else — a '/', a '..', a leading dot — would \
         write outside the store or be skipped by the next load.",
        id, kind
    ))
}

/// The store-relative path of one entity file.
///
/// `completed_at` decides the directory, and it is the same value the file
/// writes into its `completed_at` key, so the month in the path and the month
/// in the file can never disagree — the reason the date is a key at all
/// rather than being left implicit in the path.
///
/// `id` is assumed to have passed [`validate_entity_id`]; every caller reaches
/// here through [`render`], which validates first precisely so that this
/// interpolation is safe.
fn entity_path(kind: &str, id: &str, completed_at: Option<u64>) -> PathBuf {
    let file = format!("{}.yaml", id);
    match completed_at {
        None => PathBuf::from(kind).join(file),
        Some(at) => {
            let (year, month) = utc_year_month(at);
            PathBuf::from("archive")
                .join(format!("{:04}", year))
                .join(format!("{:02}", month))
                .join(kind)
                .join(file)
        }
    }
}

/// The UTC year, month and day of a Unix timestamp.
///
/// Hand-rolled rather than pulled from a date crate: forge-core has three
/// dependencies and none of them is a calendar, and this is the only date
/// arithmetic in the store. The algorithm is Howard Hinnant's
/// `civil_from_days`, which is exact for every day in the proleptic Gregorian
/// calendar and needs no table.
///
/// The day component is what the CI log layout partitions on — a run is filed
/// under `logs/ci/<YYYY>/<MM>/<DD>/`. It is computed here, beside the month,
/// rather than in `forge-ci`, because a second copy of `civil_from_days` in
/// another crate is two calendars that can disagree about a leap day.
pub fn utc_year_month_day(timestamp: u64) -> (i64, u32, u32) {
    // Days since 1970-01-01, then shifted to an era starting 0000-03-01 so
    // that the leap day lands at the end of a year rather than in the middle.
    let z = (timestamp / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = (z - era * 146_097) as u64; // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153; // [0, 11], March-based
    let day = day_of_year - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

/// The UTC year and month of a Unix timestamp — [`utc_year_month_day`] with
/// the day dropped, which is the resolution the plan archive files records at.
pub fn utc_year_month(timestamp: u64) -> (i64, u32) {
    let (year, month, _) = utc_year_month_day(timestamp);
    (year, month)
}

/// `YYYY-MM`, which is how a month is written everywhere a human reads one and
/// the spelling `archive-status --month` accepts back.
///
/// Here rather than in the CLI because it is the same mapping the directory
/// names carry, and because [`month_key`] has to agree with [`archive_months`]
/// about what a month is. Two copies in two crates is how the parse and the
/// format drift apart.
///
/// [`archive_months`]: crate::plan
pub fn month_label(key: (i64, u32)) -> String {
    format!("{:04}-{:02}", key.0, key.1)
}

/// An exact Unix second in the UTC spelling used by CLI completion output.
pub fn instant_label(timestamp: u64) -> String {
    let (year, month, day) = utc_year_month_day(timestamp);
    let seconds = timestamp % 86_400;
    let hour = seconds / 3_600;
    let minute = (seconds % 3_600) / 60;
    let second = seconds % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// `YYYY-MM` back into a year and a month, or `None` for anything that is not
/// one — the inverse of [`month_label`], and the same `1..=12` guard the load
/// applies to an `archive/<YYYY>/<MM>` directory name.
pub fn month_key(text: &str) -> Option<(i64, u32)> {
    let (year, month) = text.split_once('-')?;
    let year: i64 = year.parse().ok()?;
    let month: u32 = month.parse().ok()?;
    (1..=12).contains(&month).then_some((year, month))
}

/// The first second of a UTC day — the inverse of [`utc_year_month_day`], and
/// the whole reason retention can decide a partition's age without opening a
/// file in it.
///
/// A `logs/ci/<YYYY>/<MM>/<DD>` directory name is all the date there is until
/// something reads the runs inside it, so turning that name back into a
/// timestamp is what lets a prune compare a partition against a horizon by
/// arithmetic alone. The algorithm is Hinnant's `days_from_civil`, the
/// counterpart of the `civil_from_days` above.
pub fn day_start(year: i64, month: u32, day: u32) -> u64 {
    let month = month as i64;
    // Shift to an era starting 0000-03-01, so that a leap day is the last day
    // of a year rather than an insertion in the middle of one.
    let y = if month <= 2 {
        year.saturating_sub(1)
    } else {
        year
    };
    let era = if y >= 0 { y } else { y.saturating_sub(399) } / 400;
    let year_of_era = y - era * 400; // [0, 399]
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5;
    let day_of_era =
        year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year + day as i64 - 1;
    // Saturating, not because a real date needs it, but because the year comes
    // out of a *directory name* in the CI log root and a hand-made
    // `logs/ci/9223372036854775807/01/01` would otherwise overflow `era *
    // 146_097` — a debug panic in the middle of a prune, and in release a wrap
    // to a timestamp near zero, which reads as "this day is older than
    // everything" to the one caller whose job is deciding what to delete.
    let days = era
        .saturating_mul(146_097)
        .saturating_add(day_of_era)
        .saturating_sub(719_468);
    // A day before 1970 has no place in an archive or a log root this writer
    // produced, and the callers want a `u64` of seconds; clamping is the honest
    // answer to a path naming one.
    (days.max(0) as u64).saturating_mul(86_400)
}

/// The first second of a UTC month — the inverse of [`utc_year_month`], to the
/// resolution an `archive/<YYYY>/<MM>` path actually carries.
///
/// A load reads the archive's directory names and nothing else, so the only
/// date it can recover for a file it has not opened is the month it is filed
/// under. This turns that back into a timestamp so the two directions of the
/// mapping meet: `utc_year_month(month_start(y, m)) == (y, m)` for every month
/// this store can name.
pub fn month_start(year: i64, month: u32) -> u64 {
    day_start(year, month, 1)
}

// --- Version dispatch ---

/// What version dispatch made of one file. See the module docs.
#[derive(Debug, Clone, PartialEq)]
pub enum FileRead<T> {
    /// Read at the current format version.
    Current(T),
    /// Read from the ancestor and upgraded forward.
    Upgraded(T),
    /// Read by the current reader from a file that declares a newer version.
    /// It loads; the store refuses to rewrite it.
    Newer { file: T, format_version: u32 },
    /// A file at a newer version that the current reader cannot make sense of.
    /// Skipped, with the parser's diagnostic for the caller to print.
    Unreadable {
        format_version: u32,
        diagnostic: String,
    },
}

/// Just enough of any plan file to decide which reader to use.
///
/// A missing key is v0: the ancestor predates the key, which is exactly what
/// makes it the ancestor.
#[derive(Debug, Clone, Default, Deserialize)]
struct VersionProbe {
    #[serde(default, deserialize_with = "format_version::deserialize")]
    format_version: u32,
}

/// Read one entity file, dispatching on its declared `format_version`.
///
/// The `Err` case is narrow on purpose: it means the file is at a version this
/// binary owns and does not parse, which is corruption. Everything else — an
/// older file, a newer file, a newer file we cannot read — is a value, because
/// a load that returns `Err` refuses the whole store, and a load that returns
/// a *partial* store is how a subsequent save deletes the rest of the plan.
pub(super) fn read_versioned<V1, V0>(text: &str) -> Result<FileRead<V1>, String>
where
    V1: DeserializeOwned,
    V0: DeserializeOwned + Into<V1>,
{
    read_versioned_up_to::<V1, V0>(text, PLAN_FORMAT_VERSION)
}

/// [`read_versioned`] for a file family whose newest version this build reads
/// is `newest`.
fn read_versioned_up_to<V1, V0>(text: &str, newest: u32) -> Result<FileRead<V1>, String>
where
    V1: DeserializeOwned,
    V0: DeserializeOwned + Into<V1>,
{
    let declared = declared_version(text);
    if declared > newest {
        return Ok(match yaml::parse::<V1>(text) {
            Ok(file) => FileRead::Newer {
                file,
                format_version: declared,
            },
            Err(diagnostic) => FileRead::Unreadable {
                format_version: declared,
                diagnostic,
            },
        });
    }
    if declared < PLAN_FORMAT_VERSION {
        let v0: V0 = yaml::parse(text)?;
        return Ok(FileRead::Upgraded(v0.into()));
    }
    Ok(FileRead::Current(yaml::parse(text)?))
}

/// The `format_version` a file declares, as far as it can be established.
///
/// Two attempts and then a default, and the order is what makes the strict
/// reader still the one that reports:
///
/// 1. the pinned reader, so that an ordinary file costs exactly one parse and
///    the fast path is unchanged;
/// 2. the permissive one ([`yaml::parse_leniently`]), which is what a file
///    written by a newer version may need — merge keys, duplicate keys, YAML
///    1.1 booleans and unbounded aliases are all legal YAML that this build's
///    reader refuses on purpose, and a newer writer is under no obligation to
///    avoid them. Without this step such a file never got as far as being
///    *recognised* as newer: the probe failed, and a failed probe reads as
///    corruption at our own version, which refuses the entire plan — every
///    untouched entity in it included — over one file from the future;
/// 3. and when even that cannot find a number, this build's own version, so
///    the file is read by the reader whose diagnostic is worth printing and
///    fails as the corruption it is. Claiming a version for a file that will
///    not parse at all would be the one direction with a cost: it would let
///    genuine damage be skipped as "newer" and silently dropped from the plan.
fn declared_version(text: &str) -> u32 {
    if let Ok(probe) = yaml::parse::<VersionProbe>(text) {
        return probe.format_version;
    }
    if let Ok(probe) = yaml::parse_leniently::<VersionProbe>(text) {
        return probe.format_version;
    }
    PLAN_FORMAT_VERSION
}

pub fn read_plan_file(text: &str) -> Result<FileRead<PlanFile>, String> {
    read_versioned_up_to::<PlanFile, PlanFileV0>(text, QUEUE_POLICY_FORMAT_VERSION)
}

pub fn read_feature_file(text: &str) -> Result<FileRead<FeatureFileV1>, String> {
    read_versioned_up_to::<FeatureFileV1, FeatureFileV0>(text, FORCE_CLOSE_FORMAT_VERSION)
}

pub fn read_group_file(text: &str) -> Result<FileRead<GroupFileV1>, String> {
    read_versioned::<GroupFileV1, GroupFileV0>(text)
}

// --- Rendering a whole database ---

/// The completion dates of the entities that belong in the archive.
///
/// Supplied by `save()`, which is what decides *whether* an entity is done and
/// resolves *when* — from the merge commit's date, from a trunk scan for the
/// `merge: <id>` subject, or from a fallback. [`render`] only places what it
/// is handed, so the placement rule and the date policy stay separable and
/// each is testable on its own.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompletedAt {
    pub features: BTreeMap<String, u64>,
    pub guessed_features: BTreeSet<String>,
    pub groups: BTreeMap<String, u64>,
}

/// The completion information a client may consume without knowing how the
/// archive is laid out. `source` says whether the value was established;
/// `resolution` says how precisely the value is known. Neither may be inferred
/// from the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletionFact {
    pub completed_at: u64,
    pub source: CompletionSource,
    pub resolution: CompletionResolution,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionSource {
    /// The completion resolver found or recorded the event's real instant.
    Established,
    /// The resolver exhausted its evidence and pinned a fallback instant.
    Guessed,
    /// A dormant archive path establishes only its month. Reading the file
    /// reveals whether its exact instant was established or guessed.
    Unknown,
}

impl CompletionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Established => "established",
            Self::Guessed => "guessed",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionResolution {
    /// `completed_at` identifies the completion instant to the second.
    Exact,
    /// `completed_at` is the start of the known archive month, not an event
    /// timestamp that a client may render as an exact instant.
    Month,
}

impl CompletionResolution {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Month => "month",
        }
    }
}

/// Render every plan file a `Database` implies, keyed by its store-relative
/// path.
///
/// A `BTreeMap` in, a `BTreeMap` out, and every `Vec` in source order: the
/// same `Database` renders to the same bytes every time. That is not
/// housekeeping — under the projection model `save()` diffs this against what
/// is on disk, so `HashMap` iteration order leaking into the output would make
/// every invocation find spurious differences and commit churn over files a
/// human may be mid-edit.
///
/// Every file is rendered before any of them is written, and each one is
/// verified by being read back inside `yaml::emit`, so a render that fails
/// fails with nothing written.
pub fn render(
    db: &Database,
    completed: &CompletedAt,
    dormant: &Dormancy,
) -> Result<BTreeMap<PathBuf, String>, String> {
    let mut out = BTreeMap::new();
    out.insert(
        PathBuf::from("plan.yaml"),
        yaml::emit(&PlanFile::from_database(db))?,
    );
    // Committed like any other plan file, not written once at bootstrap: the
    // store's first content lands with the save that follows an empty
    // bootstrap (see `Bootstrapped::Created`'s doc comment), and this rides
    // that same commit. It also means an older store that predates the
    // merge driver gets `.gitattributes` added on its very next save, with
    // no migration step to remember.
    out.insert(
        PathBuf::from(".gitattributes"),
        crate::plan::merge_driver::GITATTRIBUTES.to_string(),
    );
    let features: BTreeMap<&String, &Feature> = db.features.iter().collect();
    for (id, feature) in features {
        if dormant.features.contains_key(id) {
            continue;
        }
        // Before the id becomes a path. See `validate_entity_id`: the whole
        // save fails here rather than one file quietly landing outside the
        // store.
        validate_entity_id("feature", id)?;
        let file = FeatureFileV1::from_feature_with_completion(
            feature,
            completed.features.get(id).copied(),
            completed.guessed_features.contains(id),
        )?;
        out.insert(file.path(), yaml::emit(&file)?);
    }
    let groups: BTreeMap<&String, &Group> = db.groups.iter().collect();
    for (id, group) in groups {
        if dormant.groups.contains_key(id) {
            continue;
        }
        validate_entity_id("group", id)?;
        let file = GroupFileV1::from_group(group, completed.groups.get(id).copied());
        out.insert(file.path(), yaml::emit(&file)?);
    }
    let barriers: BTreeMap<&String, &Barrier> = db.barriers.iter().collect();
    for (id, barrier) in barriers {
        validate_entity_id("barrier", id)?;
        let file = BarrierFile::from_barrier(barrier);
        out.insert(file.path(), yaml::emit(&file)?);
    }
    let audits: BTreeMap<&String, &crate::flake_audit::FlakeAudit> =
        db.flake_audits.iter().collect();
    for (id, audit) in audits {
        validate_entity_id("flake audit", id)?;
        let file = FlakeAuditFile::from_audit(audit);
        out.insert(file.path(), yaml::emit(&file)?);
    }
    crate::plan::shared::render(db, &mut out)?;
    Ok(out)
}

/// `serialize_with` for an optional prose field — a checklist item's
/// `evidence` is the only one, and it is prose when it is present at all.
fn prose_opt<S>(value: &Option<String>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match value {
        Some(text) => yaml::prose(text, serializer),
        None => serializer.serialize_none(),
    }
}

// --- Tests ---

#[cfg(test)]
mod tests {
    include!("tests/schema.rs");
}
// --- Completion dates ---

fn completion_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Decide which entities belong in the archive, and under which month.
///
/// Only placement is decided here; [`self::render`] does the placing. The
/// split is what lets the date policy be read on its own — and the date policy
/// is the part with an opinion in it.
pub(super) fn completion_dates(
    store: &Path,
    db: &Database,
    state: &StoreState,
) -> self::CompletedAt {
    let mut dates = self::CompletedAt::default();
    let mut resolver = Dates::new(store, db.effective_default_branch());

    // Sorted, so that the one trunk scan — if it happens at all — is provoked
    // by the same feature every time and a failed run is reproducible.
    let features: BTreeMap<&String, &Feature> = db.features.iter().collect();
    for (id, feature) in features {
        if !feature.status.is_done() {
            continue;
        }
        // A record whose body was never read is not projected, so it has no
        // path to place and needs no date — and a stub is the one thing that
        // could not supply an honest one, carrying the *month* its path names
        // rather than the instant its file records.
        if state.dormant.features.contains_key(id) {
            continue;
        }
        let (at, guessed) = resolver.resolve(id, feature, state);
        dates.features.insert(id.clone(), at);
        if guessed {
            dates.guessed_features.insert(id.clone());
        }
    }

    // Said once, after the loop, and only about features that were merged: a
    // date nothing could establish is a date this save is about to invent, and
    // the archived file it writes pins it forever. A silent guess is the one
    // outcome a migration must not have.
    if !resolver.guessed.is_empty() {
        eprintln!(
            "No merge date could be found for {}, so {} being filed under a fallback \
             date — and an archived file keeps the date it was filed under, so this \
             is the date {} will have from now on. Merge dates live in the code \
             repository; run this from inside it, or point --db at the store beside \
             it, if these should be filed under the month they actually shipped in.",
            resolver.guessed.join(", "),
            if resolver.guessed.len() == 1 {
                "it is"
            } else {
                "they are"
            },
            if resolver.guessed.len() == 1 {
                "it"
            } else {
                "they"
            },
        );
    }

    let ids: Vec<&String> = db.groups.keys().collect();
    for id in ids {
        if state.dormant.groups.contains_key(id) {
            continue;
        }
        if let Some(at) = group_completion(db, state, id, &dates) {
            dates.groups.insert(id.clone(), at);
        }
    }
    dates
}

/// When a group finished, or `None` while it has not.
///
/// A group is complete when its own `CompletionRule` says so **and** every
/// feature beneath it is already archived, and it carries the latest of their
/// dates. Both halves are derived from content rather than recorded, which is
/// what makes the move reversible: add a new feature to a "finished" group and
/// the group file comes back out of the archive, which is the honest answer
/// rather than a one-way door.
///
/// A group with no features beneath it at all is never archived. `all children
/// done` is vacuously true of an empty group, and a group created a minute ago
/// filing itself under last month's archive is nobody's idea of correct.
fn group_completion(
    db: &Database,
    state: &StoreState,
    group_id: &str,
    dates: &self::CompletedAt,
) -> Option<u64> {
    if !dag::group_complete(&db.features, &db.groups, group_id) {
        return None;
    }
    let group = db.groups.get(group_id)?;
    let mut beneath = Beneath::default();
    descendant_features(db, state, group_id, &mut BTreeSet::new(), &mut beneath);
    if beneath.is_empty() {
        return None;
    }
    // A group already in the archive keeps the date it was filed under, for
    // the same reason a feature does: re-deriving it every save would walk the
    // file between months whenever one of its children's dates was itself
    // re-derived. It leaves the archive by ceasing to be complete, which is
    // decided above, and not by being re-dated.
    if let Some(at) = group.archived_at {
        return Some(at);
    }
    let mut latest = beneath.sealed.into_iter().max().unwrap_or(0);
    for feature_id in beneath.features {
        // A child that is not in the archive is a child that is not done, and
        // the group cannot be filed under a date that has not happened. A
        // child that *is* archived but whose body was never read answers with
        // the month from its path, which is the resolution this group's own
        // path has anyway.
        let at = dates
            .features
            .get(&feature_id)
            .copied()
            .or_else(|| db.features.get(&feature_id).and_then(|f| f.archived_at))?;
        latest = latest.max(at);
    }
    Some(latest)
}

/// What lies beneath a group, as far as this load can see it.
#[derive(Default)]
struct Beneath {
    /// The features reachable from it, however deeply nested.
    features: BTreeSet<String>,
    /// The dates of the archived sub-groups whose own contents were never
    /// read. Their features are beneath this group too, but their ids are on
    /// disk rather than in memory, and their group's month is the only thing
    /// the walk can learn about them without opening the archive.
    sealed: Vec<u64>,
}

impl Beneath {
    fn is_empty(&self) -> bool {
        self.features.is_empty() && self.sealed.is_empty()
    }
}

/// Every feature reachable from `group_id`, however deeply nested, plus the
/// dates of the archived sub-groups this load did not read.
///
/// The second half is what keeps a *nested* group archivable. An archived
/// sub-group is a stub with no children, so recursing into it finds nothing:
/// a parent whose every descendant sits behind one would come back empty, be
/// read as "a group with no features beneath it", and stay in the active tree
/// forever even though `dag::group_complete` says it is done. Contributing the
/// sub-group's own month instead is both non-empty and right — a parent is
/// filed under the month its last child finished in, and that child's month is
/// what the sub-group is filed under.
///
/// `seen` is not defensive tidiness: `add_child_group` deliberately does not
/// reject a containment cycle (validation reports one, mutation never
/// refuses), so a cycle is a shape this walk can actually be handed.
fn descendant_features(
    db: &Database,
    state: &StoreState,
    group_id: &str,
    seen: &mut BTreeSet<String>,
    out: &mut Beneath,
) {
    if !seen.insert(group_id.to_string()) {
        return;
    }
    let Some(group) = db.groups.get(group_id) else {
        return;
    };
    for child in &group.children {
        match child {
            GroupChild::Feature(id) => {
                out.features.insert(id.clone());
            }
            GroupChild::Group(id) if state.dormant.groups.contains_key(id) => {
                if let Some(at) = db.groups.get(id).and_then(|g| g.archived_at) {
                    out.sealed.push(at);
                }
            }
            GroupChild::Group(id) => descendant_features(db, state, id, seen, out),
        }
    }
}

/// The completion-date policy, and the cache that keeps it cheap.
///
/// Five sources in descending order of how much they actually know:
///
/// 1. the date the last successful save in this process filed the entity
///    under, and
/// 2. the date the record itself carries — read off its archived file, or
///    brought in by an import. Both say the same thing: **an archived file's
///    date never moves**, or the file would migrate between months on every
///    save and the archive would stop being a record. They are two rungs
///    rather than one because they cover different gaps: the second is what a
///    record that has been read remembers, and the first is what a record
///    archived a moment ago by this same process has not had a chance to be
///    told yet;
/// 3. the merge commit's own date, when the feature carries one;
/// 4. one scan of trunk for the `merge: <id>` subject `merge-feature` writes.
///    Only 4 of this repository's 18 merged features carry a `merge_commit`,
///    but all 18 have that subject on trunk, so this is the source that makes
///    a migration land in the right months rather than all in one;
/// 5. the plan repository's own HEAD date, then the clock.
///
/// The scan runs **at most once per save, and only if something needs it**:
/// zero times in the steady state where nothing newly completed, once for all
/// of them at migration.
pub(super) struct Dates<'a> {
    store: &'a Path,
    trunk: String,
    /// The `merge: <id>` subjects found on trunk. `None` until the first
    /// feature that needs it forces the scan.
    scanned: Option<BTreeMap<String, u64>>,
    /// The plan repository's HEAD date. The outer `Option` is "not looked up
    /// yet"; the inner is "looked up, and there was none".
    head: Option<Option<u64>>,
    now: u64,
    /// The code repository both git-backed sources are asked. The outer
    /// `Option` is "not worked out yet"; the inner is "worked out, and there
    /// is no code repository to ask". See [`code_repo_for`].
    code_repo: Option<Option<PathBuf>>,
    /// Features that were merged and whose merge date nothing could establish,
    /// so that a run which guessed says so instead of filing them silently.
    pub(super) guessed: Vec<String>,
}

impl<'a> Dates<'a> {
    pub(super) fn new(store: &'a Path, trunk: &str) -> Self {
        Dates {
            store,
            trunk: trunk.to_string(),
            scanned: None,
            head: None,
            now: completion_now_secs(),
            code_repo: None,
            guessed: Vec::new(),
        }
    }

    pub(super) fn resolve(
        &mut self,
        id: &str,
        feature: &Feature,
        state: &StoreState,
    ) -> (u64, bool) {
        if let Some(at) = state.completed.features.get(id) {
            return (*at, state.completed.guessed_features.contains(id));
        }
        if let Some(at) = feature.archived_at {
            return (at, state.completed.guessed_features.contains(id));
        }
        if let Some(repo) = self.code_repo() {
            if let Some(sha) = &feature.merge_commit {
                if let Some(at) = commit_date(&repo, sha) {
                    return (at, false);
                }
            }
            if let Some(at) = self.trunk_scan().get(id).copied() {
                return (at, false);
            }
        }
        // Nothing that *knows* answered. A merged feature has a real merge
        // date somewhere and we did not find it, so the value about to be
        // written is a guess — and rungs 1 and 2 above will pin it forever
        // from the next save on. Say so. A `wontfix` feature is not in that
        // position: there was never a merge, so a fallback date is the only
        // honest answer there is and announcing it would be noise.
        let guessed = feature.status == crate::model::FeatureStatus::Merged;
        if guessed {
            self.guessed.push(id.to_string());
        }
        if let Some(at) = self.plan_head() {
            return (at, guessed);
        }
        (self.now, guessed)
    }

    /// The code repository, worked out once and only when something actually
    /// needs a date out of it.
    fn code_repo(&mut self) -> Option<PathBuf> {
        let store = self.store;
        self.code_repo
            .get_or_insert_with(|| code_repo_for(store))
            .clone()
    }

    fn trunk_scan(&mut self) -> &BTreeMap<String, u64> {
        let repo = self.code_repo().unwrap_or_else(|| PathBuf::from("."));
        self.scanned.get_or_insert_with(|| {
            let mut found = BTreeMap::new();
            let result = git::run(&repo, &["log", "--format=%ct %s", &self.trunk, "--"]);
            if !result.ok {
                // No trunk, no repository, a shallow clone: all of them mean
                // "this source has nothing to say", and the next one answers.
                return found;
            }
            for line in result.stdout.lines() {
                let Some((seconds, subject)) = line.split_once(' ') else {
                    continue;
                };
                let Some(id) = subject.trim().strip_prefix("merge: ") else {
                    continue;
                };
                let Ok(at) = seconds.parse::<u64>() else {
                    continue;
                };
                // git logs newest first, so the first sighting of an id is the
                // most recent merge of it, which is the one that landed.
                found.entry(id.trim().to_string()).or_insert(at);
            }
            found
        })
    }

    fn plan_head(&mut self) -> Option<u64> {
        *self
            .head
            .get_or_insert_with(|| commit_date(self.store, "HEAD"))
    }
}

/// The code repository whose history explains this store's completion dates,
/// or `None` when there is not one to consult.
///
/// Both git-backed date sources — the merge commit a feature carries, and the
/// scan of trunk for the `merge: <id>` subject `merge-feature` writes — are
/// questions about the *code* repository, and this used to answer them with
/// `std::env::current_dir()`. That is right only when forgectl happens to be
/// run from inside the code repo, and `--db` exists precisely so it need not
/// be: the supervisor spawn, a cron run, a CI run and every `--db` hand-off
/// can stand anywhere. Run from an empty directory, both sources fail, and
/// every feature being archived for the first time collapses onto the plan
/// repo's own HEAD date — one fabricated timestamp shared by all of them,
/// indistinguishable in the file and in the `archive/<YYYY>/<MM>` path from a
/// real completion date, and pinned permanently the moment it is written,
/// because the next save reads the date back out of the archived file. A
/// migration of eighteen merged features run from the wrong directory files
/// all eighteen under the wrong month and cannot be repaired by re-running it
/// from the right one.
///
/// So the store is asked first, because the store knows: `<store>` is
/// `<repo>.plan` by [`paths::sibling_plan_path`], and that formula inverts.
/// Both spellings the formula collapses are tried, since `proj` and
/// `proj.git` both yield `proj.plan`.
///
/// The current directory is the fallback rather than the rule, and it is kept
/// because it is the only thing that can answer for a store which is *not* a
/// sibling of anything — `forgectl --db /tmp/scratch.plan import ledger.json` run
/// from inside the code repo, which is exactly how a migration is rehearsed.
/// Its answer is a guess about which repository the caller meant, so it comes
/// second; the sibling is a derivation.
///
/// `None` when neither is a git repository, and the callers treat that as "no
/// git-backed source has anything to say" rather than running `git log` in a
/// directory that is not a repository at all.
fn code_repo_for(store: &Path) -> Option<PathBuf> {
    if let Some(name) = store.file_name().and_then(|n| n.to_str()) {
        if let Some(stem) = name.strip_suffix(".plan").filter(|s| !s.is_empty()) {
            let parent = store.parent().unwrap_or(Path::new(""));
            for candidate in [parent.join(stem), parent.join(format!("{stem}.git"))] {
                if is_git_repo(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    let cwd = std::env::current_dir().ok()?;
    is_git_repo(&cwd).then_some(cwd)
}

/// Whether `dir` exists and git will talk about it.
///
/// The `is_dir` is not redundant: `git -C <missing>` fails with a message
/// about the directory rather than about the repository, and spawning a
/// process to learn what `stat` already knows is a subprocess per candidate on
/// a path that runs during a migration of every archived feature at once.
fn is_git_repo(dir: &Path) -> bool {
    dir.is_dir() && git::run(dir, &["rev-parse", "--git-dir"]).ok
}

/// The committer date of one revision, or `None` if git cannot resolve it.
pub(super) fn commit_date(dir: &Path, revision: &str) -> Option<u64> {
    let result = git::run(dir, &["log", "-1", "--format=%ct", revision, "--"]);
    if !result.ok {
        return None;
    }
    result.stdout.trim().parse().ok()
}
