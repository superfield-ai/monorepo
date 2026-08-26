//! The on-disk shape of a plan file, and the conversions between it and
//! `forge_core::types`.
//!
//! These types are deliberately *not* the model types. A plan file holds what
//! a human authored and nothing else: the fifteen authored `Feature` fields,
//! all ten `Group` fields, and the `format_version` that says how to read
//! them. Everything derived — `status`, `branch_sha`, `merge_commit`,
//! `draft`, `mergeable`, `branch_behind`, the claims, all five `ci_*` and both
//! `review_*` — is absent by construction, which is what makes a sync
//! mechanically incapable of rewriting a file a human is editing. There is no
//! flag to forget and no command arm to audit: the field is not in the struct.
//!
//! The one exception, and it is the decision the whole archive rests on: a
//! file under `archive/<YYYY>/<MM>/` carries exactly two extra keys, `outcome`
//! and `completed_at`. Merged-ness and wontfix-ness are the two facts that
//! must survive losing every cache and every git object, because three
//! `SCHEMA_VERSION` wipes have already erased them once each. They live in the
//! path and in those two keys, and nowhere else. Both are
//! `skip_serializing_if = "Option::is_none"`, so an active file never grows
//! them and an archive move stays a move — `plan-archive-completed` asks for
//! "content byte-identical" across it.
//!
//! ## Version dispatch
//!
//! Every entity file declares `format_version`. [`read_feature_file`] and
//! [`read_group_file`] turn that number into one of four outcomes, and the
//! asymmetry between them is the point of criterion 7:
//!
//! - `== 1` — read with the current reader.
//! - `< 1`, or the key absent — read with the [`FeatureFileV0`] ancestor,
//!   whose every key is optional, and upgrade forward. v0 exists from day one
//!   so that the upgrade path has a rung that is actually exercised rather
//!   than an imaginary future one.
//! - `> 1` — read with the current reader *anyway*: unknown keys are ignored,
//!   missing keys default, and the file loads. A version bump never refuses to
//!   load again. What a newer file loses is the right to be rewritten, which
//!   the store enforces by refusing to save while one is present.
//! - `> 1` and unreadable even so — skipped, with the parser's diagnostic
//!   carried out for the caller to print.
//!
//! A file at *our* version that does not parse is not any of those: it is
//! corruption, and it returns `Err`. A partial load followed by a save is how
//! you delete a plan.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize, Serializer};

use crate::db::Database;
use crate::model::{FeatureKind, FeatureStatus, GateVerdict};
use crate::plan::yaml;
use crate::plan::Dormancy;
use crate::types::{CompletionRule, Feature, Group, GroupChild, ParallelGroup};

/// Version of the per-file plan format.
///
/// Distinct from `SCHEMA_VERSION`, which now means only "export envelope
/// version" and stays at 12. This one is stamped into every plan file and is
/// what [`read_feature_file`] dispatches on. Bumping it is an ordinary
/// change: older files upgrade forward, newer files still load.
pub const PLAN_FORMAT_VERSION: u32 = 1;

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
        }
    }
}

impl PlanFile {
    pub fn from_database(db: &Database) -> Self {
        PlanFile {
            format_version: PLAN_FORMAT_VERSION,
            ci_command: db.ci_command.clone(),
            default_branch: db.default_branch.clone(),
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
    pub format_version: u32,
    pub id: String,
    #[serde(serialize_with = "yaml::prose")]
    pub problem: String,
    pub branch_name: String,
    /// `feature` | `dev-scout` | `chore` — the spelling the CLI uses, not the
    /// Rust variant name. A plan file is read by humans; `DevScout` is not.
    pub kind: String,
    pub risk: u8,
    pub spec_quality: Option<String>,
    pub adhoc: bool,
    pub bumped_now: bool,
    pub parallel_safe: bool,
    pub parallel_group: Option<String>,
    pub dependencies: Vec<String>,
    #[serde(serialize_with = "yaml::prose_list")]
    pub acceptance_criteria: Vec<String>,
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
    /// Unix seconds, and the source of the `<YYYY>/<MM>` in the path, so the
    /// two can never disagree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<u64>,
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
    #[serde(default)]
    pub spec_quality: Option<String>,
    #[serde(default)]
    pub adhoc: bool,
    #[serde(default)]
    pub bumped_now: bool,
    #[serde(default)]
    pub parallel_safe: bool,
    #[serde(default)]
    pub parallel_group: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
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
            spec_quality: self.spec_quality,
            adhoc: self.adhoc,
            bumped_now: self.bumped_now,
            parallel_safe: self.parallel_safe,
            parallel_group: self.parallel_group,
            dependencies: self.dependencies,
            acceptance_criteria: self.acceptance_criteria,
            test_plan: self.test_plan,
            agent_handoff: self.agent_handoff,
            expected_touchpoints: self.expected_touchpoints,
            test_surfaces: self.test_surfaces,
            outcome: self.outcome,
            completed_at: self.completed_at,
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
            format_version: PLAN_FORMAT_VERSION,
            id: feature.id.clone(),
            problem: feature.problem.clone(),
            branch_name: feature.branch_name.clone(),
            kind: feature.kind.to_string(),
            risk: feature.risk,
            spec_quality: feature.spec_quality.clone(),
            adhoc: feature.adhoc,
            bumped_now: feature.bumped_now,
            parallel_safe: feature.parallel_safe,
            parallel_group: feature.parallel_group.clone(),
            dependencies: feature.dependencies.clone(),
            acceptance_criteria: feature.acceptance_criteria.clone(),
            test_plan: feature.test_plan.clone(),
            agent_handoff: feature.agent_handoff.clone(),
            expected_touchpoints: feature.expected_touchpoints.clone(),
            test_surfaces: feature.test_surfaces.clone(),
            outcome: outcome.map(|o| o.to_string()),
            completed_at,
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
            test_plan: self.test_plan,
            agent_handoff: self.agent_handoff,
            dependencies: self.dependencies,
            parallel_safe: self.parallel_safe,
            parallel_group: self.parallel_group,
            kind,
            risk: self.risk,
            expected_touchpoints: self.expected_touchpoints,
            test_surfaces: self.test_surfaces,
            adhoc: self.adhoc,
            bumped_now: self.bumped_now,
            spec_quality: self.spec_quality,
            // Derived, and therefore never read from a plan file.
            branch_sha: None,
            merge_commit: None,
            draft: false,
            mergeable: false,
            branch_behind: false,
            claimed_by: None,
            claimed_at: None,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            ci_head_sha: None,
            ci_run_id: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            ci_output: None,
        })
    }

    /// Where this file belongs, relative to the plan checkout.
    pub fn path(&self) -> PathBuf {
        entity_path("features", &self.id, self.completed_at)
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

/// A named subset of a group's features that may run at the same time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParallelGroupFile {
    pub name: String,
    pub feature_ids: Vec<String>,
    /// Dead in the tree today, and written anyway: dropping a field at
    /// migration destroys data that no test would catch. Deleting it is a
    /// one-line follow-up once the model is fair game.
    pub depends_on: Vec<String>,
}

