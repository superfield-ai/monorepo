//! Milestone barriers: scheduling gates with a *frozen* prerequisite set.
//!
//! `Group.depends_on` conflates two things — "these features belong together"
//! and "nothing in phase B starts until phase A ships" — and the second one
//! moves whenever somebody edits the first. A [`Barrier`] is the second thing
//! on its own: an explicit set of feature ids, copied at creation and never
//! derived from a group afterwards, plus a condition over that set. A feature
//! that lists the barrier in `Feature::barriers` is not ready until the
//! barrier is complete, exactly as it is not ready while a `dependencies`
//! entry is open. Nothing here reads a group at evaluation time, which is
//! what makes "reparenting a group never changes selection" structural.
//!
//! Barriers are additive. `Group.depends_on` keeps its semantics untouched;
//! retiring it is the migration feature's job, not this module's.
//!
//! See `docs/code-reivew/20260917-134455-astra/05-groups-priority-and-migration.md`,
//! "Concrete model" (the barrier bullet) and "Completion rules and nesting".

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::types::{Feature, Group, GroupChild};

/// How a barrier decides it is complete. One variant today, an enum so the
/// file carries a word (`all-complete`) that a later `any`/`n-of-m` barrier
/// can sit beside without a format change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BarrierCondition {
    /// Every prerequisite feature is done. Vacuously true of an empty set.
    #[default]
    AllComplete,
}

impl BarrierCondition {
    /// The spelling the plan file and the CLI use.
    pub fn as_str(self) -> &'static str {
        match self {
            BarrierCondition::AllComplete => "all-complete",
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        match text {
            "all-complete" => Ok(BarrierCondition::AllComplete),
            other => Err(format!(
                "unknown barrier condition: {} (expected 'all-complete')",
                other
            )),
        }
    }
}

/// A named scheduling gate over a frozen set of feature ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Barrier {
    pub id: String,
    pub name: String,
    /// The feature ids this barrier waits on. A `BTreeSet` so the file is
    /// rendered in one order regardless of how the set was assembled, and
    /// so a feature snapshotted from two groups appears once.
    #[serde(default)]
    pub prerequisites: BTreeSet<String>,
    #[serde(default)]
    pub condition: BarrierCondition,
}

impl Barrier {
    pub fn new(id: &str, name: &str, prerequisites: BTreeSet<String>) -> Self {
        Barrier {
            id: id.to_string(),
            name: name.to_string(),
            prerequisites,
            condition: BarrierCondition::AllComplete,
        }
    }

    /// Whether this barrier is complete over `features`.
    ///
    /// A prerequisite id that is not in the map reads as *not done*: a
    /// deleted feature must stall the barrier visibly rather than quietly
    /// satisfy it, which is the same reading `dag::feature_deps_closed`
    /// gives a missing dependency.
    pub fn is_complete(&self, features: &HashMap<String, Feature>) -> bool {
        match self.condition {
            BarrierCondition::AllComplete => self
                .prerequisites
                .iter()
                .all(|id| features.get(id).is_some_and(|f| f.status.is_done())),
        }
    }

    /// The prerequisites still open, sorted. Empty when complete.
    pub fn open_prerequisites(&self, features: &HashMap<String, Feature>) -> Vec<String> {
        self.prerequisites
            .iter()
            .filter(|id| !features.get(*id).is_some_and(|f| f.status.is_done()))
            .cloned()
            .collect()
    }
}

/// What a selector needs beside the feature map to decide eligibility: the
/// groups (for `Group.depends_on`, unchanged) and, when the caller has them,
/// the barriers.
///
/// A trait rather than a second map parameter on every selector so that a
/// bare `&HashMap<String, Group>` — which is what every existing call site
/// and test passes — still satisfies the signature with no barriers, while
/// `Database` passes a [`Gated`] carrying both. The two cannot disagree
/// about the rule: a barrier the caller did not hand over is a barrier the
/// selector cannot wait on, and `Database` always hands them over.
pub trait Gates {
    fn groups(&self) -> &HashMap<String, Group>;
    fn barriers(&self) -> Option<&HashMap<String, Barrier>> {
        None
    }
}

impl Gates for HashMap<String, Group> {
    fn groups(&self) -> &HashMap<String, Group> {
        self
    }
}

/// Groups and barriers together; what `Database` passes to every selector.
#[derive(Clone, Copy)]
pub struct Gated<'a> {
    pub groups: &'a HashMap<String, Group>,
    pub barriers: &'a HashMap<String, Barrier>,
}

