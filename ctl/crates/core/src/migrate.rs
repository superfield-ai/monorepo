//! Read-only preview of the migration from group-based scheduling
//! (`Group.depends_on`, leaf-group order, bumps) to explicit
//! `Feature::priority_rank` values plus milestone barriers.
//!
//! Nothing here writes. [`preview`] takes a loaded [`Database`], asks the
//! *actual* legacy selector (`crate::dag`) what it would do, computes a
//! proposed plan, and then replays both — the plan as it is and the plan as
//! it would be — through the same selector functions over simulated
//! completion sequences, reporting every point where they disagree.
//!
//! The order being preserved is the legacy selector's: bump, rank, then the
//! legacy plan score (leaf-group position times ten plus risk), then id.
//! forgectl's selectors dropped that score with
//! `workctl-dev-queue-from-forgectl-scores` and now list by bump, rank and
//! id, so this module keeps a private copy of it ([`legacy_plan_score`],
//! [`legacy_ordered`]): it previews the legacy selector by definition, and
//! its proposed ranks must not change because the selector moved on. See
//! `docs/code-reivew/20260917-134455-astra/05-groups-priority-and-migration.md`,
//! "Migration without priority loss".
//!
//! What the proposal does and does not translate:
//!
//! - every open feature gets a unique rank, `RANK_GAP` apart, in the legacy
//!   tie-break order *with bumps ignored* — a bump is transient and stays a
//!   bump; baking it into a rank would outlive the operator's intent;
//! - a `Group.depends_on` edge whose target (and every group nested under it)
//!   completes on `all` becomes one barrier per target group, prerequisites
//!   frozen to that group's descendant features at preview time, listed by
//!   the dependent group's *direct* feature children — which is exactly the
//!   set the legacy gate held back (`dag::group_deps_clear` reads only the
//!   direct parent);
//! - an edge whose target completes on `any` or `n-of-m` is kept as a named
//!   *legacy* barrier with a diagnostic and is left in force as a group
//!   dependency in the simulation. It is never rewritten as all-complete;
//! - a feature listed directly by more than one group has no unique legacy
//!   behaviour to preserve (`dag::direct_parent` picks one by `HashMap`
//!   order), so it receives the union of its parents' gates and a diagnostic
//!   that must carry a recorded resolution before any divergence it causes
//!   counts as acknowledged.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::barrier::{Barrier, Gated};
use crate::dag;
use crate::model::FeatureStatus;
use crate::plan::schema;
use crate::types::{CompletionRule, Feature, Group, GroupChild, SelectRecord};
use crate::Database;

/// The spacing between consecutive proposed ranks, so an ordinary later move
/// fits between two neighbours without a renumber.
pub const RANK_GAP: i64 = 10;

/// Legacy plan order for a feature that belongs to no group: far past any
/// real group index, so ungrouped work sorted last.
const LEGACY_UNGROUPED_ORDER: u32 = 99;

/// The legacy plan score, kept here and nowhere else: earlier leaf group
/// wins, risk breaks ties within a group, ungrouped work last. `u32`, since
/// at 26 leaf groups `order * 10` passes 255.
fn legacy_plan_score(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
    sorted_leaf_ids: &[&str],
    feature_id: &str,
) -> Option<u32> {
    let f = features.get(feature_id)?;
    let group_order = sorted_leaf_ids
        .iter()
        .position(|gid| {
            groups.get(*gid).is_some_and(|g| {
                g.children
                    .contains(&GroupChild::Feature(feature_id.to_string()))
            })
        })
        .map(|p| p as u32)
        .unwrap_or(LEGACY_UNGROUPED_ORDER);
    Some(group_order * 10 + f.risk as u32)
}

/// The legacy comparator: bump first, rank ascending, legacy plan score
/// ascending, id ascending.
fn legacy_cmp(a: &OrderEntry, b: &OrderEntry) -> std::cmp::Ordering {
    b.bumped
        .cmp(&a.bumped)
        .then_with(|| a.priority_rank.cmp(&b.priority_rank))
        .then_with(|| a.plan_order.cmp(&b.plan_order))
        .then_with(|| a.id.cmp(&b.id))
}

/// `ids` as legacy order entries, sorted by [`legacy_cmp`].
fn legacy_entries(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
    ids: impl IntoIterator<Item = String>,
) -> Vec<OrderEntry> {
    let sorted_leaf_ids = dag::sorted_leaf_group_ids(features, groups);
    let mut entries: Vec<OrderEntry> = ids
        .into_iter()
        .filter_map(|id| {
            let f = features.get(&id)?;
            let plan_order = legacy_plan_score(features, groups, &sorted_leaf_ids, &id)?;
            Some(OrderEntry {
                groups: direct_parents(groups, &id),
                bumped: f.bumped_now,
                priority_rank: f.priority_rank,
                plan_order,
                id,
            })
        })
        .collect();
    entries.sort_by(legacy_cmp);
    entries
}

/// The legacy selector's pick order over the ready set the current selector
/// computes: eligibility is unchanged, only the order is the legacy one.
fn legacy_ordered(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
    eligible: Vec<String>,
) -> Vec<String> {
    legacy_entries(features, groups, eligible)
        .into_iter()
        .map(|e| e.id)
        .collect()
}

