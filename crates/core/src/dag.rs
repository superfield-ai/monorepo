use std::collections::{HashMap, HashSet};

use crate::types::{CompletionRule, Feature, Group, GroupChild, SelectRecord};

pub fn has_cycle(features: &HashMap<String, Feature>, feature_id: &str, dep: &str) -> bool {
    let mut stack = vec![dep.to_string()];
    let mut visited = HashSet::new();
    while let Some(current) = stack.pop() {
        if current == feature_id {
            return true;
        }
        if !visited.insert(current.clone()) {
            continue;
        }
        if let Some(f) = features.get(&current) {
            for d in &f.dependencies {
                stack.push(d.clone());
            }
        }
    }
    false
}

pub fn feature_deps_closed(features: &HashMap<String, Feature>, feature_id: &str) -> bool {
    features.get(feature_id).is_some_and(|f| {
        f.dependencies
            .iter()
            .all(|dep_id| features.get(dep_id).is_some_and(|d| d.status.is_done()))
    })
}

/// The group whose `children` directly lists this feature (not via a nested
/// group) — the generalization of "the phase a feature belongs to".
fn direct_parent<'a>(groups: &'a HashMap<String, Group>, feature_id: &str) -> Option<&'a Group> {
    let target = GroupChild::Feature(feature_id.to_string());
    groups.values().find(|g| g.children.contains(&target))
}

/// Groups eligible to directly hold a `Feature` — i.e. groups with no
/// `Group` children — sorted by id.
///
/// The generalization of "all phases" for ordering/scoring/bump-target
/// purposes: a group containing sub-groups (the `Release`-equivalent shape)
/// never participated in this scoring before either. A group with zero
/// children at all still counts (an as-yet-empty phase is a valid bump
/// target, same as today), which is why this filters on "has no Group
/// children" rather than "already has a Feature child".
fn sorted_leaf_group_ids(groups: &HashMap<String, Group>) -> Vec<&str> {
    let mut ids: Vec<&str> = groups
        .iter()
        .filter(|(_, g)| !g.children.iter().any(|c| matches!(c, GroupChild::Group(_))))
        .map(|(id, _)| id.as_str())
        .collect();
    ids.sort();
    ids
}

/// Whether `group_id` is done, per its own `CompletionRule` evaluated over
/// its direct children (recursing into nested `Group` children).
pub fn group_complete(features: &HashMap<String, Feature>, groups: &HashMap<String, Group>, group_id: &str) -> bool {
    let group = match groups.get(group_id) {
        Some(g) => g,
        None => return false,
    };
    let done_count = group
        .children
        .iter()
        .filter(|c| match c {
            GroupChild::Feature(fid) => features.get(fid).is_some_and(|f| f.status.is_done()),
            GroupChild::Group(gid) => group_complete(features, groups, gid),
        })
        .count();
    let total = group.children.len();
    match group.completion {
        CompletionRule::AllChildrenDone => done_count == total,
        CompletionRule::AnyChildDone => done_count >= 1,
        CompletionRule::NOfM(n) => done_count >= n as usize,
    }
}

pub fn group_blocked(features: &HashMap<String, Feature>, groups: &HashMap<String, Group>, group_id: &str) -> Vec<String> {
    let mut blockers = Vec::new();
    if let Some(group) = groups.get(group_id) {
        for dep_id in &group.depends_on {
            if !group_complete(features, groups, dep_id) {
                blockers.push(dep_id.clone());
            }
        }
    }
    blockers
}

/// Cycle detection over `Group.depends_on` edges — the group-level
/// counterpart of `has_cycle` for feature dependencies. No prior art existed
/// for phases; this is new coverage this refactor adds.
pub fn has_group_depends_cycle(groups: &HashMap<String, Group>, group_id: &str, dep: &str) -> bool {
    let mut stack = vec![dep.to_string()];
    let mut visited = HashSet::new();
    while let Some(current) = stack.pop() {
        if current == group_id {
            return true;
        }
        if !visited.insert(current.clone()) {
            continue;
        }
        if let Some(g) = groups.get(&current) {
            for d in &g.depends_on {
                stack.push(d.clone());
            }
        }
    }
    false
}