impl ParallelGroupFile {
    fn from_parallel_group(pg: &ParallelGroup) -> Self {
        ParallelGroupFile {
            name: pg.name.clone(),
            feature_ids: pg.feature_ids.clone(),
            depends_on: pg.depends_on.clone(),
        }
    }

    fn into_parallel_group(self) -> ParallelGroup {
        ParallelGroup {
            name: self.name,
            feature_ids: self.feature_ids,
            depends_on: self.depends_on,
        }
    }
}

/// One group, as it is written down: **all ten** `Group` fields.
///
/// All ten, and the count is worth stating: `parallelizable`,
/// `serialization_reason`, `parallel_groups` and `scout_feature_id` each have
/// a live setter command, so omitting any of them destroys real data at
/// migration and no test catches it unless the round-trip fixture populates
/// every one. The round-trip test below populates every one.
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
    pub parallelizable: bool,
    #[serde(serialize_with = "prose_opt")]
    pub serialization_reason: Option<String>,
    pub parallel_groups: Vec<ParallelGroupFile>,
    pub scout_feature_id: Option<String>,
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
    #[serde(default)]
    pub parallelizable: bool,
    #[serde(default)]
    pub serialization_reason: Option<String>,
    #[serde(default)]
    pub parallel_groups: Vec<ParallelGroupFile>,
    #[serde(default)]
    pub scout_feature_id: Option<String>,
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
            parallelizable: self.parallelizable,
            serialization_reason: self.serialization_reason,
            parallel_groups: self.parallel_groups,
            scout_feature_id: self.scout_feature_id,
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
            parallelizable: group.parallelizable,
            serialization_reason: group.serialization_reason.clone(),
            parallel_groups: group
                .parallel_groups
                .iter()
                .map(ParallelGroupFile::from_parallel_group)
                .collect(),
            scout_feature_id: group.scout_feature_id.clone(),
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
            parallelizable: self.parallelizable,
            serialization_reason: self.serialization_reason,
            parallel_groups: self
                .parallel_groups
                .into_iter()
                .map(ParallelGroupFile::into_parallel_group)
                .collect(),
            scout_feature_id: self.scout_feature_id,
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
    #[serde(default)]
    format_version: u32,
}