/// The legacy wave over an ordered list, the rule `dag::select_batch` has
/// always used: every bumped feature or else the head, then the next ones in
/// order until the wave holds `max_speculative + 1`.
fn wave_of(
    features: &HashMap<String, Feature>,
    ordered: &[String],
    max_speculative: usize,
) -> Vec<String> {
    let bumped = ordered
        .iter()
        .take_while(|id| features.get(*id).is_some_and(|f| f.bumped_now))
        .count();
    let mut wave: Vec<String> = ordered[..bumped.max(1).min(ordered.len())].to_vec();
    for id in ordered {
        if wave.len() > max_speculative {
            break;
        }
        if !wave.contains(id) {
            wave.push(id.clone());
        }
    }
    wave
}

/// What the caller wants simulated and what it has already acknowledged.
#[derive(Debug, Clone, Default)]
pub struct PreviewOptions {
    /// How many legacy picks to complete in sequence. `None` runs until the
    /// legacy selector has nothing left to pick.
    pub steps: Option<usize>,
    /// `select-batch`'s `max_speculative`; `tick` and `show-plan` use 2.
    pub max_speculative: usize,
    /// Diagnostic id → the resolution an operator recorded for it.
    pub resolutions: BTreeMap<String, String>,
    /// The plan commit the database was read at, when known.
    pub source_commit: Option<String>,
}

/// One open feature's place in the legacy total order and the inputs that
/// put it there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderEntry {
    pub id: String,
    pub bumped: bool,
    pub priority_rank: i64,
    pub plan_order: u32,
    /// Every group that lists the feature directly, sorted. More than one is
    /// an ambiguity (see [`Ambiguity`]).
    pub groups: Vec<String>,
}

/// One `Group.depends_on` edge as the legacy selector enforces it right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupGate {
    pub group: String,
    pub depends_on: String,
    /// `all-complete`, or the legacy rule(s) that make it something else.
    pub rule: String,
    pub complete: bool,
    /// Open descendant features of the target group.
    pub open_prerequisites: Vec<String>,
    /// The open features the gate holds back: the group's direct children.
    pub gated_features: Vec<String>,
}

/// What forgectl reports about a feature running beside other work. Nothing
/// here keeps it out of a wave: `depends_on` is the only ordering, and an
/// integrator applies its own file policy to the report (owner decisions of
/// 12 November 2026, `ctl/docs/decisions.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConcurrencyNote {
    pub feature: String,
    pub declares_touchpoints: bool,
}

/// A feature listed directly by more than one group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ambiguity {
    pub feature: String,
    pub parents: Vec<String>,
    /// Parent → the groups that parent is blocked on right now.
    pub blockers_by_parent: BTreeMap<String, Vec<String>>,
}

