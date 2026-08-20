use std::collections::{HashMap, HashSet};

use crate::types::{Feature, Phase, SelectRecord};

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

pub fn phase_complete(features: &HashMap<String, Feature>, phases: &HashMap<String, Phase>, phase_id: &str) -> bool {
    match phases.get(phase_id) {
        Some(phase) => phase
            .feature_ids
            .iter()
            .all(|fid| features.get(fid).is_some_and(|f| f.status.is_done())),
        None => false,
    }
}

pub fn phase_blocked(features: &HashMap<String, Feature>, phases: &HashMap<String, Phase>, phase_id: &str) -> Vec<String> {
    let mut blockers = Vec::new();
    if let Some(phase) = phases.get(phase_id) {
        for dep_id in &phase.depends_on {
            if !phase_complete(features, phases, dep_id) {
                blockers.push(dep_id.clone());
            }
        }
    }
    blockers
}

pub fn ready_features(features: &HashMap<String, Feature>, phases: &HashMap<String, Phase>) -> Vec<String> {
    let mut ready = Vec::new();
    for (id, feature) in features {
        if feature.status.is_done() {
            continue;
        }
        if !feature_deps_closed(features, id) {
            continue;
        }
        if let Some(phase_id) = phases
            .values()
            .find(|p| p.feature_ids.contains(id))
            .map(|p| p.id.clone())
        {
            if !phase_blocked(features, phases, &phase_id).is_empty() {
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

pub fn select_next(features: &HashMap<String, Feature>, phases: &HashMap<String, Phase>) -> Option<String> {
    let ready = ready_features(features, phases);
    if ready.is_empty() {
        return None;
    }

    let sorted_phase_ids: Vec<&str> = {
        let mut ids: Vec<&str> = phases.keys().map(|s| s.as_str()).collect();
        ids.sort();
        ids
    };

    let mut scored: Vec<(String, u8)> = ready
        .into_iter()
        .filter_map(|id| {
            let f = features.get(&id)?;
            let phase_order = sorted_phase_ids
                .iter()
                .position(|pid| {
                    phases.get(*pid)
                        .map(|p| p.feature_ids.contains(&id))
                        .unwrap_or(false)
                })
                .unwrap_or(99) as u8;
            Some((id, phase_order.saturating_mul(10).saturating_add(f.risk)))
        })
        .collect();
    scored.sort_by_key(|(_, score)| *score);
    scored.into_iter().next().map(|(id, _)| id)
}

pub fn select_batch(
    features: &HashMap<String, Feature>,
    phases: &HashMap<String, Phase>,
    history: &[SelectRecord],
    max_speculative: usize,
) -> Vec<String> {
    let mut result = Vec::new();
    let sorted_phase_ids: Vec<&str> = {
        let mut ids: Vec<&str> = phases.keys().map(|s| s.as_str()).collect();
        ids.sort();
        ids
    };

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

    // Primary: first feature in plan order with deps closed, phase unblocked, not spinning
    if result.is_empty() {
        for pid in &sorted_phase_ids {
            let phase = match phases.get(*pid) { Some(p) => p, None => continue };
            if !phase_blocked(features, phases, pid).is_empty() { continue; }
            for fid in &phase.feature_ids {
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

    // Speculative: any feature with deps closed, parallel_safe, not in primary's phase, not spinning
    let primary_phase = result.first().and_then(|fid| {
        phases.values().find(|p| p.feature_ids.contains(fid)).map(|p| p.id.clone())
    });

    let mut candidates: Vec<(String, u8)> = features.iter()
        .filter_map(|(id, f)| {
            if f.status.is_done() { return None; }
            if !f.parallel_safe { return None; }
            if !feature_deps_closed(features, id) { return None; }
            if result.contains(id) { return None; }
            if is_spin(id) { return None; }
            // Speculative features must be in an unblocked phase
            let phase_id = phases.values().find(|p| p.feature_ids.contains(id)).map(|p| p.id.clone());
            if let Some(ref pid) = phase_id {
                if !phase_blocked(features, phases, pid).is_empty() { return None; }
                // Skip features in the same phase as primary (those should have been picked as primary)
                if primary_phase.as_ref() == Some(pid) { return None; }
            }
            let phase_order = sorted_phase_ids.iter()
                .position(|pid| phases.get(*pid).map(|p| p.feature_ids.contains(id)).unwrap_or(false))
                .unwrap_or(99) as u8;
            Some((id.clone(), phase_order.saturating_mul(10).saturating_add(f.risk)))
        })
        .collect();
    candidates.sort_by_key(|(_, score)| *score);

    for (id, _) in candidates {
        if result.len() > max_speculative { break; }
        result.push(id);
    }

    result
}

pub fn phase_position(features: &HashMap<String, Feature>, phases: &HashMap<String, Phase>, feature_id: &str) -> Option<String> {
    let _f = features.get(feature_id)?;
    let phase = phases
        .values()
        .find(|p| p.feature_ids.iter().any(|f| f == feature_id))?;

    let sorted_phase_ids: Vec<&str> = {
        let mut ids: Vec<&str> = phases.keys().map(|s| s.as_str()).collect();
        ids.sort();
        ids
    };

    let phase_order = sorted_phase_ids
        .iter()
        .position(|pid| *pid == phase.id)
        .unwrap_or(0)
        + 1;
    let pos_in_phase = phase
        .feature_ids
        .iter()
        .position(|fid| fid == feature_id)
        .unwrap_or(0)
        + 1;
    let blocked = phase_blocked(features, phases, &phase.id);
    let deps_closed = feature_deps_closed(features, feature_id);

    Some(format!(
        "phase {} '{}' (#{}/{}), pos {}/{}, deps_closed={}, blocked=[{}]",
        phase.id,
        phase.name,
        phase_order,
        phases.len(),
        pos_in_phase,
        phase.feature_ids.len(),
        deps_closed,
        blocked.join(", ")
    ))
}

pub fn bump_to_soonest(
    features: &HashMap<String, Feature>,
    phases: &HashMap<String, Phase>,
    feature_id: &str,
) -> Option<String> {
    let f = features.get(feature_id)?;
    if f.status.is_done() { return None; }
    if !feature_deps_closed(features, feature_id) { return None; }

    let sorted_phase_ids: Vec<&str> = {
        let mut ids: Vec<&str> = phases.keys().map(|s| s.as_str()).collect();
        ids.sort();
        ids
    };

    let current_phase = phases.values()
        .find(|p| p.feature_ids.contains(&feature_id.to_string()))
        .map(|p| p.id.clone());

    for pid in &sorted_phase_ids {
        let phase = match phases.get(*pid) { Some(p) => p, None => continue };
        if !phase_blocked(features, phases, pid).is_empty() { continue; }
        if current_phase.as_deref() == Some(*pid) { continue; }
        if phase.feature_ids.iter().any(|fid| fid == feature_id) { continue; }
        return Some(pid.to_string());
    }
    None
}

pub fn audit_features(features: &HashMap<String, Feature>, phases: &HashMap<String, Phase>) -> Vec<String> {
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
        if !phases
            .values()
            .any(|p| p.feature_ids.contains(id))
        {
            issues.push(format!("{}: not assigned to any phase", id));
        }
    }
    issues
}

pub fn audit_phases(features: &HashMap<String, Feature>, phases: &HashMap<String, Phase>) -> Vec<String> {
    let mut issues = Vec::new();
    for (id, p) in phases {
        if p.goal.is_empty() {
            issues.push(format!("{}: missing goal", id));
        }
        if p.feature_ids.is_empty() {
            issues.push(format!("{}: no features", id));
        }
        for dep in &p.depends_on {
            if !phases.contains_key(dep) {
                issues.push(format!("{}: depends on nonexistent phase '{}'", id, dep));
            }
        }
        for fid in &p.feature_ids {
            if !features.contains_key(fid) {
                issues.push(format!("{}: references missing feature '{}'", id, fid));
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

    #[test]
    fn ready_features_test() {
        let mut features = HashMap::new();
        let phases = HashMap::new();
        features.insert("a".to_string(), make_feature("a"));
        features.insert("b".to_string(), {
            let mut f = make_feature("b");
            f.dependencies = vec!["a".to_string()];
            f
        });
        assert_eq!(ready_features(&features, &phases), vec!["a"]);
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
        let mut phases = HashMap::new();
        let mut a = make_feature("a"); a.parallel_safe = false;
        let mut b = make_feature("b"); b.parallel_safe = true;
        let mut c = make_feature("c"); c.parallel_safe = true;
        features.insert("a".to_string(), a);
        features.insert("b".to_string(), b);
        features.insert("c".to_string(), c);
        let p1 = Phase { id: "p1".to_string(), name: "P1".to_string(), goal: "g".to_string(),
            feature_ids: vec!["a".to_string()], release_id: None, depends_on: Vec::new(),
            parallelizable: true, serialization_reason: None, parallel_groups: Vec::new(), scout_feature_id: None };
        let p2 = Phase { id: "p2".to_string(), name: "P2".to_string(), goal: "g".to_string(),
            feature_ids: vec!["b".to_string(), "c".to_string()], release_id: None, depends_on: Vec::new(),
            parallelizable: true, serialization_reason: None, parallel_groups: Vec::new(), scout_feature_id: None };
        phases.insert("p1".to_string(), p1);
        phases.insert("p2".to_string(), p2);
        let batch = select_batch(&features, &phases, &[], 2);
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[0], "a");
    }

    #[test]
    fn select_batch_skips_spinning() {
        let mut features = HashMap::new();
        let mut phases = HashMap::new();
        let mut a = make_feature("a"); a.parallel_safe = true;
        a.branch_sha = Some("sha1".to_string());
        features.insert("a".to_string(), a);
        let p1 = Phase { id: "p1".to_string(), name: "P1".to_string(), goal: "g".to_string(),
            feature_ids: vec!["a".to_string()], release_id: None, depends_on: Vec::new(),
            parallelizable: true, serialization_reason: None, parallel_groups: Vec::new(), scout_feature_id: None };
        phases.insert("p1".to_string(), p1);
        let history: Vec<SelectRecord> = (0..3).map(|i| SelectRecord {
            feature_id: "a".to_string(), branch_sha: "sha1".to_string(), timestamp: i,
        }).collect();
        let batch = select_batch(&features, &phases, &history, 2);
        assert!(batch.is_empty());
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