impl Gates for Gated<'_> {
    fn groups(&self) -> &HashMap<String, Group> {
        self.groups
    }
    fn barriers(&self) -> Option<&HashMap<String, Barrier>> {
        Some(self.barriers)
    }
}

/// The barriers `feature_id` lists that are not complete, sorted by id.
///
/// A listed id that names no barrier is reported as open rather than
/// skipped: a dangling reference must hold the feature back and say so, not
/// let it through. With no barrier map at all (a bare group map), nothing
/// is open — there is nothing to wait on.
pub fn open_barriers(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    feature_id: &str,
) -> Vec<String> {
    let Some(barriers) = gates.barriers() else {
        return Vec::new();
    };
    let Some(feature) = features.get(feature_id) else {
        return Vec::new();
    };
    let mut open: Vec<String> = feature
        .barriers
        .iter()
        .filter(|id| !barriers.get(*id).is_some_and(|b| b.is_complete(features)))
        .cloned()
        .collect();
    open.sort();
    open.dedup();
    open
}

/// Whether every barrier `feature_id` lists is complete.
pub fn barriers_clear(
    features: &HashMap<String, Feature>,
    gates: &impl Gates,
    feature_id: &str,
) -> bool {
    open_barriers(features, gates, feature_id).is_empty()
}

/// Every distinct feature id at any depth under `group_id`, including the
/// group's own direct feature children. Cycle-safe: a containment cycle is
/// rejected at mutation time, and a plan edited by hand into one still
/// terminates here.
///
/// This is the set `add-barrier --from-group` *copies*. It is read once, at
/// creation, and the barrier never consults the group again.
pub fn descendant_feature_ids(groups: &HashMap<String, Group>, group_id: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack = vec![group_id.to_string()];
    while let Some(current) = stack.pop() {
        if !seen.insert(current.clone()) {
            continue;
        }
        let Some(group) = groups.get(&current) else {
            continue;
        };
        for child in &group.children {
            match child {
                GroupChild::Feature(fid) => {
                    out.insert(fid.clone());
                }
                GroupChild::Group(gid) => stack.push(gid.clone()),
            }
        }
    }
    out
}