/// Read one entity file, dispatching on its declared `format_version`.
///
/// The `Err` case is narrow on purpose: it means the file is at a version this
/// binary owns and does not parse, which is corruption. Everything else — an
/// older file, a newer file, a newer file we cannot read — is a value, because
/// a load that returns `Err` refuses the whole store, and a load that returns
/// a *partial* store is how a subsequent save deletes the rest of the plan.
fn read_versioned<V1, V0>(text: &str) -> Result<FileRead<V1>, String>
where
    V1: DeserializeOwned,
    V0: DeserializeOwned + Into<V1>,
{
    let declared = declared_version(text);
    if declared > PLAN_FORMAT_VERSION {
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
    read_versioned::<PlanFile, PlanFileV0>(text)
}

pub fn read_feature_file(text: &str) -> Result<FileRead<FeatureFileV1>, String> {
    read_versioned::<FeatureFileV1, FeatureFileV0>(text)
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
    pub groups: BTreeMap<String, u64>,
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
        let file = FeatureFileV1::from_feature(feature, completed.features.get(id).copied())?;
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
    Ok(out)
}

/// `serialize_with` for an optional prose field — `serialization_reason` is
/// the only one, and it is prose when it is present at all.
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
    use super::*;

    /// A feature with every one of the fifteen authored fields populated, and
    /// every derived field populated too — with values that are *not* the zero
    /// value, so a derived field leaking into the file, or surviving a
    /// round trip, shows up as a difference rather than as a coincidence.
    ///
    /// The prose is deliberately awkward: a multi-line problem statement, a
    /// criterion whose first character is a space (a shape a bare YAML scalar
    /// cannot carry at all), and a one-liner that must stay a one-liner.
    fn populated_feature() -> Feature {
        Feature {
            archived_at: None,
            id: "plan-file-format".to_string(),
            problem: "The plan is one opaque binary blob.\nA diff shows `Binary \
                      files differ`, so nothing about the ledger is reviewable."
                .to_string(),
            branch_name: "feature/plan-file-format".to_string(),
            status: FeatureStatus::Coded,
            acceptance_criteria: vec![
                "The store is a directory of YAML files under its own git repo".to_string(),
                "  indented so the leading space is part of the value".to_string(),
                "Completed features live under archive/<YYYY>/<MM>/,\nand the month \
                 comes from completed_at rather than from the clock"
                    .to_string(),
            ],
            test_plan: vec![
                "cargo test -p forge-core plan::".to_string(),
                "A round trip over a fully populated feature\nis byte-stable both ways".to_string(),
            ],
            agent_handoff: "Start at crates/core/src/plan/yaml.rs.\nThe writer is proven \
                            before the schema is."
                .to_string(),
            dependencies: vec!["derive-merged-from-trunk".to_string()],
            parallel_safe: true,
            parallel_group: Some("e2-storage".to_string()),
            kind: FeatureKind::DevScout,
            risk: 8,
            expected_touchpoints: vec![
                "crates/core/src/db.rs".to_string(),
                "crates/core/src/plan/".to_string(),
            ],
            test_surfaces: vec!["forge-core".to_string(), "forgectl".to_string()],
            adhoc: true,
            bumped_now: true,
            spec_quality: Some("good".to_string()),
            // Derived. None of these may reach a file, and none may come back
            // out of one.
            branch_sha: Some("cafebabe".to_string()),
            merge_commit: Some("deadbeef".to_string()),
            draft: true,
            mergeable: true,
            branch_behind: true,
            claimed_by: Some("session-7".to_string()),
            claimed_at: Some(1_755_820_800),
            ci_checks_green: true,
            ci_tests_collected: 149,
            ci_tests_executed: 149,
            ci_head_sha: Some("cafebabe".to_string()),
            ci_run_id: Some("20260823T141530Z-plan-file-format".to_string()),
            review_verdict: GateVerdict::Pass,
            review_head_sha: Some("cafebabe".to_string()),
            ci_output: Some("test result: ok. 149 passed".to_string()),
        }
    }

    /// A group with all ten fields populated: both `GroupChild` variants, a
    /// nested parallel group, and the four fields §1's layout sketch forgets.
    fn populated_group() -> Group {
        Group {
            archived_at: None,
            id: "e2-storage".to_string(),
            name: "E2 · Storage".to_string(),
            goal: "Make the ledger a reviewable, mergeable git repository.\nEverything \
                   else in E4 is blocked on it."
                .to_string(),
            children: vec![
                GroupChild::Feature("plan-file-format".to_string()),
                GroupChild::Group("e2-storage-followups".to_string()),
                GroupChild::Feature("plan-write-lock".to_string()),
            ],
            depends_on: vec!["e1-model".to_string()],
            completion: CompletionRule::NOfM(2),
            parallelizable: false,
            serialization_reason: Some(
                "Every feature here rewrites db.rs.\nTwo at once is a guaranteed \
                 conflict."
                    .to_string(),
            ),
            parallel_groups: vec![
                ParallelGroup {
                    name: "readers".to_string(),
                    feature_ids: vec!["plan-file-format".to_string()],
                    depends_on: vec![],
                },
                ParallelGroup {
                    name: "writers".to_string(),
                    feature_ids: vec![
                        "plan-write-lock".to_string(),
                        "plan-merge-driver".to_string(),
                    ],
                    depends_on: vec!["readers".to_string()],
                },
            ],
            scout_feature_id: Some("plan-file-format".to_string()),
        }
    }

    /// Round trip in both directions: the file renders, parses back to the
    /// same file, re-renders to the same bytes, and converts to a `Feature`
    /// that projects back to the same file again.
    #[test]
    fn a_fully_populated_feature_round_trips() {
        let feature = populated_feature();
        let file = FeatureFileV1::from_feature(&feature, None).unwrap();

        let text = yaml::emit(&file).unwrap();
        let parsed = match read_feature_file(&text).unwrap() {
            FileRead::Current(f) => f,
            other => panic!("a file we just wrote must read as current: {:?}", other),
        };
        assert_eq!(parsed, file, "value-equal after a parse");
        assert_eq!(
            yaml::emit(&parsed).unwrap(),
            text,
            "byte-stable after a parse"
        );

        // And back through the model. Every authored field survives; the
        // derived ones are gone, which is the point.
        let back = parsed.into_feature("plan-file-format").unwrap();
        assert_eq!(back.problem, feature.problem);
        assert_eq!(back.acceptance_criteria, feature.acceptance_criteria);
        assert_eq!(back.test_plan, feature.test_plan);
        assert_eq!(back.agent_handoff, feature.agent_handoff);
        assert_eq!(back.kind, feature.kind);
        assert_eq!(back.risk, feature.risk);
        assert_eq!(back.spec_quality, feature.spec_quality);
        assert_eq!(back.adhoc, feature.adhoc);
        assert_eq!(back.bumped_now, feature.bumped_now);
        assert_eq!(back.parallel_safe, feature.parallel_safe);
        assert_eq!(back.parallel_group, feature.parallel_group);
        assert_eq!(back.dependencies, feature.dependencies);
        assert_eq!(back.expected_touchpoints, feature.expected_touchpoints);
        assert_eq!(back.test_surfaces, feature.test_surfaces);
        assert_eq!(back.branch_name, feature.branch_name);
        assert_eq!(
            FeatureFileV1::from_feature(&back, None).unwrap(),
            file,
            "the model round trip is lossless for everything a file carries"
        );

        // The prose rules reached the file rather than stopping at the helper.
        assert!(text.contains("problem: |-"), "{}", text);
        assert!(
            text.contains("- '  indented so the leading space is part of the value'"),
            "a leading space must survive, quoted:\n{}",
            text
        );
        assert!(
            text.contains("- 'cargo test -p forge-core plan::'"),
            "a one-line criterion must stay one line:\n{}",
            text
        );
    }

    #[test]
    fn a_fully_populated_group_round_trips() {
        let group = populated_group();
        let file = GroupFileV1::from_group(&group, None);

        let text = yaml::emit(&file).unwrap();
        let parsed = match read_group_file(&text).unwrap() {
            FileRead::Current(g) => g,
            other => panic!("a file we just wrote must read as current: {:?}", other),
        };
        assert_eq!(parsed, file, "value-equal after a parse");
        assert_eq!(
            yaml::emit(&parsed).unwrap(),
            text,
            "byte-stable after a parse"
        );

        let back = parsed.into_group("e2-storage").unwrap();
        assert_eq!(back.name, group.name);
        assert_eq!(back.goal, group.goal);
        assert_eq!(back.children, group.children, "both child variants");
        assert_eq!(back.depends_on, group.depends_on);
        assert_eq!(back.completion, group.completion);
        assert_eq!(back.parallelizable, group.parallelizable);
        assert_eq!(back.serialization_reason, group.serialization_reason);
        assert_eq!(back.scout_feature_id, group.scout_feature_id);
        assert_eq!(back.parallel_groups.len(), 2);
        assert_eq!(back.parallel_groups[1].name, "writers");
        assert_eq!(
            back.parallel_groups[1].feature_ids,
            group.parallel_groups[1].feature_ids
        );
        assert_eq!(
            back.parallel_groups[1].depends_on, group.parallel_groups[1].depends_on,
            "ParallelGroup.depends_on is dead in the tree and still written"
        );
        assert_eq!(GroupFileV1::from_group(&back, None), file);

        // The shape of the two nested structures, pinned: a child is a
        // two-key row rather than a Rust variant name, the completion rule is
        // the CLI's own vocabulary, and an empty list is `[]` rather than a
        // bare key that reads back as null.
        assert!(
            text.contains("children:\n- kind: 'feature'\n  id: 'plan-file-format'\n"),
            "{}",
            text
        );
        assert!(
            text.contains("- kind: 'group'\n  id: 'e2-storage-followups'\n"),
            "{}",
            text
        );
        assert!(
            text.contains("completion:\n  rule: 'n-of-m'\n  count: 2\n"),
            "{}",
            text
        );
        assert!(text.contains("depends_on: []\n"), "{}", text);
        assert!(text.contains("serialization_reason: |-\n"), "{}", text);
    }

    /// An absent optional is written as `null` and read back as `None`.
    ///
    /// Worth its own test because the alternative — skipping the key — would
    /// make a plan file's key set depend on its values, so two features would
    /// stop being comparable in a diff and a hand-editor would have to know
    /// which keys are legal. Only the two archive keys are ever skipped.
    #[test]
    fn an_absent_optional_renders_as_null_and_reads_back() {
        let mut feature = populated_feature();
        feature.parallel_group = None;
        feature.spec_quality = None;
        let text = yaml::emit(&FeatureFileV1::from_feature(&feature, None).unwrap()).unwrap();
        assert!(text.contains("\nparallel_group: null\n"), "{}", text);
        assert!(text.contains("\nspec_quality: null\n"), "{}", text);
        assert!(
            !text.contains("\noutcome:"),
            "an active file has no outcome: {}",
            text
        );
        assert!(!text.contains("\ncompleted_at:"), "{}", text);
        let back = match read_feature_file(&text).unwrap() {
            FileRead::Current(f) => f.into_feature("plan-file-format").unwrap(),
            other => panic!("{:?}", other),
        };
        assert_eq!(back.parallel_group, None);
        assert_eq!(back.spec_quality, None);

        let mut group = populated_group();
        group.serialization_reason = None;
        group.scout_feature_id = None;
        let text = yaml::emit(&GroupFileV1::from_group(&group, None)).unwrap();
        assert!(text.contains("\nserialization_reason: null\n"), "{}", text);
        assert!(text.contains("\nscout_feature_id: null\n"), "{}", text);
        let back = match read_group_file(&text).unwrap() {
            FileRead::Current(g) => g.into_group("e2-storage").unwrap(),
            other => panic!("{:?}", other),
        };
        assert_eq!(back.serialization_reason, None);
        assert_eq!(back.scout_feature_id, None);
    }

    /// The rendered file, pinned byte for byte.
    ///
    /// This is the test that notices a reordered key, a changed quoting rule
    /// or an upstream emitter default moving — none of which any round-trip
    /// test can see, because a round trip is happy with any format that is
    /// self-consistent. The fixture is checked in and is meant to be read: if
    /// this fails and the new output is genuinely better, update the fixture
    /// in the same commit and the diff shows exactly what changed about the
    /// ledger's shape.
    #[test]
    fn a_rendered_feature_matches_the_golden_file() {
        let file = FeatureFileV1::from_feature(&populated_feature(), None).unwrap();
        let golden = include_str!("fixtures/golden-feature.yaml");
        assert_eq!(
            yaml::emit(&file).unwrap(),
            golden,
            "the rendered feature file no longer matches \
             crates/core/src/plan/fixtures/golden-feature.yaml"
        );
        assert_eq!(file.path(), PathBuf::from("features/plan-file-format.yaml"));
    }

    /// Determinism, which is load-bearing rather than tidy: `save()` diffs the
    /// render against the bytes on disk, so a `HashMap` iteration order
    /// leaking into the output would make every invocation find differences
    /// and commit churn over files someone may be mid-edit.
    #[test]
    fn rendering_the_same_database_twice_is_byte_identical() {
        let mut db = Database::new();
        db.ci_command = "cargo test --workspace".to_string();
        db.default_branch = "main".to_string();
        // Enough entities that a HashMap's iteration order is genuinely
        // unspecified, and ids whose insertion order is not their sort order.
        for n in 0..24 {
            let mut f = populated_feature();
            f.id = format!("feature-{:02}", (n * 7) % 24);
            f.branch_name = format!("feature/{}", f.id);
            db.add_feature(f);
        }
        for n in 0..8 {
            let mut g = populated_group();
            g.id = format!("group-{:02}", (n * 3) % 8);
            db.add_group(g);
        }
        let completed = CompletedAt::default();

        let dormant = Dormancy::default();
        let first = render(&db, &completed, &dormant).unwrap();
        let second = render(&db, &completed, &dormant).unwrap();
        assert_eq!(
            first, second,
            "the same database must render the same bytes"
        );
        assert_eq!(
            first.len(),
            24 + 8 + 2,
            "plan.yaml, .gitattributes, 24 features, 8 groups"
        );
        assert!(first.contains_key(&PathBuf::from("plan.yaml")));
        assert!(first.contains_key(&PathBuf::from(".gitattributes")));
        assert!(first.contains_key(&PathBuf::from("features/feature-07.yaml")));
        assert!(first.contains_key(&PathBuf::from("groups/group-03.yaml")));
    }

    /// An archived file is the active file plus exactly two keys, and it sits
    /// in the month its `completed_at` names — the two can never disagree
    /// because the path is computed from the key.
    #[test]
    fn an_archived_file_adds_exactly_two_keys() {
        let mut feature = populated_feature();
        feature.status = FeatureStatus::Merged;

        let active = yaml::emit(&FeatureFileV1::from_feature(&feature, None).unwrap()).unwrap();
        let file = FeatureFileV1::from_feature(&feature, Some(1_755_820_800)).unwrap();
        let archived = yaml::emit(&file).unwrap();

        assert_eq!(
            file.path(),
            PathBuf::from("archive/2025/08/features/plan-file-format.yaml")
        );
        assert_eq!(
            archived,
            format!("{}outcome: 'merged'\ncompleted_at: 1755820800\n", active),
            "an archive move must add exactly `outcome` and `completed_at`"
        );

        // And the outcome is what carries merged-ness back, since nothing else
        // in the file does.
        let back = file.into_feature("plan-file-format").unwrap();
        assert_eq!(back.status, FeatureStatus::Merged);

        let mut wontfix = populated_feature();
        wontfix.status = FeatureStatus::Wontfix;
        let file = FeatureFileV1::from_feature(&wontfix, Some(1_767_225_600)).unwrap();
        assert_eq!(file.outcome.as_deref(), Some("wontfix"));
        assert_eq!(
            file.path(),
            PathBuf::from("archive/2026/01/features/plan-file-format.yaml")
        );
        assert_eq!(
            file.into_feature("plan-file-format").unwrap().status,
            FeatureStatus::Wontfix
        );

        // A group has no status of its own; being archived is its outcome.
        let group = GroupFileV1::from_group(&populated_group(), Some(1_755_820_800));
        assert_eq!(group.outcome.as_deref(), Some("merged"));
        assert_eq!(
            group.path(),
            PathBuf::from("archive/2025/08/groups/e2-storage.yaml")
        );
    }

    /// Archiving a feature that is not done is refused rather than written:
    /// a file in the archive with no outcome comes back from the next load as
    /// `Proposed`, which is the exact shape of the three wipes.
    #[test]
    fn a_feature_that_is_not_done_cannot_be_archived() {
        let feature = populated_feature(); // Coded
        let err = FeatureFileV1::from_feature(&feature, Some(1_755_820_800)).unwrap_err();
        assert!(err.contains("cannot be archived"), "{}", err);
        assert!(err.contains("coded"), "{}", err);
    }

    #[test]
    fn utc_year_month_is_exact_at_the_awkward_days() {
        assert_eq!(utc_year_month(0), (1970, 1));
        // 2024-02-29T23:59:59Z — a leap day, and the last second of it.
        assert_eq!(utc_year_month(1_709_251_199), (2024, 2));
        // 2024-03-01T00:00:00Z — the following second.
        assert_eq!(utc_year_month(1_709_251_200), (2024, 3));
        // 2025-12-31T23:59:59Z and the new year one second later.
        assert_eq!(utc_year_month(1_767_225_599), (2025, 12));
        assert_eq!(utc_year_month(1_767_225_600), (2026, 1));
    }

    /// The day component the CI log layout partitions on, at the same days the
    /// month test picks — plus the round trip, because a partition directory
    /// name is turned back into a timestamp every time retention decides
    /// whether that day is past the horizon.
    #[test]
    fn utc_year_month_day_is_exact_at_the_awkward_days() {
        assert_eq!(utc_year_month_day(0), (1970, 1, 1));
        // 2024-02-29T23:59:59Z — a leap day, and the last second of it.
        assert_eq!(utc_year_month_day(1_709_251_199), (2024, 2, 29));
        // 2024-03-01T00:00:00Z — the following second.
        assert_eq!(utc_year_month_day(1_709_251_200), (2024, 3, 1));
        // 2025-12-31T23:59:59Z and the new year one second later.
        assert_eq!(utc_year_month_day(1_767_225_599), (2025, 12, 31));
        assert_eq!(utc_year_month_day(1_767_225_600), (2026, 1, 1));
    }

    /// A year out of any calendar's reach comes from a *directory name*, not
    /// from a date: `logs/ci/<YYYY>/<MM>/<DD>` is a path anybody can create,
    /// and the era multiplication used to overflow on it — a panic in a debug
    /// build, and in release a wrap to a timestamp near zero, which reads as
    /// "older than every horizon" to the code deciding what to delete.
    #[test]
    fn day_start_saturates_rather_than_overflowing_on_an_impossible_year() {
        assert_eq!(day_start(i64::MAX, 1, 1), u64::MAX);
        assert_eq!(day_start(i64::MIN, 12, 31), 0);
        // A year before the epoch has no place in an archive or a log root, so
        // it clamps rather than going negative.
        assert_eq!(day_start(-5, 1, 1), 0);
        assert_eq!(day_start(1969, 12, 31), 0);
        assert_eq!(day_start(1970, 1, 1), 0);
    }

    /// `day_start` is the inverse of `utc_year_month_day`, and the two meet on
    /// every day of a leap year and of the year after it — a partition whose
    /// name did not survive the round trip would be pruned as some other day.
    #[test]
    fn day_start_round_trips_through_every_day_of_two_years() {
        // 2024-01-01T00:00:00Z, chosen so the walk crosses a leap day, a
        // month end and a year end without a calendar to consult.
        let mut at = 1_704_067_200;
        let end = at + 731 * 86_400;
        while at < end {
            let (year, month, day) = utc_year_month_day(at);
            assert_eq!(
                day_start(year, month, day),
                at,
                "{:04}-{:02}-{:02} did not round trip",
                year,
                month,
                day
            );
            at += 86_400;
        }
    }

    /// `month_start` is `day_start` on the first of the month, and the month
    /// helpers still answer what they answered before the day was extracted
    /// out of them.
    #[test]
    fn month_start_is_the_first_day_of_its_month() {
        assert_eq!(month_start(2024, 2), day_start(2024, 2, 1));
        assert_eq!(utc_year_month(month_start(2024, 2)), (2024, 2));
        assert_eq!(utc_year_month_day(month_start(2026, 1)), (2026, 1, 1));
        // Before the epoch there is nothing to name, and both clamp alike.
        assert_eq!(day_start(1969, 12, 31), 0);
    }

    /// No derived field appears in a plan file, in either direction. Grepping
    /// the rendered bytes is a blunt instrument and that is why it is used:
    /// it fails if someone adds a key to the struct, and it fails for a key
    /// nobody thought to write an assertion about.
    #[test]
    fn no_derived_field_reaches_a_plan_file() {
        let mut feature = populated_feature();
        feature.status = FeatureStatus::Merged;
        let text = yaml::emit(&FeatureFileV1::from_feature(&feature, Some(1_755_820_800)).unwrap())
            .unwrap();
        for derived in [
            "status:",
            "branch_sha",
            "merge_commit",
            "draft",
            "mergeable",
            "branch_behind",
            "claimed_by",
            "claimed_at",
            "ci_",
            "review_",
            "cafebabe",
            "deadbeef",
            "session-7",
        ] {
            assert!(
                !text.contains(derived),
                "derived state '{}' reached a plan file:\n{}",
                derived,
                text
            );
        }

        // The other direction: a file cannot put derived state back.
        let back = FeatureFileV1::from_feature(&feature, None)
            .unwrap()
            .into_feature("plan-file-format")
            .unwrap();
        assert_eq!(back.branch_sha, None);
        assert_eq!(back.merge_commit, None);
        assert!(!back.draft);
        assert!(!back.mergeable);
        assert!(!back.branch_behind);
        assert_eq!(back.claimed_by, None);
        assert_eq!(back.claimed_at, None);
        assert!(!back.ci_checks_green);
        assert_eq!(back.ci_tests_collected, 0);
        assert_eq!(back.ci_tests_executed, 0);
        assert_eq!(back.ci_head_sha, None);
        assert_eq!(back.ci_run_id, None);
        assert_eq!(back.review_verdict, GateVerdict::None);
        assert_eq!(back.review_head_sha, None);
        assert_eq!(back.ci_output, None);
        assert_eq!(
            back.status,
            FeatureStatus::Proposed,
            "an active file says nothing about status; recompute_status does"
        );
    }

    /// A body `id` that disagrees with the file name is a hard error, not a
    /// silent rename: the feature would come back under a new id and every
    /// `dependencies` entry naming the old one would dangle.
    #[test]
    fn a_body_id_that_disagrees_with_the_file_name_is_refused() {
        let file = FeatureFileV1::from_feature(&populated_feature(), None).unwrap();
        let err = file.into_feature("plan-file-formatt").unwrap_err();
        assert!(err.contains("plan-file-formatt"), "{}", err);
        assert!(err.contains("plan-file-format'"), "{}", err);
        assert!(err.contains("must agree"), "{}", err);

        let group = GroupFileV1::from_group(&populated_group(), None);
        let err = group.into_group("e2-store").unwrap_err();
        assert!(err.contains("e2-store"), "{}", err);
        assert!(err.contains("must agree"), "{}", err);
    }

    /// A hand-written file with no `format_version` is the v0 ancestor: it
    /// loads, every absent key defaults, and what comes out is stamped at the
    /// current version so the next save writes it forward.
    #[test]
    fn a_v0_feature_file_upgrades_forward() {
        let text = "id: 'old-feature'\n\
                    problem: 'written before format_version existed'\n\
                    branch_name: 'feature/old-feature'\n\
                    risk: 3\n";
        let file = match read_feature_file(text).unwrap() {
            FileRead::Upgraded(f) => f,
            other => panic!("a file with no format_version is v0: {:?}", other),
        };
        assert_eq!(file.format_version, PLAN_FORMAT_VERSION);
        assert_eq!(file.kind, "feature", "a missing kind defaults, not errors");
        assert!(file.acceptance_criteria.is_empty());
        assert_eq!(file.spec_quality, None);
        assert!(!file.adhoc);
        let feature = file.into_feature("old-feature").unwrap();
        assert_eq!(feature.kind, FeatureKind::Feature);
        assert_eq!(feature.risk, 3);

        // Same for a group, whose missing completion rule takes the default
        // every group created by `add_group_simple` already has.
        let text = "format_version: 0\nid: 'old-group'\nname: 'Old'\n";
        let file = match read_group_file(text).unwrap() {
            FileRead::Upgraded(g) => g,
            other => panic!("format_version 0 is v0: {:?}", other),
        };
        assert_eq!(file.format_version, PLAN_FORMAT_VERSION);
        let group = file.into_group("old-group").unwrap();
        assert_eq!(group.completion, CompletionRule::AllChildrenDone);
        assert!(group.children.is_empty());
        assert!(group.parallel_groups.is_empty());
    }

    /// A newer file loads. That is criterion 7 in one test: a version bump
    /// never refuses to load again — unknown keys are ignored and missing ones
    /// default. What a newer file loses is only the right to be rewritten,
    /// which the store enforces elsewhere by refusing to save.
    #[test]
    fn a_newer_feature_file_still_loads() {
        let mut text =
            yaml::emit(&FeatureFileV1::from_feature(&populated_feature(), None).unwrap())
                .unwrap()
                .replace("format_version: 1", "format_version: 99");
        text.push_str("owner: 'someone'\nblast_radius: 4\n");

        match read_feature_file(&text).unwrap() {
            FileRead::Newer {
                file,
                format_version,
            } => {
                assert_eq!(format_version, 99);
                assert_eq!(file.id, "plan-file-format");
                assert_eq!(file.risk, 8);
            }
            other => panic!("a newer file must load: {:?}", other),
        }
    }

    /// A newer file the current reader cannot make sense of is skipped with
    /// its diagnostic, not refused — one unreadable future file must not take
    /// the whole plan down with it.
    #[test]
    fn a_newer_file_that_cannot_be_read_is_skipped_with_its_diagnostic() {
        let text = "format_version: 99\nid: 'x'\nrisk: 'not a number'\n";
        match read_feature_file(text).unwrap() {
            FileRead::Unreadable {
                format_version,
                diagnostic,
            } => {
                assert_eq!(format_version, 99);
                assert!(
                    diagnostic.contains("-->") && diagnostic.contains('^'),
                    "the caret diagnostic must survive verbatim:\n{}",
                    diagnostic
                );
            }
            other => panic!("an unreadable future file is skipped: {:?}", other),
        }
    }

    /// A newer file whose *syntax* this reader refuses is skipped, not refused.
    ///
    /// The reader options are deliberately stricter than YAML itself — merge
    /// keys are an error, duplicate keys are an error, aliases are bounded,
    /// `yes` is not a boolean — and a v2 writer is under no obligation to
    /// avoid any of that. Probing the version with those same strict options
    /// meant a newer file using one of them never got as far as being
    /// recognised as newer: the probe returned `Err`, the load refused, and
    /// the whole plan — every untouched feature in it — became unreadable
    /// until somebody hand-edited the store. That is criterion 7 broken by
    /// exactly the case it was written for, so the version has to be
    /// established before the file is judged.
    #[test]
    fn a_newer_file_this_reader_calls_bad_syntax_is_still_recognised_as_newer() {
        let text = "format_version: 99\nid: 'x'\ndefaults: &d\n  a: 'x'\nextra:\n  <<: *d\n";
        // The strict reader must genuinely refuse this, or the test proves
        // nothing about the probe.
        assert!(
            yaml::parse::<FeatureFileV1>(text).is_err(),
            "the pinned reader is supposed to reject a merge key"
        );

        match read_feature_file(text).unwrap() {
            FileRead::Unreadable {
                format_version,
                diagnostic,
            } => {
                assert_eq!(format_version, 99);
                assert!(!diagnostic.is_empty());
            }
            other => panic!("a newer file must never take the plan down: {:?}", other),
        }

        // The same file at a version this build owns is corruption, and still
        // refuses. "Skip it" is a licence a newer version earns, not one that
        // bad syntax earns.
        let ours = text.replace("format_version: 99", "format_version: 1");
        assert!(
            read_feature_file(&ours).is_err(),
            "a merge key at our own version is corruption, not a skip"
        );
    }

    /// Corruption at a version we own is the one case that returns `Err`, so
    /// the whole load refuses rather than handing back a partial plan that the
    /// next save would write out as the truth.
    #[test]
    fn a_corrupt_file_at_our_own_version_is_an_error() {
        let err = read_feature_file("format_version: 1\nid: 'x'\nrisk: [1, 2\n").unwrap_err();
        assert!(
            err.contains("-->") && err.contains('^'),
            "the caret diagnostic must survive verbatim:\n{}",
            err
        );
    }

    #[test]
    fn plan_yaml_round_trips_and_tolerates_an_ancestor() {
        let mut db = Database::new();
        db.ci_command = "cargo test --workspace".to_string();
        db.default_branch = "trunk".to_string();
        let text = yaml::emit(&PlanFile::from_database(&db)).unwrap();
        assert_eq!(
            text,
            "format_version: 1\nci_command: 'cargo test --workspace'\ndefault_branch: 'trunk'\n"
        );

        let mut back = Database::new();
        match read_plan_file(&text).unwrap() {
            FileRead::Current(p) => p.apply(&mut back),
            other => panic!("{:?}", other),
        }
        assert_eq!(back.ci_command, db.ci_command);
        assert_eq!(back.default_branch, db.default_branch);

        // An ancestor with neither key set means "unset", which is what an
        // absent plan.yaml means too — so `effective_default_branch` still
        // answers "main".
        let mut empty = Database::new();
        match read_plan_file("ci_command: 'make'\n").unwrap() {
            FileRead::Upgraded(p) => p.apply(&mut empty),
            other => panic!("{:?}", other),
        }
        assert_eq!(empty.ci_command, "make");
        assert_eq!(empty.effective_default_branch(), "main");
    }

    /// The completion rule survives all three shapes, and `n-of-m` without an
    /// `n` is refused rather than silently becoming "all".
    #[test]
    fn completion_rules_round_trip() {
        for rule in [
            CompletionRule::AllChildrenDone,
            CompletionRule::AnyChildDone,
            CompletionRule::NOfM(3),
        ] {
            let spec = CompletionSpec::from_rule(rule);
            assert_eq!(spec.clone().into_rule().unwrap(), rule);
            assert_eq!(
                spec.count.is_some(),
                matches!(rule, CompletionRule::NOfM(_))
            );
        }
        let err = CompletionSpec {
            rule: "n-of-m".to_string(),
            count: None,
        }
        .into_rule()
        .unwrap_err();
        assert!(err.contains("needs a `count`"), "{}", err);
        let err = CompletionSpec {
            rule: "most".to_string(),
            count: None,
        }
        .into_rule()
        .unwrap_err();
        assert!(err.contains("unknown completion rule"), "{}", err);
    }

    #[test]
    fn an_unknown_child_kind_is_refused() {
        let file = GroupFileV1 {
            children: vec![ChildRef {
                kind: "release".to_string(),
                id: "x".to_string(),
            }],
            ..GroupFileV1::from_group(&populated_group(), None)
        };
        let err = file.into_group("e2-storage").unwrap_err();
        assert!(err.contains("unknown child kind: release"), "{}", err);
    }

    /// The id charset, pinned from both directions.
    ///
    /// The accepting half matters as much as the rejecting half: every id in
    /// the live 77-entity ledger is kebab-case, and a rule tightened past that
    /// would refuse to save the real plan.
    #[test]
    fn an_entity_id_must_be_one_ordinary_file_name() {
        for good in [
            "plan-file-format",
            "e2-storage",
            "a",
            "v1.2",
            "under_score",
            "9lives",
        ] {
            validate_entity_id("feature", good)
                .unwrap_or_else(|e| panic!("'{good}' should be a usable id: {e}"));
        }
        for bad in [
            "",
            ".",
            "..",
            "../../pwned",
            "sub/nested",
            "back\\slash",
            ".hidden",
            "-flag",
            "with space",
            "quote'd",
            "new\nline",
        ] {
            assert!(
                validate_entity_id("feature", bad).is_err(),
                "'{bad}' must not be a usable id"
            );
        }
    }
}