/// Everything the legacy selector is enforcing on the plan as loaded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyEnumeration {
    pub order: Vec<OrderEntry>,
    pub group_gates: Vec<GroupGate>,
    /// Feature → its open dependency ids.
    pub open_dependencies: BTreeMap<String, Vec<String>>,
    /// Feature → the barriers it already waits on that are open.
    pub open_barriers: BTreeMap<String, Vec<String>>,
    pub bumped: Vec<String>,
    pub concurrency: Vec<ConcurrencyNote>,
    pub ambiguities: Vec<Ambiguity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankAssignment {
    pub id: String,
    pub rank: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedBarrier {
    pub id: String,
    pub name: String,
    /// `all-complete`, or `legacy:<rule>` for a gate the operator must
    /// replace by hand.
    pub condition: String,
    pub source_group: String,
    pub prerequisites: BTreeSet<String>,
    pub dependents: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    pub ranks: Vec<RankAssignment>,
    pub barriers: Vec<ProposedBarrier>,
    /// Feature → the proposed barrier ids it will list.
    pub feature_barriers: BTreeMap<String, Vec<String>>,
    /// `Group.depends_on` edges the proposal removes, as `group -> target`.
    pub retired_group_dependencies: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Severity {
    Info,
    RequiresResolution,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub id: String,
    pub severity: Severity,
    pub features: Vec<String>,
    pub message: String,
    /// The recorded resolution, when the caller supplied one.
    pub resolution: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// `dag::ready_features`, sorted: dependency-ready, claim-blind.
    pub ready: Vec<String>,
    /// The pick order: the legacy selector's on the legacy side,
    /// `dag::ready_ordered` on the proposed side.
    pub order: Vec<String>,
    /// The wave, by the same split.
    pub wave: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DivergenceKind {
    ReadySet,
    PickOrder,
    Wave,
}

impl DivergenceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DivergenceKind::ReadySet => "ready set",
            DivergenceKind::PickOrder => "pick order",
            DivergenceKind::Wave => "select-batch wave",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Divergence {
    pub step: usize,
    pub kind: DivergenceKind,
    pub legacy: Vec<String>,
    pub proposed: Vec<String>,
    /// The features the two answers disagree about.
    pub features: Vec<String>,
    /// Diagnostics with a recorded resolution that account for every
    /// feature above. Empty means unacknowledged.
    pub covered_by: Vec<String>,
}

impl Divergence {
    pub fn is_covered(&self) -> bool {
        !self.covered_by.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepComparison {
    pub step: usize,
    /// The legacy pick completed to reach this step; `None` at step 0.
    pub completed: Option<String>,
    pub legacy: Snapshot,
    pub proposed: Snapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationPreview {
    pub source_commit: Option<String>,
    pub rank_gap: i64,
    pub legacy: LegacyEnumeration,
    pub proposal: Proposal,
    pub diagnostics: Vec<Diagnostic>,
    pub steps: Vec<StepComparison>,
    pub divergences: Vec<Divergence>,
}

impl MigrationPreview {
    /// Divergences no recorded resolution accounts for. Non-empty means the
    /// migration changes behaviour nobody has acknowledged yet.
    pub fn unresolved(&self) -> Vec<&Divergence> {
        self.divergences
            .iter()
            .filter(|d| !d.is_covered())
            .collect()
    }

    pub fn unresolved_diagnostics(&self) -> Vec<&Diagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::RequiresResolution && d.resolution.is_none())
            .collect()
    }
}

/// The YAML shape `--resolutions <file>` reads: diagnostic id → text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolutions {
    #[serde(default)]
    pub resolutions: BTreeMap<String, String>,
}

// --- Legacy enumeration ---

fn direct_parents(groups: &HashMap<String, Group>, feature_id: &str) -> Vec<String> {
    let target = GroupChild::Feature(feature_id.to_string());
    let mut parents: Vec<String> = groups
        .values()
        .filter(|g| g.children.contains(&target))
        .map(|g| g.id.clone())
        .collect();
    parents.sort();
    parents
}

fn direct_feature_children(group: &Group) -> Vec<String> {
    let mut out: Vec<String> = group
        .children
        .iter()
        .filter_map(|c| match c {
            GroupChild::Feature(id) => Some(id.clone()),
            GroupChild::Group(_) => None,
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

fn rule_label(rule: CompletionRule) -> String {
    match rule {
        CompletionRule::AllChildrenDone => "all-complete".to_string(),
        CompletionRule::AnyChildDone => "any-complete".to_string(),
        CompletionRule::NOfM(n) => format!("{}-of-m", n),
    }
}

/// The completion rules in force under `group_id`, its own first, for every
/// group whose rule is not `all`. Empty means the whole subtree is
/// all-complete and the gate translates exactly.
fn non_all_rules(groups: &HashMap<String, Group>, group_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut stack = vec![group_id.to_string()];
    while let Some(current) = stack.pop() {
        if !seen.insert(current.clone()) {
            continue;
        }
        let Some(group) = groups.get(&current) else {
            continue;
        };
        if group.completion != CompletionRule::AllChildrenDone {
            out.push(format!("{}={}", current, rule_label(group.completion)));
        }
        for child in &group.children {
            if let GroupChild::Group(gid) = child {
                stack.push(gid.clone());
            }
        }
    }
    out.sort();
    out
}

fn open_ids(features: &HashMap<String, Feature>, ids: &BTreeSet<String>) -> Vec<String> {
    ids.iter()
        .filter(|id| !features.get(*id).is_some_and(|f| f.status.is_done()))
        .cloned()
        .collect()
}

fn enumerate_legacy(db: &Database) -> LegacyEnumeration {
    let features = &db.features;
    let groups = &db.groups;

    let order: Vec<OrderEntry> = legacy_entries(
        features,
        groups,
        dag::open_ordering_keys(features, groups)
            .into_iter()
            .map(|k| k.id),
    );

    let mut group_ids: Vec<&String> = groups.keys().collect();
    group_ids.sort();
    let mut group_gates = Vec::new();
    for gid in &group_ids {
        let group = &groups[*gid];
        let gated = open_ids(
            features,
            &direct_feature_children(group).into_iter().collect(),
        );
        let mut deps = group.depends_on.clone();
        deps.sort();
        for dep in deps {
            let rules = non_all_rules(groups, &dep);
            let descendants = crate::barrier::descendant_feature_ids(groups, &dep);
            group_gates.push(GroupGate {
                group: (*gid).clone(),
                depends_on: dep.clone(),
                rule: if rules.is_empty() {
                    "all-complete".to_string()
                } else {
                    rules.join(",")
                },
                complete: dag::group_complete(features, groups, &dep),
                open_prerequisites: open_ids(features, &descendants),
                gated_features: gated.clone(),
            });
        }
    }

    let mut open_dependencies = BTreeMap::new();
    let mut open_barriers = BTreeMap::new();
    let mut bumped = Vec::new();
    let mut concurrency = Vec::new();
    let mut ambiguities = Vec::new();
    let gated = db.gated();
    for entry in &order {
        let f = &features[&entry.id];
        let open_deps: Vec<String> = f
            .dependencies
            .iter()
            .filter(|d| !features.get(*d).is_some_and(|x| x.status.is_done()))
            .cloned()
            .collect();
        if !open_deps.is_empty() {
            open_dependencies.insert(entry.id.clone(), open_deps);
        }
        let open_b = crate::barrier::open_barriers(features, &gated, &entry.id);
        if !open_b.is_empty() {
            open_barriers.insert(entry.id.clone(), open_b);
        }
        if f.bumped_now {
            bumped.push(entry.id.clone());
        }
        concurrency.push(ConcurrencyNote {
            feature: entry.id.clone(),
            declares_touchpoints: !f.expected_touchpoints.is_empty(),
        });
        if entry.groups.len() > 1 {
            let blockers_by_parent = entry
                .groups
                .iter()
                .map(|p| (p.clone(), dag::group_blocked(features, groups, p)))
                .collect();
            ambiguities.push(Ambiguity {
                feature: entry.id.clone(),
                parents: entry.groups.clone(),
                blockers_by_parent,
            });
        }
    }

    LegacyEnumeration {
        order,
        group_gates,
        open_dependencies,
        open_barriers,
        bumped,
        concurrency,
        ambiguities,
    }
}

// --- Proposal ---

fn unique_barrier_id(taken: &mut BTreeSet<String>, wanted: String) -> String {
    let mut candidate = wanted.clone();
    let mut n = 2;
    while !taken.insert(candidate.clone()) {
        candidate = format!("{}-{}", wanted, n);
        n += 1;
    }
    candidate
}

/// The proposal and its diagnostics, from the enumeration.
fn propose(
    db: &Database,
    legacy: &LegacyEnumeration,
    resolutions: &BTreeMap<String, String>,
) -> (Proposal, Vec<Diagnostic>) {
    let groups = &db.groups;
    let mut diagnostics = Vec::new();

    // Ranks: the legacy order with the bump rung flattened, so a bump stays
    // the transient thing it is and the rank records the plan beneath it.
    let mut unbumped: Vec<OrderEntry> = legacy
        .order
        .iter()
        .map(|e| OrderEntry {
            bumped: false,
            ..e.clone()
        })
        .collect();
    unbumped.sort_by(legacy_cmp);
    let ranks: Vec<RankAssignment> = unbumped
        .iter()
        .enumerate()
        .map(|(i, k)| RankAssignment {
            id: k.id.clone(),
            rank: (i as i64 + 1) * RANK_GAP,
        })
        .collect();

    // Barriers: one per all-complete target group, shared by every group
    // that depends on it; a legacy barrier per any/n-of-m target.
    let mut taken: BTreeSet<String> = db.barriers.keys().cloned().collect();
    let mut by_target: BTreeMap<String, ProposedBarrier> = BTreeMap::new();
    let mut retired = Vec::new();
    for gate in &legacy.group_gates {
        let prerequisites = crate::barrier::descendant_feature_ids(groups, &gate.depends_on);
        let translates = gate.rule == "all-complete";
        if prerequisites.is_empty() {
            diagnostics.push(Diagnostic {
                id: format!("vacuous-gate:{}->{}", gate.group, gate.depends_on),
                severity: Severity::Info,
                features: gate.gated_features.clone(),
                message: format!(
                    "group {} depends on {}, which holds no features; the legacy gate is \
                     {} and no barrier is proposed for it",
                    gate.group,
                    gate.depends_on,
                    if gate.complete {
                        "vacuously complete"
                    } else {
                        "never satisfiable"
                    }
                ),
                resolution: None,
            });
            if translates {
                retired.push(format!("{} -> {}", gate.group, gate.depends_on));
            }
            continue;
        }
        let entry = by_target.entry(gate.depends_on.clone()).or_insert_with(|| {
            let (prefix, condition) = if translates {
                ("migrated".to_string(), "all-complete".to_string())
            } else {
                ("legacy-gate".to_string(), format!("legacy:{}", gate.rule))
            };
            ProposedBarrier {
                id: unique_barrier_id(&mut taken, format!("{}-{}", prefix, gate.depends_on)),
                name: format!("group {} complete ({})", gate.depends_on, gate.rule),
                condition,
                source_group: gate.depends_on.clone(),
                prerequisites: prerequisites.clone(),
                dependents: BTreeSet::new(),
            }
        });
        entry.dependents.extend(gate.gated_features.iter().cloned());
        if translates {
            retired.push(format!("{} -> {}", gate.group, gate.depends_on));
        } else {
            let id = format!("legacy-gate:{}->{}", gate.group, gate.depends_on);
            diagnostics.push(Diagnostic {
                resolution: resolutions.get(&id).cloned(),
                id,
                severity: Severity::RequiresResolution,
                features: gate.gated_features.clone(),
                message: format!(
                    "group {} depends on {} under rule {}; kept as legacy barrier {} and \
                     left in force as a group dependency — choose its replacement \
                     explicitly, it is never translated to all-complete",
                    gate.group, gate.depends_on, gate.rule, entry.id
                ),
            });
        }
    }
    let barriers: Vec<ProposedBarrier> = by_target.into_values().collect();

    let mut feature_barriers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for barrier in &barriers {
        if !barrier.condition.starts_with("all-complete") {
            continue;
        }
        for dependent in &barrier.dependents {
            feature_barriers
                .entry(dependent.clone())
                .or_default()
                .push(barrier.id.clone());
        }
    }

    for ambiguity in &legacy.ambiguities {
        let id = format!("multi-parent:{}", ambiguity.feature);
        let gates: Vec<String> = feature_barriers
            .get(&ambiguity.feature)
            .cloned()
            .unwrap_or_default();
        diagnostics.push(Diagnostic {
            resolution: resolutions.get(&id).cloned(),
            id,
            severity: Severity::RequiresResolution,
            features: vec![ambiguity.feature.clone()],
            message: format!(
                "{} is listed by groups {}; the legacy selector gates it by whichever \
                 parent it happens to find first, so there is no unique behaviour to \
                 preserve. Proposed: the union of every parent's gates ({}). Record the \
                 intended parent or gate set as this diagnostic's resolution",
                ambiguity.feature,
                ambiguity.parents.join(", "),
                if gates.is_empty() {
                    "none".to_string()
                } else {
                    gates.join(", ")
                }
            ),
        });
    }

    (
        Proposal {
            ranks,
            barriers,
            feature_barriers,
            retired_group_dependencies: retired,
        },
        diagnostics,
    )
}

// --- Simulation ---

struct Plan {
    features: HashMap<String, Feature>,
    groups: HashMap<String, Group>,
    barriers: HashMap<String, Barrier>,
}

impl Plan {
    fn gated(&self) -> Gated<'_> {
        Gated {
            groups: &self.groups,
            barriers: &self.barriers,
        }
    }

    /// The plan's ready set, order and wave. `legacy` orders by the legacy
    /// selector ([`legacy_ordered`], [`wave_of`]); otherwise by forgectl's
    /// own `dag::ready_ordered` and `dag::select_batch`.
    fn snapshot(
        &self,
        history: &[SelectRecord],
        caller: Option<&str>,
        now: u64,
        max_speculative: usize,
        legacy: bool,
    ) -> Snapshot {
        let gated = self.gated();
        let mut ready = dag::ready_features(&self.features, &gated);
        ready.sort();
        let current = dag::ready_ordered(&self.features, &gated, history, caller, now);
        if legacy {
            let order = legacy_ordered(&self.features, &self.groups, current);
            let wave = wave_of(&self.features, &order, max_speculative);
            return Snapshot { ready, order, wave };
        }
        Snapshot {
            ready,
            order: current,
            wave: dag::select_batch(
                &self.features,
                &gated,
                history,
                caller,
                now,
                max_speculative,
            ),
        }
    }

    fn complete(&mut self, id: &str) {
        if let Some(f) = self.features.get_mut(id) {
            f.status = FeatureStatus::Merged;
            f.bumped_now = false;
            dag::release_claim(f);
        }
    }
}

fn legacy_plan(db: &Database) -> Plan {
    Plan {
        features: db.features.clone(),
        groups: db.groups.clone(),
        barriers: db.barriers.clone(),
    }
}

fn proposed_plan(db: &Database, proposal: &Proposal) -> Plan {
    let mut plan = legacy_plan(db);
    for assignment in &proposal.ranks {
        if let Some(f) = plan.features.get_mut(&assignment.id) {
            f.priority_rank = assignment.rank;
        }
    }
    let mut legacy_targets: BTreeSet<&str> = BTreeSet::new();
    for barrier in &proposal.barriers {
        if barrier.condition == "all-complete" {
            plan.barriers.insert(
                barrier.id.clone(),
                Barrier::new(&barrier.id, &barrier.name, barrier.prerequisites.clone()),
            );
        } else {
            legacy_targets.insert(barrier.source_group.as_str());
        }
    }
    for (fid, ids) in &proposal.feature_barriers {
        if let Some(f) = plan.features.get_mut(fid) {
            for id in ids {
                if !f.barriers.contains(id) {
                    f.barriers.push(id.clone());
                }
            }
        }
    }
    // Every translated edge goes; a legacy (any/n-of-m) edge stays in force
    // until the operator replaces it, so it cannot be the source of a
    // divergence the preview would then attribute to the migration.
    for group in plan.groups.values_mut() {
        group
            .depends_on
            .retain(|dep| legacy_targets.contains(dep.as_str()));
    }
    plan
}

fn symmetric_difference(a: &[String], b: &[String]) -> BTreeSet<String> {
    let sa: BTreeSet<&String> = a.iter().collect();
    let sb: BTreeSet<&String> = b.iter().collect();
    sa.symmetric_difference(&sb).map(|s| (*s).clone()).collect()
}

fn diverging_features(legacy: &[String], proposed: &[String]) -> Vec<String> {
    let mut out = symmetric_difference(legacy, proposed);
    if !out.is_empty() {
        // Membership differs; that difference is the explanation, and the
        // positions shifting after a missing entry are a consequence of it.
        return out.into_iter().collect();
    }
    if let Some(i) = legacy.iter().zip(proposed.iter()).position(|(a, b)| a != b) {
        out.insert(legacy[i].clone());
        out.insert(proposed[i].clone());
    }
    out.into_iter().collect()
}

fn divergence(
    step: usize,
    kind: DivergenceKind,
    legacy: &[String],
    proposed: &[String],
    diagnostics: &[Diagnostic],
) -> Option<Divergence> {
    if legacy == proposed {
        return None;
    }
    let features = diverging_features(legacy, proposed);
    let resolved: Vec<&Diagnostic> = diagnostics
        .iter()
        .filter(|d| d.resolution.is_some())
        .collect();
    // Acknowledged when a resolved diagnostic names any feature the two
    // answers disagree about: the other features in the list are there as
    // a consequence (the slot an ambiguous feature took or vacated), and
    // every divergence is still printed in full for the operator to read.
    let covered_by: Vec<String> = resolved
        .iter()
        .filter(|d| d.features.iter().any(|f| features.contains(f)))
        .map(|d| d.id.clone())
        .collect();
    Some(Divergence {
        step,
        kind,
        legacy: legacy.to_vec(),
        proposed: proposed.to_vec(),
        features,
        covered_by,
    })
}

/// Build the whole preview. Reads `db`; never writes anything.
pub fn preview(
    db: &Database,
    caller: Option<&str>,
    now: u64,
    options: &PreviewOptions,
) -> MigrationPreview {
    let legacy = enumerate_legacy(db);
    let (proposal, diagnostics) = propose(db, &legacy, &options.resolutions);

    let mut old = legacy_plan(db);
    let mut new = proposed_plan(db, &proposal);
    let history = &db.select_history;
    let mut steps = Vec::new();
    let mut divergences = Vec::new();
    let mut completed: Option<String> = None;
    let limit = options.steps.unwrap_or(usize::MAX);
    let mut step = 0;
    loop {
        let before = old.snapshot(history, caller, now, options.max_speculative, true);
        let after = new.snapshot(history, caller, now, options.max_speculative, false);
        for (kind, a, b) in [
            (DivergenceKind::ReadySet, &before.ready, &after.ready),
            (DivergenceKind::PickOrder, &before.order, &after.order),
            (DivergenceKind::Wave, &before.wave, &after.wave),
        ] {
            if let Some(d) = divergence(step, kind, a, b, &diagnostics) {
                divergences.push(d);
            }
        }
        let next = before.order.first().cloned();
        steps.push(StepComparison {
            step,
            completed: completed.take(),
            legacy: before,
            proposed: after,
        });
        let Some(next) = next else {
            break;
        };
        if step >= limit {
            break;
        }
        old.complete(&next);
        new.complete(&next);
        completed = Some(next);
        step += 1;
    }

    MigrationPreview {
        source_commit: options.source_commit.clone(),
        rank_gap: RANK_GAP,
        legacy,
        proposal,
        diagnostics,
        steps,
        divergences,
    }
}

// --- Reading a plan at a commit ---

/// The plan store's git commit for `revision`, if the store is a repository.
pub fn resolve_commit(store: &Path, revision: &str) -> Result<String, String> {
    crate::plan::git::output(
        store,
        &["rev-parse", "--verify", &format!("{}^{{commit}}", revision)],
    )
    .map(|s| s.trim().to_string())
}

/// A [`Database`] built from the plan files as they were at `commit`, read
/// out of the store's git history with `git show`. The checkout is never
/// touched. Node-local sidecars (claims) are not part of a commit, so the
/// result carries none.
pub fn load_at(store: &Path, commit: &str, now: u64) -> Result<Database, String> {
    let listing = crate::plan::git::output(store, &["ls-tree", "-r", "--name-only", commit])?;
    let mut db = Database::new();
    for line in listing.lines() {
        let relative = PathBuf::from(line.trim());
        let components: Vec<&str> = relative.iter().filter_map(|c| c.to_str()).collect();
        let Some(file) = components.last() else {
            continue;
        };
        let Some(id) = file.strip_suffix(".yaml") else {
            continue;
        };
        match components.as_slice() {
            ["archive", year, month, "features", _] => {
                let at = archive_month(year, month)?;
                db.features
                    .insert(id.to_string(), Feature::archived_stub(id, at));
            }
            ["archive", year, month, "groups", _] => {
                let at = archive_month(year, month)?;
                db.groups
                    .insert(id.to_string(), Group::archived_stub(id, at));
            }
            ["features", _] => {
                let text = show(store, commit, line)?;
                if let Some(f) = read_file(schema::read_feature_file(&text), line)? {
                    let feature = f.into_feature(id).map_err(|e| format!("{}: {}", line, e))?;
                    db.features.entry(id.to_string()).or_insert(feature);
                }
            }
            ["groups", _] => {
                let text = show(store, commit, line)?;
                if let Some(g) = read_file(schema::read_group_file(&text), line)? {
                    let group = g.into_group(id).map_err(|e| format!("{}: {}", line, e))?;
                    db.groups.entry(id.to_string()).or_insert(group);
                }
            }
            ["barriers", _] => {
                let text = show(store, commit, line)?;
                if let Some(b) = read_file(schema::read_barrier_file(&text), line)? {
                    let barrier = b.into_barrier(id).map_err(|e| format!("{}: {}", line, e))?;
                    db.barriers.insert(id.to_string(), barrier);
                }
            }
            _ => {}
        }
    }
    for feature in db.features.values_mut() {
        dag::recompute_status(feature, now);
    }
    Ok(db)
}

fn archive_month(year: &str, month: &str) -> Result<u64, String> {
    let y: i64 = year
        .parse()
        .map_err(|_| format!("archive year {} is not a number", year))?;
    let m: u32 = month
        .parse()
        .map_err(|_| format!("archive month {} is not a number", month))?;
    Ok(schema::month_start(y, m))
}

fn show(store: &Path, commit: &str, path: &str) -> Result<String, String> {
    crate::plan::git::output(store, &["show", &format!("{}:{}", commit, path)])
}

fn read_file<T>(
    read: Result<schema::FileRead<T>, String>,
    path: &str,
) -> Result<Option<T>, String> {
    match read.map_err(|e| format!("{}: {}", path, e))? {
        schema::FileRead::Current(f)
        | schema::FileRead::Upgraded(f)
        | schema::FileRead::Newer { file: f, .. } => Ok(Some(f)),
        schema::FileRead::Unreadable {
            format_version,
            diagnostic,
        } => Err(format!(
            "{} is at plan format version {} and cannot be read: {}",
            path, format_version, diagnostic
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feature(id: &str, risk: u8) -> Feature {
        let mut f = Feature::archived_stub(id, 0);
        f.archived_at = None;
        f.status = FeatureStatus::Proposed;
        f.risk = risk;
        f
    }

    fn group(id: &str, children: &[&str]) -> Group {
        let mut g = Group::archived_stub(id, 0);
        g.archived_at = None;
        g.completion = CompletionRule::AllChildrenDone;
        g.children = children
            .iter()
            .map(|c| GroupChild::Feature(c.to_string()))
            .collect();
        g
    }

    fn db_with(features: Vec<Feature>, groups: Vec<Group>) -> Database {
        let mut db = Database::new();
        for f in features {
            db.features.insert(f.id.clone(), f);
        }
        for g in groups {
            db.groups.insert(g.id.clone(), g);
        }
        db
    }

    fn options() -> PreviewOptions {
        PreviewOptions {
            steps: None,
            max_speculative: 2,
            resolutions: BTreeMap::new(),
            source_commit: None,
        }
    }

    fn linear_phases() -> Database {
        let mut p2 = group("p2", &["c", "d"]);
        p2.depends_on = vec!["p1".to_string()];
        db_with(
            vec![
                feature("a", 3),
                feature("b", 1),
                feature("c", 2),
                feature("d", 2),
            ],
            vec![group("p1", &["a", "b"]), p2],
        )
    }

    #[test]
    fn linear_phase_plan_migrates_with_zero_divergence() {
        let db = linear_phases();
        let preview = preview(&db, None, 0, &options());
        assert!(preview.divergences.is_empty(), "{:#?}", preview.divergences);
        assert!(preview.unresolved_diagnostics().is_empty());
        // Legacy order: p1 by risk (b=1, a=3), then p2 (c, d by id).
        let ranked: Vec<(&str, i64)> = preview
            .proposal
            .ranks
            .iter()
            .map(|r| (r.id.as_str(), r.rank))
            .collect();
        assert_eq!(ranked, [("b", 10), ("a", 20), ("c", 30), ("d", 40)]);
        assert_eq!(preview.proposal.barriers.len(), 1);
        let barrier = &preview.proposal.barriers[0];
        assert_eq!(barrier.id, "migrated-p1");
        assert_eq!(barrier.condition, "all-complete");
        assert_eq!(
            barrier.prerequisites.iter().cloned().collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(preview.proposal.feature_barriers["c"], ["migrated-p1"]);
        assert_eq!(
            preview.proposal.retired_group_dependencies,
            ["p2 -> p1".to_string()]
        );
        // Every open feature was completed in turn, so the walk ends with an
        // empty plan on both sides.
        assert_eq!(preview.steps.len(), 5);
        assert!(preview.steps.last().unwrap().legacy.ready.is_empty());
    }

    #[test]
    fn diamond_dependencies_migrate_with_zero_divergence() {
        let mut b = feature("b", 1);
        b.dependencies = vec!["a".to_string()];
        let mut c = feature("c", 1);
        c.dependencies = vec!["a".to_string()];
        let mut d = feature("d", 1);
        d.dependencies = vec!["b".to_string(), "c".to_string()];
        let db = db_with(
            vec![feature("a", 1), b, c, d],
            vec![group("p1", &["a", "b", "c", "d"])],
        );
        let preview = preview(&db, None, 0, &options());
        assert!(preview.divergences.is_empty(), "{:#?}", preview.divergences);
        assert!(preview.proposal.barriers.is_empty());
        assert_eq!(preview.steps[0].legacy.ready, ["a"]);
        assert_eq!(preview.steps[1].legacy.ready, ["b", "c"]);
    }

    #[test]
    fn a_bumped_feature_keeps_its_bump_and_not_a_top_rank() {
        let mut db = linear_phases();
        db.features.get_mut("a").unwrap().bumped_now = true;
        let preview = preview(&db, None, 0, &options());
        assert!(preview.divergences.is_empty(), "{:#?}", preview.divergences);
        assert_eq!(preview.legacy.bumped, ["a"]);
        assert_eq!(preview.legacy.order[0].id, "a");
        assert_eq!(preview.steps[0].legacy.order, ["a", "b"]);
        assert_eq!(preview.steps[0].proposed.order, ["a", "b"]);
        let rank_of = |id: &str| {
            preview
                .proposal
                .ranks
                .iter()
                .find(|r| r.id == id)
                .unwrap()
                .rank
        };
        assert!(
            rank_of("b") < rank_of("a"),
            "the rank records the plan beneath the bump"
        );
    }

    #[test]
    fn an_any_complete_gate_is_a_legacy_barrier_never_all_complete() {
        let mut db = linear_phases();
        db.groups.get_mut("p1").unwrap().completion = CompletionRule::AnyChildDone;
        let preview = preview(&db, None, 0, &options());
        assert!(preview.divergences.is_empty(), "{:#?}", preview.divergences);
        let barrier = &preview.proposal.barriers[0];
        assert_eq!(barrier.id, "legacy-gate-p1");
        assert_eq!(barrier.condition, "legacy:p1=any-complete");
        assert!(preview.proposal.feature_barriers.is_empty());
        assert!(preview.proposal.retired_group_dependencies.is_empty());
        let unresolved = preview.unresolved_diagnostics();
        assert_eq!(unresolved.len(), 1);
        assert_eq!(unresolved[0].id, "legacy-gate:p2->p1");
        // After one completion the any-gate opens on both sides at once.
        assert_eq!(preview.steps[1].legacy.ready, ["a", "c", "d"]);
        assert_eq!(preview.steps[1].proposed.ready, ["a", "c", "d"]);
    }

    #[test]
    fn a_multi_parent_feature_needs_a_recorded_resolution() {
        let mut db = linear_phases();
        // `c` sits in p2 (gated on p1) and in an ungated p0.
        db.groups.insert("p0".to_string(), group("p0", &["c"]));
        let preview = preview(&db, None, 0, &options());
        assert_eq!(preview.legacy.ambiguities.len(), 1);
        assert_eq!(preview.legacy.ambiguities[0].parents, ["p0", "p2"]);
        let unresolved = preview.unresolved_diagnostics();
        assert_eq!(unresolved.len(), 1);
        assert_eq!(unresolved[0].id, "multi-parent:c");
        // The proposal is the conservative union: c waits on p1.
        assert_eq!(preview.proposal.feature_barriers["c"], ["migrated-p1"]);
        for d in &preview.divergences {
            assert!(!d.is_covered());
            assert!(d.features.contains(&"c".to_string()), "{:?}", d);
        }

        let mut resolved = options();
        resolved
            .resolutions
            .insert("multi-parent:c".to_string(), "c belongs to p2".to_string());
        let preview = super::preview(&db, None, 0, &resolved);
        assert!(preview.unresolved_diagnostics().is_empty());
        assert!(
            preview.unresolved().is_empty(),
            "{:#?}",
            preview.unresolved()
        );
    }

    #[test]
    fn a_divergence_in_ready_set_is_reported_with_its_features() {
        let d = divergence(
            3,
            DivergenceKind::ReadySet,
            &["a".to_string(), "b".to_string()],
            &["a".to_string()],
            &[],
        )
        .unwrap();
        assert_eq!(d.features, ["b"]);
        assert!(!d.is_covered());
        assert!(divergence(
            0,
            DivergenceKind::Wave,
            &["a".to_string()],
            &["a".to_string()],
            &[]
        )
        .is_none());
    }

    /// `workctl-dev-queue-from-forgectl-scores`: forgectl's selector lists
    /// by bump, rank and id now, and the preview keeps the legacy order with
    /// its private score. On the linear fixture the selector would hand out
    /// `a` first (id order); the legacy side still says `b` (lower risk in
    /// the first group), and the proposed ranks are the ones the legacy
    /// selector implied before the change.
    #[test]
    fn the_preview_keeps_the_legacy_order_the_selector_dropped() {
        let db = linear_phases();
        let gated = db.gated();
        assert_eq!(
            dag::ready_ordered(&db.features, &gated, &[], None, 0),
            ["a", "b"],
            "forgectl lists equal ranks by id"
        );
        let preview = preview(&db, None, 0, &options());
        assert_eq!(preview.steps[0].legacy.order, ["b", "a"]);
        assert_eq!(preview.steps[0].proposed.order, ["b", "a"]);
        let order: Vec<(&str, u32)> = preview
            .legacy
            .order
            .iter()
            .map(|e| (e.id.as_str(), e.plan_order))
            .collect();
        assert_eq!(order, [("b", 1), ("a", 3), ("c", 12), ("d", 12)]);
        let ranked: Vec<(&str, i64)> = preview
            .proposal
            .ranks
            .iter()
            .map(|r| (r.id.as_str(), r.rank))
            .collect();
        assert_eq!(ranked, [("b", 10), ("a", 20), ("c", 30), ("d", 40)]);
    }

    /// The legacy score is `group_index * 10 + risk`. Held in a u8 that
    /// arithmetic saturated at 255, so from the 26th leaf group onward every
    /// feature tied and risk stopped discriminating.
    #[test]
    fn the_legacy_score_does_not_saturate_past_twenty_five_groups() {
        let mut features = Vec::new();
        let mut groups = Vec::new();
        for i in 0..30 {
            let fid = format!("f{:02}", i);
            features.push(feature(&fid, 5));
            groups.push(group(&format!("g{:02}", i), &[fid.as_str()]));
        }
        let db = db_with(features, groups);
        let ids = dag::sorted_leaf_group_ids(&db.features, &db.groups);
        let s26 = legacy_plan_score(&db.features, &db.groups, &ids, "f26").unwrap();
        let s29 = legacy_plan_score(&db.features, &db.groups, &ids, "f29").unwrap();
        assert!(
            s26 < s29,
            "scores must keep separating past group 25: {} vs {}",
            s26,
            s29
        );
    }

    #[test]
    fn the_step_cap_stops_the_walk() {
        let db = linear_phases();
        let preview = preview(
            &db,
            None,
            0,
            &PreviewOptions {
                steps: Some(1),
                ..options()
            },
        );
        assert_eq!(preview.steps.len(), 2);
        assert_eq!(preview.steps[1].completed.as_deref(), Some("b"));
    }
}