/// Whether making `feature_id` wait on `barrier_id` would close a cycle.
///
/// The walk starts at the barrier's prerequisites and follows every edge
/// that means "must finish first": a prerequisite's own `dependencies`, and
/// the prerequisites of every barrier a prerequisite lists. Reaching
/// `feature_id` means the feature would be waiting, through the barrier, on
/// itself. This is a separate check from `dag::has_cycle` (feature
/// dependencies alone) and from the two group cycle checks, because the
/// graphs are separate: a plan can be acyclic in each and cyclic across the
/// barrier edges, and that is the one only this function sees.
pub fn has_barrier_cycle(
    features: &HashMap<String, Feature>,
    barriers: &HashMap<String, Barrier>,
    feature_id: &str,
    barrier_id: &str,
) -> bool {
    let Some(barrier) = barriers.get(barrier_id) else {
        return false;
    };
    let mut stack: Vec<String> = barrier.prerequisites.iter().cloned().collect();
    let mut visited: HashSet<String> = HashSet::new();
    while let Some(current) = stack.pop() {
        if current == feature_id {
            return true;
        }
        if !visited.insert(current.clone()) {
            continue;
        }
        let Some(f) = features.get(&current) else {
            continue;
        };
        stack.extend(f.dependencies.iter().cloned());
        for b in &f.barriers {
            if let Some(barrier) = barriers.get(b) {
                stack.extend(barrier.prerequisites.iter().cloned());
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FeatureStatus;
    use crate::types::CompletionRule;

    fn feature(id: &str, done: bool) -> Feature {
        let mut f = Feature::archived_stub(id, 0);
        f.archived_at = None;
        f.status = if done {
            FeatureStatus::Merged
        } else {
            FeatureStatus::Proposed
        };
        f
    }

    fn group(id: &str, children: Vec<GroupChild>) -> Group {
        let mut g = Group::archived_stub(id, 0);
        g.archived_at = None;
        g.children = children;
        g.completion = CompletionRule::AllChildrenDone;
        g
    }

    fn set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn all_complete_is_vacuous_on_an_empty_set_and_strict_otherwise() {
        let mut features = HashMap::new();
        features.insert("a".into(), feature("a", true));
        features.insert("b".into(), feature("b", false));
        assert!(Barrier::new("m", "m", set(&[])).is_complete(&features));
        assert!(Barrier::new("m", "m", set(&["a"])).is_complete(&features));
        let open = Barrier::new("m", "m", set(&["a", "b"]));
        assert!(!open.is_complete(&features));
        assert_eq!(open.open_prerequisites(&features), vec!["b".to_string()]);
        // A missing prerequisite holds the barrier open rather than
        // satisfying it.
        assert!(!Barrier::new("m", "m", set(&["gone"])).is_complete(&features));
    }

    #[test]
    fn open_barriers_names_the_unsatisfied_and_the_dangling() {
        let mut features = HashMap::new();
        features.insert("a".into(), feature("a", false));
        let mut dependent = feature("z", false);
        dependent.barriers = vec!["m1".into(), "m2".into(), "missing".into()];
        features.insert("z".into(), dependent);
        let mut barriers = HashMap::new();
        barriers.insert("m1".into(), Barrier::new("m1", "m1", set(&["a"])));
        barriers.insert("m2".into(), Barrier::new("m2", "m2", set(&[])));
        let groups = HashMap::new();
        let gated = Gated {
            groups: &groups,
            barriers: &barriers,
        };
        assert_eq!(
            open_barriers(&features, &gated, "z"),
            vec!["m1".to_string(), "missing".to_string()]
        );
        assert!(!barriers_clear(&features, &gated, "z"));
        // A bare group map carries no barriers, so nothing is open.
        assert!(barriers_clear(&features, &groups, "z"));
        features.get_mut("a").unwrap().status = FeatureStatus::Merged;
        assert_eq!(
            open_barriers(&features, &gated, "z"),
            vec!["missing".to_string()]
        );
    }

    #[test]
    fn descendants_are_distinct_across_nesting_and_double_membership() {
        let mut groups = HashMap::new();
        groups.insert(
            "release".into(),
            group(
                "release",
                vec![
                    GroupChild::Group("p1".into()),
                    GroupChild::Group("p2".into()),
                    GroupChild::Feature("shared".into()),
                ],
            ),
        );
        groups.insert(
            "p1".into(),
            group(
                "p1",
                vec![
                    GroupChild::Feature("a".into()),
                    GroupChild::Feature("shared".into()),
                ],
            ),
        );
        groups.insert(
            "p2".into(),
            group(
                "p2",
                vec![
                    GroupChild::Feature("shared".into()),
                    GroupChild::Group("release".into()),
                ],
            ),
        );
        assert_eq!(
            descendant_feature_ids(&groups, "release"),
            set(&["a", "shared"])
        );
        assert_eq!(descendant_feature_ids(&groups, "nope"), set(&[]));
    }

    #[test]
    fn a_barrier_is_a_copy_so_later_group_edits_do_not_reach_it() {
        let mut groups = HashMap::new();
        groups.insert(
            "phase-a".into(),
            group("phase-a", vec![GroupChild::Feature("a".into())]),
        );
        let barrier = Barrier::new(
            "after-a",
            "after phase A",
            descendant_feature_ids(&groups, "phase-a"),
        );
        groups
            .get_mut("phase-a")
            .unwrap()
            .children
            .push(GroupChild::Feature("b".into()));
        groups.get_mut("phase-a").unwrap().name = "renamed".into();
        groups.insert(
            "parent".into(),
            group("parent", vec![GroupChild::Group("phase-a".into())]),
        );
        assert_eq!(barrier.prerequisites, set(&["a"]));
    }

    #[test]
    fn a_cycle_through_feature_barrier_prerequisite_is_found() {
        let mut features = HashMap::new();
        features.insert("f".into(), feature("f", false));
        let mut p = feature("p", false);
        p.barriers = vec!["b2".into()];
        features.insert("p".into(), p);
        features.insert("q".into(), feature("q", false));
        let mut barriers = HashMap::new();
        barriers.insert("b1".into(), Barrier::new("b1", "b1", set(&["p"])));
        barriers.insert("b2".into(), Barrier::new("b2", "b2", set(&["f"])));
        barriers.insert("b3".into(), Barrier::new("b3", "b3", set(&["q"])));
        // f -> b1 -> p -> b2 -> f
        assert!(has_barrier_cycle(&features, &barriers, "f", "b1"));
        // f waiting on itself directly.
        assert!(has_barrier_cycle(&features, &barriers, "f", "b2"));
        // q has no path back.
        assert!(!has_barrier_cycle(&features, &barriers, "f", "b3"));
        // Through a feature dependency: q depends on f, so f -> b3 -> q -> f.
        features.get_mut("q").unwrap().dependencies = vec!["f".into()];
        assert!(has_barrier_cycle(&features, &barriers, "f", "b3"));
        assert!(!has_barrier_cycle(&features, &barriers, "f", "unknown"));
    }

    #[test]
    fn condition_spelling_round_trips() {
        assert_eq!(
            BarrierCondition::parse(BarrierCondition::AllComplete.as_str()).unwrap(),
            BarrierCondition::AllComplete
        );
        assert!(BarrierCondition::parse("some").is_err());
    }
}

#[cfg(test)]
mod database_tests {
    use super::*;
    use crate::db::Database;
    use crate::model::FeatureStatus;

    fn db_with(ids: &[&str]) -> Database {
        let mut db = Database::new();
        for id in ids {
            let mut f = Feature::archived_stub(id, 0);
            f.archived_at = None;
            f.status = FeatureStatus::Proposed;
            db.features.insert(id.to_string(), f);
        }
        db
    }

    fn set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    /// Barrier cycles and group cycles are different graphs with different
    /// checks: each is found by its own check and by no other.
    #[test]
    fn barrier_cycles_and_group_cycles_are_rejected_separately() {
        let mut db = db_with(&["f", "p"]);
        db.add_barrier(Barrier::new("b1", "b1", set(&["p"])))
            .unwrap();
        db.add_barrier(Barrier::new("b2", "b2", set(&["f"])))
            .unwrap();
        db.set_feature_barrier("p", "b2").unwrap();
        // f -> b1 -> p -> b2 -> f: a barrier cycle, which neither the feature
        // dependency check nor the group checks can see.
        let err = db.set_feature_barrier("f", "b1").unwrap_err();
        assert!(err.contains("cycle"), "{err}");
        assert!(
            db.features["f"].barriers.is_empty(),
            "a refused edge is not written"
        );
        assert!(!db.has_cycle("f", "p"));

        // A containment cycle is found by the group check and is invisible
        // to the barrier check: a feature with no path into the cycle is
        // free to wait on any barrier, groups or no groups.
        db.features.insert("q".to_string(), {
            let mut f = Feature::archived_stub("q", 0);
            f.archived_at = None;
            f.status = FeatureStatus::Proposed;
            f
        });
        db.add_group_simple("outer", "outer");
        db.add_group_simple("inner", "inner");
        db.add_child_group("outer", "inner").unwrap();
        assert!(db.has_group_containment_cycle("inner", "outer"));
        assert!(!db.has_barrier_cycle("q", "b2"));
        db.add_barrier(Barrier::new("b3", "b3", set(&["p"])))
            .unwrap();
        // f waiting on b3 (p alone, and p waits on f through b2) is still a
        // cycle; q waiting on b3 is not.
        assert!(db.has_barrier_cycle("f", "b3"));
        assert!(!db.has_barrier_cycle("q", "b3"));
        assert!(db.set_feature_barrier("q", "b3").is_ok());
    }

    #[test]
    fn add_barrier_refuses_unknown_prerequisites_and_duplicate_ids() {
        let mut db = db_with(&["a"]);
        let err = db
            .add_barrier(Barrier::new("m", "m", set(&["a", "ghost"])))
            .unwrap_err();
        assert!(err.contains("ghost"), "{err}");
        db.add_barrier(Barrier::new("m", "m", set(&["a"]))).unwrap();
        assert!(db
            .add_barrier(Barrier::new("m", "again", set(&["a"])))
            .is_err());
        assert!(db.add_barrier(Barrier::new("a", "a", set(&["a"]))).is_err());
        assert!(!db.barrier_complete("m"));
        assert!(!db.barrier_complete("nope"));
        db.features.get_mut("a").unwrap().status = FeatureStatus::Merged;
        assert!(db.barrier_complete("m"));
    }

    #[test]
    fn set_and_remove_feature_barrier_round_trip_through_readiness() {
        let mut db = db_with(&["a", "z"]);
        db.add_barrier(Barrier::new("m", "m", set(&["a"]))).unwrap();
        assert!(db.ready_features().contains(&"z".to_string()));
        db.set_feature_barrier("z", "m").unwrap();
        assert_eq!(db.features["z"].barriers, vec!["m".to_string()]);
        assert!(!db.ready_features().contains(&"z".to_string()));
        assert_eq!(db.open_barriers("z"), vec!["m".to_string()]);
        assert!(db
            .set_feature_barrier("z", "m")
            .unwrap()
            .contains("already"));
        assert_eq!(db.features["z"].barriers.len(), 1);
        assert!(db.set_feature_barrier("z", "missing").is_err());
        assert!(db.set_feature_barrier("missing", "m").is_err());
        assert!(db.remove_feature_barrier("z", "m").unwrap());
        assert!(!db.remove_feature_barrier("z", "m").unwrap());
        assert!(db.ready_features().contains(&"z".to_string()));
    }
}