/// Cycle detection over `Group` containment (`GroupChild::Group` edges) —
/// whether `group_id` transitively contains itself via `child`.
pub fn has_group_containment_cycle(groups: &HashMap<String, Group>, group_id: &str, child: &str) -> bool {
    let mut stack = vec![child.to_string()];
    let mut visited = HashSet::new();
    while let Some(current) = stack.pop() {
        if current == group_id {
            return true;
        }
        if !visited.insert(current.clone()) {
            continue;
        }
        if let Some(g) = groups.get(&current) {
            for c in &g.children {
                if let GroupChild::Group(gid) = c {
                    stack.push(gid.clone());
                }
            }
        }
    }
    false
}

pub fn ready_features(features: &HashMap<String, Feature>, groups: &HashMap<String, Group>) -> Vec<String> {
    let mut ready = Vec::new();
    for (id, feature) in features {
        if feature.status.is_done() {
            continue;
        }
        if !feature_deps_closed(features, id) {
            continue;
        }
        if let Some(group_id) = direct_parent(groups, id).map(|g| g.id.clone()) {
            if !group_blocked(features, groups, &group_id).is_empty() {
                continue;
            }
        }
        ready.push(id.clone());
    }
    ready
}

/// Why a feature is not ready to merge; empty means ready.
///
/// `compliance_configured` says whether a compliance command exists at all. An
/// optional gate nobody turned on must not block a merge: its verdict sits at
/// `None`, which `is_acceptable()` rejects, so without this every feature was
/// permanently blocked by a check that never ran.
pub fn check_merge_ready(
    features: &HashMap<String, Feature>,
    feature_id: &str,
    compliance_configured: bool,
) -> Vec<&'static str> {
    let f = match features.get(feature_id) {
        Some(f) => f,
        None => return vec!["feature-not-found"],
    };
    if f.status.is_done() {
        return vec!["already-done"];
    }
    let mut reasons = Vec::new();
    if f.draft {
        reasons.push("branch-has-no-commits");
    }
    if f.acceptance_criteria.is_empty() {
        reasons.push("acceptance-criteria-empty");
    }
    if f.branch_behind {
        reasons.push("branch-behind");
    }
    if !f.ci_checks_green {
        reasons.push("checks-not-green");
    }
    // Only a real failure: tests collected but none run. Zero collected means
    // the CI command reports no count, which is unknown rather than bad.
    if f.ci_tests_collected > 0 && f.ci_tests_executed == 0 {
        reasons.push("tests-did-not-execute");
    }
    if compliance_configured {
        if !f.compliance_verdict.is_acceptable() {
            reasons.push("compliance-fail");
        }
        if f.compliance_head_sha.as_deref() != f.branch_sha.as_deref() {
            reasons.push("compliance-stale");
        }
    }
    if !f.review_verdict.is_acceptable() {
        reasons.push("review-fail");
    }
    if f.review_head_sha.as_deref() != f.branch_sha.as_deref() {
        reasons.push("review-stale");
    }
    if f.branch_sha.is_none() {
        reasons.push("no-branch");
    }
    if !f.mergeable && f.branch_sha.is_some() {
        reasons.push("branch-not-mergeable");
    }
    reasons
}

pub fn select_next(features: &HashMap<String, Feature>, groups: &HashMap<String, Group>) -> Option<String> {
    let ready = ready_features(features, groups);
    if ready.is_empty() {
        return None;
    }

    let sorted_leaf_ids = sorted_leaf_group_ids(groups);

    let mut scored: Vec<(String, u8)> = ready
        .into_iter()
        .filter_map(|id| {
            let f = features.get(&id)?;
            let group_order = sorted_leaf_ids
                .iter()
                .position(|gid| {
                    groups.get(*gid)
                        .map(|g| g.children.contains(&GroupChild::Feature(id.clone())))
                        .unwrap_or(false)
                })
                .unwrap_or(99) as u8;
            Some((id, group_order.saturating_mul(10).saturating_add(f.risk)))
        })
        .collect();
    scored.sort_by_key(|(_, score)| *score);
    scored.into_iter().next().map(|(id, _)| id)
}

