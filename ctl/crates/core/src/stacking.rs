//! Starting a feature on a dependency's branch while that dependency waits for
//! CI, instead of waiting for the merge.
//!
//! [`crate::feature_deps_closed`] stays strict: a dependency is closed only
//! when it is done. This module is the second, looser question a run may ask
//! of a feature that is not ready — could it start *stacked* on the one
//! dependency that has not merged? The answer needs three facts about that
//! dependency, all of them recorded rather than inferred:
//!
//! - a committed branch (`branch_sha` set, not a draft), in a status that
//!   says someone coded it;
//! - evidence that the fast gate passed *at that head* ([`record_fast_gate`]),
//!   written by the run that drove the dependency's flow round;
//! - CI that has not failed at that head: queued, running, or green and only
//!   waiting for its merge.
//!
//! A stacked feature never merges before its dependency. That rule is the
//! caller's (`workctl run` refuses the merge while any dependency is open);
//! nothing here relaxes a merge gate.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::model::FeatureStatus;
use crate::types::Feature;

/// How many stacked features may sit above a branch that is not stacked
/// itself. `workctl run --stack-depth` overrides it; zero turns stacking off.
pub const DEFAULT_STACK_DEPTH: usize = 2;

/// The directory beside the plan store that holds one file per feature: the
/// branch head its fast gate last passed at.
pub fn fast_gate_dir(db_path: &Path) -> PathBuf {
    let mut dir = db_path.as_os_str().to_os_string();
    dir.push(".fast-gate");
    PathBuf::from(dir)
}

fn fast_gate_file(db_path: &Path, feature_id: &str) -> Option<PathBuf> {
    let usable = !feature_id.is_empty()
        && feature_id != "."
        && feature_id != ".."
        && !feature_id.contains(['/', '\\', '\0']);
    usable.then(|| fast_gate_dir(db_path).join(feature_id))
}

/// Record that the fast gate passed for `feature_id` with its branch at `sha`.
///
/// One file per feature, replaced by rename, so concurrent units of one run
/// never write the same bytes and a reader never sees half of a sha.
pub fn record_fast_gate(db_path: &Path, feature_id: &str, sha: &str) -> Result<(), String> {
    let path = fast_gate_file(db_path, feature_id)
        .ok_or_else(|| format!("{feature_id:?} is not a usable feature id for a gate record"))?;
    let dir = fast_gate_dir(db_path);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let scratch = dir.join(format!(".{feature_id}.{}", std::process::id()));
    std::fs::write(&scratch, format!("{}\n", sha.trim()))
        .and_then(|()| std::fs::rename(&scratch, &path))
        .map_err(|e| format!("could not write {}: {e}", path.display()))
}

/// The head `feature_id`'s fast gate last passed at, if one was recorded.
pub fn fast_gate_sha(db_path: &Path, feature_id: &str) -> Option<String> {
    let text = std::fs::read_to_string(fast_gate_file(db_path, feature_id)?).ok()?;
    let sha = text.trim();
    (!sha.is_empty()).then(|| sha.to_string())
}

/// CI ran at the branch head and did not pass, and no later run is under way.
/// An interrupted run is not a failure: sync runs it again.
pub fn ci_failed_at_head(dep: &Feature) -> bool {
    dep.branch_sha.is_some()
        && dep.ci_head_sha == dep.branch_sha
        && !dep.ci_checks_green
        && !dep.ci_interrupted
        && !dep.ci_run_active()
}

/// Whether a dependent may be built on `dep`'s branch while `dep` waits to
/// merge. `gate_sha` is the head [`record_fast_gate`] holds for `dep`.
///
/// A dependency that is only specced has no branch to build on; one whose
/// gate evidence names another head has moved since the gate passed; one whose
/// CI failed will be reworked, and what is built on it would be rebuilt.
pub fn dependency_stackable(dep: &Feature, gate_sha: Option<&str>) -> bool {
    matches!(
        dep.status,
        FeatureStatus::Coded | FeatureStatus::Qa | FeatureStatus::InProgress
    ) && !dep.draft
        && dep.branch_sha.is_some()
        && gate_sha.is_some()
        && gate_sha == dep.branch_sha.as_deref()
        && !ci_failed_at_head(dep)
}

fn is_done(features: &HashMap<String, Feature>, id: &str) -> bool {
    features.get(id).is_some_and(|f| f.status.is_done())
}

/// The dependencies of `feature_id` that have not merged, in the feature's
/// own order. An id the plan does not hold counts as open.
pub fn open_dependencies<'a>(
    features: &'a HashMap<String, Feature>,
    feature_id: &str,
) -> Vec<&'a str> {
    features
        .get(feature_id)
        .map(|f| {
            f.dependencies
                .iter()
                .filter(|dep| !is_done(features, dep))
                .map(String::as_str)
                .collect()
        })
        .unwrap_or_default()
}

/// How many stacked links lie under `feature_id`: zero when every dependency
/// is merged, one when it stands on a dependency that is itself ordinary, and
/// so on. `None` when it cannot stack within `max_depth`, because it has
/// several open dependencies (one branch is the base), because an open
/// dependency is not [`dependency_stackable`], or because the chain is deeper
/// than allowed.
pub fn stack_depth(
    features: &HashMap<String, Feature>,
    feature_id: &str,
    max_depth: usize,
    gate_sha: &dyn Fn(&str) -> Option<String>,
) -> Option<usize> {
    // An unresolved external dependency is never stackable: there is no
    // branch in this plan to stand on (`forgectl-external-plan-dependency`).
    if features
        .get(feature_id)
        .is_some_and(|f| !crate::dag::unresolved_external_dependencies(f).is_empty())
    {
        return None;
    }
    let open = open_dependencies(features, feature_id);
    match open.as_slice() {
        [] => features.contains_key(feature_id).then_some(0),
        [dep_id] => {
            if max_depth == 0 {
                return None;
            }
            let dep = features.get(*dep_id)?;
            if !dependency_stackable(dep, gate_sha(dep_id).as_deref()) {
                return None;
            }
            stack_depth(features, dep_id, max_depth - 1, gate_sha).map(|below| below + 1)
        }
        _ => None,
    }
}