pub fn select_batch(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
    history: &[SelectRecord],
    max_speculative: usize,
) -> Vec<String> {
    let mut result = Vec::new();
    let sorted_leaf_ids = sorted_leaf_group_ids(groups);

    let is_spin = |fid: &str| -> bool {
        let recent: Vec<&SelectRecord> = history.iter()
            .rev()
            .filter(|r| r.feature_id == fid)
            .take(3)
            .collect();
        if recent.len() < 3 { return false; }
        let sha = &recent[0].branch_sha;
        recent.iter().all(|r| r.branch_sha == *sha)
    };

    // Immediately: any feature with bumped_now=true, deps closed, not done
    let mut immediate: Vec<&str> = features.iter()
        .filter(|(id, f)| {
            f.bumped_now && !f.status.is_done() && feature_deps_closed(features, id) && !is_spin(id)
        })
        .map(|(id, _)| id.as_str())
        .collect();
    immediate.sort();
    for fid in immediate {
        result.push(fid.to_string());
    }

    // Primary: first feature in plan order with deps closed, group unblocked, not spinning
    if result.is_empty() {
        for gid in &sorted_leaf_ids {
            let group = match groups.get(*gid) { Some(g) => g, None => continue };
            if !group_blocked(features, groups, gid).is_empty() { continue; }
            for child in &group.children {
                let fid = match child { GroupChild::Feature(fid) => fid, GroupChild::Group(_) => continue };
                let f = match features.get(fid) { Some(f) => f, None => continue };
                if f.status.is_done() { continue; }
                if !feature_deps_closed(features, fid) { continue; }
                if is_spin(fid) { continue; }
                result.push(fid.clone());
                break;
            }
            if !result.is_empty() { break; }
        }
    }

    // Speculative: any feature with deps closed, parallel_safe, not in primary's group, not spinning
    let primary_group = result.first().and_then(|fid| direct_parent(groups, fid)).map(|g| g.id.clone());

    let mut candidates: Vec<(String, u8)> = features.iter()
        .filter_map(|(id, f)| {
            if f.status.is_done() { return None; }
            if !f.parallel_safe { return None; }
            if !feature_deps_closed(features, id) { return None; }
            if result.contains(id) { return None; }
            if is_spin(id) { return None; }
            // Speculative features must be in an unblocked group
            let group_id = direct_parent(groups, id).map(|g| g.id.clone());
            if let Some(ref gid) = group_id {
                if !group_blocked(features, groups, gid).is_empty() { return None; }
                // Skip features in the same group as primary (those should have been picked as primary)
                if primary_group.as_ref() == Some(gid) { return None; }
            }
            let group_order = sorted_leaf_ids.iter()
                .position(|gid| groups.get(*gid).map(|g| g.children.contains(&GroupChild::Feature(id.clone()))).unwrap_or(false))
                .unwrap_or(99) as u8;
            Some((id.clone(), group_order.saturating_mul(10).saturating_add(f.risk)))
        })
        .collect();
    candidates.sort_by_key(|(_, score)| *score);

    for (id, _) in candidates {
        if result.len() > max_speculative { break; }
        result.push(id);
    }

    result
}

pub fn group_position(features: &HashMap<String, Feature>, groups: &HashMap<String, Group>, feature_id: &str) -> Option<String> {
    let _f = features.get(feature_id)?;
    let group = direct_parent(groups, feature_id)?;

    let sorted_leaf_ids = sorted_leaf_group_ids(groups);

    let group_order = sorted_leaf_ids
        .iter()
        .position(|gid| *gid == group.id)
        .unwrap_or(0)
        + 1;
    let feature_children: Vec<&String> = group.children.iter()
        .filter_map(|c| match c { GroupChild::Feature(fid) => Some(fid), GroupChild::Group(_) => None })
        .collect();
    let pos_in_group = feature_children
        .iter()
        .position(|fid| *fid == feature_id)
        .unwrap_or(0)
        + 1;
    let blocked = group_blocked(features, groups, &group.id);
    let deps_closed = feature_deps_closed(features, feature_id);

    Some(format!(
        "group {} '{}' (#{}/{}), pos {}/{}, deps_closed={}, blocked=[{}]",
        group.id,
        group.name,
        group_order,
        sorted_leaf_ids.len(),
        pos_in_group,
        feature_children.len(),
        deps_closed,
        blocked.join(", ")
    ))
}

pub fn bump_to_soonest(
    features: &HashMap<String, Feature>,
    groups: &HashMap<String, Group>,
    feature_id: &str,
) -> Option<String> {
    let f = features.get(feature_id)?;
    if f.status.is_done() { return None; }
    if !feature_deps_closed(features, feature_id) { return None; }

    let sorted_leaf_ids = sorted_leaf_group_ids(groups);

    let current_group = direct_parent(groups, feature_id).map(|g| g.id.clone());

    for gid in &sorted_leaf_ids {
        let group = match groups.get(*gid) { Some(g) => g, None => continue };
        if !group_blocked(features, groups, gid).is_empty() { continue; }
        if current_group.as_deref() == Some(*gid) { continue; }
        if group.children.contains(&GroupChild::Feature(feature_id.to_string())) { continue; }
        return Some(gid.to_string());
    }
    None
}

pub fn audit_features(features: &HashMap<String, Feature>, groups: &HashMap<String, Group>) -> Vec<String> {
    let mut issues = Vec::new();
    for (id, f) in features {
        if f.status.is_done() {
            continue;
        }
        if f.acceptance_criteria.is_empty() {
            issues.push(format!("{}: missing acceptance_criteria", id));
        }
        if f.test_plan.is_empty() {
            issues.push(format!("{}: missing test_plan", id));
        }
        if f.problem.is_empty() {
            issues.push(format!("{}: missing problem", id));
        }
        if f.risk == 0 || f.risk > 10 {
            issues.push(format!("{}: risk {} out of range 1-10", id, f.risk));
        }
        let as_child = GroupChild::Feature(id.clone());
        if !groups.values().any(|g| g.children.contains(&as_child)) {
            issues.push(format!("{}: not assigned to any group", id));
        }
    }
    issues
}

pub fn audit_groups(features: &HashMap<String, Feature>, groups: &HashMap<String, Group>) -> Vec<String> {
    let mut issues = Vec::new();
    for (id, g) in groups {
        if g.goal.is_empty() {
            issues.push(format!("{}: missing goal", id));
        }
        if g.children.is_empty() {
            issues.push(format!("{}: no children", id));
        }
        for dep in &g.depends_on {
            if !groups.contains_key(dep) {
                issues.push(format!("{}: depends on nonexistent group '{}'", id, dep));
            }
        }
        for child in &g.children {
            match child {
                GroupChild::Feature(fid) => {
                    if !features.contains_key(fid) {
                        issues.push(format!("{}: references missing feature '{}'", id, fid));
                    }
                }
                GroupChild::Group(gid) => {
                    if !groups.contains_key(gid) {
                        issues.push(format!("{}: references missing group '{}'", id, gid));
                    }
                }
            }
        }
    }
    issues
}