/// The looser sibling of [`crate::feature_deps_closed`]: true only for a
/// feature that is not strictly ready and can start stacked on its one open
/// dependency within `max_depth`.
pub fn feature_deps_stackable(
    features: &HashMap<String, Feature>,
    feature_id: &str,
    max_depth: usize,
    gate_sha: &dyn Fn(&str) -> Option<String>,
) -> bool {
    features
        .get(feature_id)
        .is_some_and(|f| !f.status.is_done())
        && !crate::feature_deps_closed(features, feature_id)
        && stack_depth(features, feature_id, max_depth, gate_sha).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feature(id: &str) -> Feature {
        Feature {
            archived_at: None,
            id: id.to_string(),
            problem: format!("problem {id}"),
            branch_name: format!("feature/{id}"),
            status: FeatureStatus::Specced,
            acceptance_criteria: vec!["crit".to_string()],
            checklist: Vec::new(),
            test_plan: vec!["test".to_string()],
            agent_handoff: "do it".to_string(),
            dependencies: Vec::new(),
            kind: crate::model::FeatureKind::Feature,
            risk: 1,
            expected_touchpoints: vec![format!("src/{id}.rs")],
            test_surfaces: Vec::new(),
            branch_sha: None,
            merge_commit: None,
            pending_merge: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            priority_rank: 0,
            barriers: Vec::new(),
            external_dependencies: Vec::new(),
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
            spec_quality: None,
            ci_output: None,
            adopted_ci_evidence: None,
            superseded_merge_commits: Vec::new(),
            force_closes: Vec::new(),
        }
    }

    /// Coded, committed, its CI not yet run at the head.
    fn coded(id: &str) -> Feature {
        let mut f = feature(id);
        f.status = FeatureStatus::Coded;
        f.draft = false;
        f.branch_sha = Some(format!("{id}-head"));
        f
    }

    fn merged(id: &str) -> Feature {
        let mut f = coded(id);
        f.status = FeatureStatus::Merged;
        f.merge_commit = Some("m".to_string());
        f
    }

    fn plan(features: Vec<Feature>) -> HashMap<String, Feature> {
        features.into_iter().map(|f| (f.id.clone(), f)).collect()
    }

    fn depends_on(mut f: Feature, dep: &str) -> Feature {
        f.dependencies.push(dep.to_string());
        f
    }

    /// Gate evidence for every id in `ids`, at the head `coded` gives it.
    fn gated<'a>(ids: &'a [&'a str]) -> impl Fn(&str) -> Option<String> + 'a {
        move |id| ids.contains(&id).then(|| format!("{id}-head"))
    }

    #[test]
    fn the_strict_check_still_refuses_a_dependency_that_is_coded_and_in_ci() {
        let mut a = coded("a");
        a.ci_run_started_at = Some(1);
        a.ci_run_pid = Some(std::process::id());
        let features = plan(vec![a, depends_on(feature("b"), "a")]);
        assert!(
            !crate::feature_deps_closed(&features, "b"),
            "a dependency in CI is not merged, so the strict check stays false"
        );
        assert!(feature_deps_stackable(&features, "b", 2, &gated(&["a"])));
    }

    #[test]
    fn the_strict_check_accepts_only_merged_dependencies() {
        let features = plan(vec![merged("a"), depends_on(feature("b"), "a")]);
        assert!(crate::feature_deps_closed(&features, "b"));
        assert!(
            !feature_deps_stackable(&features, "b", 2, &gated(&["a"])),
            "a feature that is strictly ready is not a stacked candidate"
        );
    }

    #[test]
    fn a_coded_dependency_with_a_passing_gate_is_stackable() {
        let features = plan(vec![coded("a"), depends_on(feature("b"), "a")]);
        assert!(dependency_stackable(&features["a"], Some("a-head")));
        assert!(feature_deps_stackable(&features, "b", 2, &gated(&["a"])));
    }

    #[test]
    fn a_dependency_that_is_only_specced_is_refused() {
        let mut a = feature("a");
        a.branch_sha = Some("a-head".to_string());
        assert_eq!(a.status, FeatureStatus::Specced);
        assert!(
            !dependency_stackable(&a, Some("a-head")),
            "a specced dependency has nothing coded to build on, whatever else is recorded"
        );
        let features = plan(vec![feature("a"), depends_on(feature("b"), "a")]);
        assert!(!feature_deps_stackable(&features, "b", 2, &gated(&["a"])));
    }

    #[test]
    fn a_draft_branch_is_refused_even_when_coded() {
        let mut a = coded("a");
        a.draft = true;
        assert!(!dependency_stackable(&a, Some("a-head")));
    }

    #[test]
    fn a_dependency_without_gate_evidence_at_its_head_is_refused() {
        let a = coded("a");
        assert!(!dependency_stackable(&a, None));
        assert!(
            !dependency_stackable(&a, Some("an-older-head")),
            "evidence for a head the branch has moved past is no evidence"
        );
    }

    #[test]
    fn a_dependency_whose_ci_failed_at_its_head_is_refused() {
        let mut a = coded("a");
        a.ci_head_sha = a.branch_sha.clone();
        a.ci_checks_green = false;
        assert!(ci_failed_at_head(&a));
        assert!(!dependency_stackable(&a, Some("a-head")));

        a.ci_checks_green = true;
        assert!(
            dependency_stackable(&a, Some("a-head")),
            "green, waiting to merge, is fine"
        );

        a.ci_checks_green = false;
        a.ci_interrupted = true;
        assert!(
            dependency_stackable(&a, Some("a-head")),
            "a lost run is run again, not failed"
        );

        a.ci_interrupted = false;
        a.ci_run_started_at = Some(1);
        a.ci_run_pid = Some(std::process::id());
        assert!(
            dependency_stackable(&a, Some("a-head")),
            "a rerun in flight is not a failure"
        );
    }

    #[test]
    fn two_open_dependencies_cannot_both_be_a_base() {
        let mut b = feature("b");
        b.dependencies = vec!["a1".to_string(), "a2".to_string()];
        let features = plan(vec![coded("a1"), coded("a2"), b]);
        assert!(!feature_deps_stackable(
            &features,
            "b",
            2,
            &gated(&["a1", "a2"])
        ));
    }

    #[test]
    fn a_merged_dependency_beside_one_open_dependency_leaves_one_base() {
        let mut b = feature("b");
        b.dependencies = vec!["done".to_string(), "a".to_string()];
        let features = plan(vec![merged("done"), coded("a"), b]);
        assert!(feature_deps_stackable(&features, "b", 2, &gated(&["a"])));
    }

    #[test]
    fn a_chain_is_at_most_max_depth_stacked_features_deep() {
        let features = plan(vec![
            coded("a"),
            depends_on(coded("b"), "a"),
            depends_on(coded("c"), "b"),
            depends_on(feature("d"), "c"),
            depends_on(feature("c2"), "b"),
        ]);
        let gate = gated(&["a", "b", "c"]);
        assert_eq!(stack_depth(&features, "b", 2, &gate), Some(1));
        assert_eq!(stack_depth(&features, "c2", 2, &gate), Some(2));
        assert_eq!(
            stack_depth(&features, "d", 2, &gate),
            None,
            "d would be a third stacked link over a"
        );
        assert_eq!(stack_depth(&features, "d", 3, &gate), Some(3));
        assert!(!feature_deps_stackable(&features, "d", 2, &gate));
    }

    #[test]
    fn a_depth_of_zero_turns_stacking_off() {
        let features = plan(vec![coded("a"), depends_on(feature("b"), "a")]);
        assert!(!feature_deps_stackable(&features, "b", 0, &gated(&["a"])));
    }

    #[test]
    fn a_dependency_the_plan_does_not_hold_is_never_stackable() {
        let features = plan(vec![depends_on(feature("b"), "ghost")]);
        assert!(!feature_deps_stackable(&features, "b", 2, &|_| Some(
            "x".to_string()
        )));
    }

    fn ordered(
        features: &HashMap<String, Feature>,
        caller: &str,
        now: u64,
        gate: &dyn Fn(&str) -> Option<String>,
    ) -> (Vec<String>, Vec<String>) {
        let (groups, barriers) = (HashMap::new(), HashMap::new());
        let gates = crate::barrier::Gated {
            groups: &groups,
            barriers: &barriers,
        };
        (
            crate::dag::ready_ordered(features, &gates, &[], Some(caller), now),
            crate::dag::stackable_ordered(features, &gates, &[], Some(caller), now, 2, gate),
        )
    }

    #[test]
    fn stacked_candidates_are_listed_apart_from_ready_ones_in_pick_order() {
        let mut low = depends_on(feature("low"), "a");
        low.priority_rank = 5;
        let mut high = depends_on(feature("high"), "a");
        high.priority_rank = -5;
        let features = plan(vec![coded("a"), low, high, feature("free")]);
        let (ready, stacked) = ordered(&features, "me", 10, &gated(&["a"]));
        assert!(ready.contains(&"free".to_string()));
        assert!(
            !ready.contains(&"high".to_string()),
            "a stacked candidate is not ready: {ready:?}"
        );
        assert_eq!(stacked, vec!["high".to_string(), "low".to_string()]);
    }

    #[test]
    fn a_stacked_candidate_held_by_another_agent_is_not_offered() {
        let mut b = depends_on(feature("b"), "a");
        b.claimed_by = Some("someone-else".to_string());
        b.claimed_at = Some(10);
        let features = plan(vec![coded("a"), b]);
        let (_, stacked) = ordered(&features, "me", 11, &gated(&["a"]));
        assert!(stacked.is_empty(), "{stacked:?}");
        let (_, mine) = ordered(&features, "someone-else", 11, &gated(&["a"]));
        assert_eq!(mine, vec!["b".to_string()]);
    }

    #[test]
    fn nothing_is_offered_when_the_dependency_has_no_gate_evidence() {
        let features = plan(vec![coded("a"), depends_on(feature("b"), "a")]);
        let (_, stacked) = ordered(&features, "me", 10, &|_| None);
        assert!(stacked.is_empty());
    }

    #[test]
    fn gate_evidence_round_trips_per_feature() {
        let dir = std::env::temp_dir().join(format!("core-fast-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("repo.plan");
        assert_eq!(fast_gate_sha(&db, "a"), None);
        record_fast_gate(&db, "a", "abc123").unwrap();
        record_fast_gate(&db, "b", "def456").unwrap();
        record_fast_gate(&db, "a", "abc124").unwrap();
        assert_eq!(fast_gate_sha(&db, "a").as_deref(), Some("abc124"));
        assert_eq!(fast_gate_sha(&db, "b").as_deref(), Some("def456"));
        assert!(record_fast_gate(&db, "../escape", "x").is_err());
        assert_eq!(fast_gate_sha(&db, "../escape"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