pub fn audit_gates(features: &HashMap<String, Feature>) -> Vec<String> {
    let mut issues = Vec::new();
    for (id, f) in features {
        if f.status.is_done() {
            continue;
        }
        if f.branch_sha.is_some() {
            if f.compliance_head_sha.as_deref() != f.branch_sha.as_deref() {
                issues.push(format!(
                    "{}: compliance SHA stale (compliance={}, branch={})",
                    id,
                    f.compliance_head_sha.as_deref().unwrap_or("none"),
                    f.branch_sha.as_deref().unwrap_or("none")
                ));
            }
            if f.review_head_sha.as_deref() != f.branch_sha.as_deref() {
                issues.push(format!(
                    "{}: review SHA stale (review={}, branch={})",
                    id,
                    f.review_head_sha.as_deref().unwrap_or("none"),
                    f.branch_sha.as_deref().unwrap_or("none")
                ));
            }
        }
    }
    issues
}

pub fn evaluate_condition_on(
    response: &serde_json::Value,
    branches: &[crate::types::FlowBranch],
) -> Option<String> {
    for branch in branches {
        if crate::conditions::evaluate_condition(&branch.condition, response) {
            return Some(branch.goto.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::GateVerdict;

    fn make_feature(id: &str) -> Feature {
        Feature {
            id: id.to_string(), problem: format!("problem {}", id),
            branch_name: format!("feature/{}", id), status: crate::model::FeatureStatus::Proposed,
            acceptance_criteria: vec!["crit 1".to_string()], test_plan: vec!["test 1".to_string()],
            agent_handoff: "do stuff".to_string(), dependencies: Vec::new(), parallel_safe: false,
            parallel_group: None, kind: crate::model::FeatureKind::Feature, risk: 5,
            expected_touchpoints: Vec::new(), test_surfaces: Vec::new(),
            branch_sha: None, draft: true, mergeable: false, branch_behind: false,
            adhoc: false, bumped_now: false,
            ci_checks_green: false, ci_tests_collected: 0, ci_tests_executed: 0,
            compliance_verdict: GateVerdict::None, compliance_head_sha: None,
            review_verdict: GateVerdict::None, review_head_sha: None, spec_quality: None, ci_output: None,
        }
    }

    #[test]
    fn has_cycle_test() {
        let mut features = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        features.insert("b".to_string(), make_feature("b"));
        features.insert("c".to_string(), {
            let mut f = make_feature("c");
            f.dependencies = vec!["b".to_string()];
            f
        });
        assert!(!has_cycle(&features, "a", "b"));
        assert!(!has_cycle(&features, "a", "c"));
        assert!(has_cycle(&features, "a", "a"));
        assert!(has_cycle(&features, "b", "c"));
    }

    fn make_group(id: &str) -> Group {
        Group {
            id: id.to_string(), name: format!("Group {}", id), goal: "g".to_string(),
            children: Vec::new(), depends_on: Vec::new(),
            completion: CompletionRule::AllChildrenDone,
            parallelizable: true, serialization_reason: None,
            parallel_groups: Vec::new(), scout_feature_id: None,
        }
    }

    #[test]
    fn ready_features_test() {
        let mut features = HashMap::new();
        let groups = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        features.insert("b".to_string(), {
            let mut f = make_feature("b");
            f.dependencies = vec!["a".to_string()];
            f
        });
        assert_eq!(ready_features(&features, &groups), vec!["a"]);
    }

    #[test]
    fn check_merge_ready_test() {
        let mut features = HashMap::new();
        let mut f = make_feature("a");
        f.status = crate::model::FeatureStatus::Qa;
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        f.mergeable = true;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.compliance_verdict = GateVerdict::Pass;
        f.compliance_head_sha = Some("abc".to_string());
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("abc".to_string());
        features.insert("a".to_string(), f);
        assert!(check_merge_ready(&features, "a", false).is_empty());
    }

    #[test]
    fn check_merge_ready_acceptance_criteria_empty() {
        let mut features = HashMap::new();
        let mut f = make_feature("a");
        f.acceptance_criteria = Vec::new();
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        f.mergeable = true;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.compliance_verdict = GateVerdict::Pass;
        f.compliance_head_sha = Some("abc".to_string());
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("abc".to_string());
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false);
        assert!(reasons.contains(&"acceptance-criteria-empty"));
    }

    #[test]
    fn check_merge_ready_branch_behind() {
        let mut features = HashMap::new();
        let mut f = make_merge_ready_feature("a");
        f.branch_behind = true;
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false);
        assert!(reasons.contains(&"branch-behind"));
    }

    #[test]
    fn select_batch_returns_primary_and_speculative() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let mut a = make_feature("a"); a.parallel_safe = false;
        let mut b = make_feature("b"); b.parallel_safe = true;
        let mut c = make_feature("c"); c.parallel_safe = true;
        features.insert("a".to_string(), a);
        features.insert("b".to_string(), b);
        features.insert("c".to_string(), c);
        let mut g1 = make_group("p1"); g1.children = vec![GroupChild::Feature("a".to_string())];
        let mut g2 = make_group("p2"); g2.children = vec![GroupChild::Feature("b".to_string()), GroupChild::Feature("c".to_string())];
        groups.insert("p1".to_string(), g1);
        groups.insert("p2".to_string(), g2);
        let batch = select_batch(&features, &groups, &[], 2);
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[0], "a");
    }

    #[test]
    fn select_batch_skips_spinning() {
        let mut features = HashMap::new();
        let mut groups = HashMap::new();
        let mut a = make_feature("a"); a.parallel_safe = true;
        a.branch_sha = Some("sha1".to_string());
        features.insert("a".to_string(), a);
        let mut g1 = make_group("p1"); g1.children = vec![GroupChild::Feature("a".to_string())];
        groups.insert("p1".to_string(), g1);
        let history: Vec<SelectRecord> = (0..3).map(|i| SelectRecord {
            feature_id: "a".to_string(), branch_sha: "sha1".to_string(), timestamp: i,
        }).collect();
        let batch = select_batch(&features, &groups, &history, 2);
        assert!(batch.is_empty());
    }

    // --- Group nesting (new coverage: no equivalent existed for Phase/Release) ---

    #[test]
    fn group_complete_recurses_through_nested_groups() {
        let mut features = HashMap::new();
        let mut a = make_feature("a"); a.status = crate::model::FeatureStatus::Merged;
        features.insert("a".to_string(), a);
        features.insert("b".to_string(), make_feature("b"));

        let mut groups = HashMap::new();
        let mut leaf1 = make_group("leaf1"); leaf1.children = vec![GroupChild::Feature("a".to_string())];
        let mut leaf2 = make_group("leaf2"); leaf2.children = vec![GroupChild::Feature("b".to_string())];
        let mut top = make_group("top"); top.children = vec![GroupChild::Group("leaf1".to_string()), GroupChild::Group("leaf2".to_string())];
        groups.insert("leaf1".to_string(), leaf1);
        groups.insert("leaf2".to_string(), leaf2);
        groups.insert("top".to_string(), top);

        // leaf1 done (a merged), leaf2 not done (b proposed) => top not done
        assert!(group_complete(&features, &groups, "leaf1"));
        assert!(!group_complete(&features, &groups, "leaf2"));
        assert!(!group_complete(&features, &groups, "top"));

        // finish b => leaf2 done => top done
        features.get_mut("b").unwrap().status = crate::model::FeatureStatus::Wontfix;
        assert!(group_complete(&features, &groups, "leaf2"));
        assert!(group_complete(&features, &groups, "top"));
    }

    #[test]
    fn completion_rule_any_child_done() {
        let mut features = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        let mut b = make_feature("b"); b.status = crate::model::FeatureStatus::Merged;
        features.insert("b".to_string(), b);

        let mut groups = HashMap::new();
        let mut g = make_group("g");
        g.completion = CompletionRule::AnyChildDone;
        g.children = vec![GroupChild::Feature("a".to_string()), GroupChild::Feature("b".to_string())];
        groups.insert("g".to_string(), g);
        assert!(group_complete(&features, &groups, "g"));

        // zero children: AnyChildDone has nothing to be done, unlike AllChildrenDone's vacuous true
        let mut empty = make_group("empty");
        empty.completion = CompletionRule::AnyChildDone;
        groups.insert("empty".to_string(), empty);
        assert!(!group_complete(&features, &groups, "empty"));
    }

    #[test]
    fn completion_rule_n_of_m() {
        let mut features = HashMap::new();
        for (id, done) in [("a", true), ("b", true), ("c", false)] {
            let mut f = make_feature(id);
            if done { f.status = crate::model::FeatureStatus::Merged; }
            features.insert(id.to_string(), f);
        }
        let mut groups = HashMap::new();
        let mut g = make_group("g");
        g.completion = CompletionRule::NOfM(2);
        g.children = vec![GroupChild::Feature("a".to_string()), GroupChild::Feature("b".to_string()), GroupChild::Feature("c".to_string())];
        groups.insert("g".to_string(), g);
        assert!(group_complete(&features, &groups, "g"));

        groups.get_mut("g").unwrap().completion = CompletionRule::NOfM(3);
        assert!(!group_complete(&features, &groups, "g"));
    }

    #[test]
    fn completion_rule_all_children_done_vacuous_for_empty() {
        let features = HashMap::new();
        let mut groups = HashMap::new();
        groups.insert("empty".to_string(), make_group("empty"));
        assert!(group_complete(&features, &groups, "empty"));
    }

    #[test]
    fn group_complete_four_levels_deep() {
        let mut features = HashMap::new();
        features.insert("leaf".to_string(), make_feature("leaf"));
        let mut groups = HashMap::new();
        let mut g1 = make_group("g1"); g1.children = vec![GroupChild::Feature("leaf".to_string())];
        let mut g2 = make_group("g2"); g2.children = vec![GroupChild::Group("g1".to_string())];
        let mut g3 = make_group("g3"); g3.children = vec![GroupChild::Group("g2".to_string())];
        let mut g4 = make_group("g4"); g4.children = vec![GroupChild::Group("g3".to_string())];
        groups.insert("g1".to_string(), g1);
        groups.insert("g2".to_string(), g2);
        groups.insert("g3".to_string(), g3);
        groups.insert("g4".to_string(), g4);

        assert!(!group_complete(&features, &groups, "g4"));
        features.get_mut("leaf").unwrap().status = crate::model::FeatureStatus::Merged;
        assert!(group_complete(&features, &groups, "g1"));
        assert!(group_complete(&features, &groups, "g2"));
        assert!(group_complete(&features, &groups, "g3"));
        assert!(group_complete(&features, &groups, "g4"));
    }

    #[test]
    fn group_complete_asymmetric_depth_branches_independent() {
        let mut features = HashMap::new();
        features.insert("shallow".to_string(), make_feature("shallow"));
        features.insert("deep".to_string(), make_feature("deep"));
        let mut groups = HashMap::new();
        let mut shallow = make_group("shallow_leaf"); shallow.children = vec![GroupChild::Feature("shallow".to_string())];
        let mut deep_leaf = make_group("deep_leaf"); deep_leaf.children = vec![GroupChild::Feature("deep".to_string())];
        let mut deep_mid = make_group("deep_mid"); deep_mid.children = vec![GroupChild::Group("deep_leaf".to_string())];
        let mut root = make_group("root");
        root.children = vec![GroupChild::Group("shallow_leaf".to_string()), GroupChild::Group("deep_mid".to_string())];
        groups.insert("shallow_leaf".to_string(), shallow);
        groups.insert("deep_leaf".to_string(), deep_leaf);
        groups.insert("deep_mid".to_string(), deep_mid);
        groups.insert("root".to_string(), root);

        features.get_mut("shallow").unwrap().status = crate::model::FeatureStatus::Merged;
        // shallow branch complete, deep branch not => root not complete
        assert!(group_complete(&features, &groups, "shallow_leaf"));
        assert!(!group_complete(&features, &groups, "deep_mid"));
        assert!(!group_complete(&features, &groups, "root"));

        features.get_mut("deep").unwrap().status = crate::model::FeatureStatus::Merged;
        assert!(group_complete(&features, &groups, "root"));
    }

    #[test]
    fn group_depends_cycle_direct_and_transitive() {
        let mut groups = HashMap::new();
        groups.insert("a".to_string(), make_group("a"));
        groups.insert("b".to_string(), make_group("b"));
        groups.insert("c".to_string(), {
            let mut g = make_group("c"); g.depends_on = vec!["b".to_string()]; g
        });
        // mirrors dag.rs's has_cycle_test: c already depends on b.
        assert!(!has_group_depends_cycle(&groups, "a", "b")); // a->b would not cycle back
        assert!(!has_group_depends_cycle(&groups, "a", "c")); // a->c->b, no path back to a
        assert!(has_group_depends_cycle(&groups, "a", "a"));  // self
        assert!(has_group_depends_cycle(&groups, "b", "c"));  // b->c->b would cycle
    }

    #[test]
    fn group_containment_cycle_direct_and_transitive() {
        let mut groups = HashMap::new();
        let mut a = make_group("a"); a.children = vec![GroupChild::Group("b".to_string())];
        let b = make_group("b");
        groups.insert("a".to_string(), a.clone());
        groups.insert("b".to_string(), b);
        // a contains b; does a contain a (direct self)?
        assert!(has_group_containment_cycle(&groups, "a", "a"));
        // does b transitively contain a, if we point b -> a?
        groups.get_mut("b").unwrap().children = vec![GroupChild::Group("a".to_string())];
        assert!(has_group_containment_cycle(&groups, "a", "b"));
        a.children = vec![];
        groups.insert("a".to_string(), a);
        groups.get_mut("b").unwrap().children = vec![];
        assert!(!has_group_containment_cycle(&groups, "a", "b"));
    }

    #[test]
    fn audit_groups_catches_dangling_group_child() {
        let features = HashMap::new();
        let mut groups = HashMap::new();
        let mut g = make_group("g");
        g.children = vec![GroupChild::Group("missing".to_string())];
        groups.insert("g".to_string(), g);
        let issues = audit_groups(&features, &groups);
        assert!(issues.iter().any(|i| i.contains("missing group 'missing'")));
    }

    #[test]
    fn group_position_and_bump_to_soonest_at_three_level_nesting() {
        let mut features = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        let mut groups = HashMap::new();
        let mut phase1 = make_group("phase1"); phase1.children = vec![GroupChild::Feature("a".to_string())];
        let phase2 = make_group("phase2");
        let mut release = make_group("release");
        release.children = vec![GroupChild::Group("phase1".to_string()), GroupChild::Group("phase2".to_string())];
        groups.insert("phase1".to_string(), phase1);
        groups.insert("phase2".to_string(), phase2);
        groups.insert("release".to_string(), release);

        // group_position finds the leaf group ("phase1"), ignoring the non-leaf "release" wrapper
        let pos = group_position(&features, &groups, "a").unwrap();
        assert!(pos.starts_with("group phase1"), "pos was: {}", pos);

        // bump_to_soonest only considers leaf groups too — phase2 is the only other one
        let target = bump_to_soonest(&features, &groups, "a").unwrap();
        assert_eq!(target, "phase2");
    }

    fn make_merge_ready_feature(id: &str) -> Feature {
        let mut f = make_feature(id);
        f.status = crate::model::FeatureStatus::Qa;
        f.branch_sha = Some("abc".to_string());
        f.draft = false;
        f.mergeable = true;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.compliance_verdict = GateVerdict::Pass;
        f.compliance_head_sha = Some("abc".to_string());
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("abc".to_string());
        f
    }
}
