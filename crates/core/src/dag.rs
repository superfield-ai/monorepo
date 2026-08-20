use std::collections::{HashMap, HashSet};

use crate::model::FeatureStatus;
use crate::types::{Feature, Phase};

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

pub fn check_merge_ready(features: &HashMap<String, Feature>, feature_id: &str) -> Vec<&'static str> {
    let f = match features.get(feature_id) {
        Some(f) => f,
        None => return vec!["feature-not-found"],
    };
    if f.status.is_done() {
        return vec!["already-done"];
    }
    let mut reasons = Vec::new();
    if f.pr_is_draft {
        reasons.push("pr-is-draft");
    }
    if !f.ci_checks_green {
        reasons.push("checks-not-green");
    }
    if f.ci_tests_executed == 0 && f.status != FeatureStatus::Proposed {
        reasons.push("tests-did-not-execute");
    }
    if !f.compliance_verdict.is_acceptable() {
        reasons.push("compliance-fail");
    }
    if f.compliance_head_sha.as_deref() != f.pr_head_sha.as_deref() {
        reasons.push("compliance-stale");
    }
    if !f.review_verdict.is_acceptable() {
        reasons.push("review-fail");
    }
    if f.review_head_sha.as_deref() != f.pr_head_sha.as_deref() {
        reasons.push("review-stale");
    }
    if f.pr_number.is_none() {
        reasons.push("no-pr");
    }
    if !f.pr_mergeable && f.pr_number.is_some() {
        reasons.push("pr-not-mergeable");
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
        if f.pr_head_sha.is_some() {
            if f.compliance_head_sha.as_deref() != f.pr_head_sha.as_deref() {
                issues.push(format!(
                    "{}: compliance SHA stale (compliance={}, PR={})",
                    id,
                    f.compliance_head_sha.as_deref().unwrap_or("none"),
                    f.pr_head_sha.as_deref().unwrap_or("none")
                ));
            }
            if f.review_head_sha.as_deref() != f.pr_head_sha.as_deref() {
                issues.push(format!(
                    "{}: review SHA stale (review={}, PR={})",
                    id,
                    f.review_head_sha.as_deref().unwrap_or("none"),
                    f.pr_head_sha.as_deref().unwrap_or("none")
                ));
            }
        }
    }
    issues
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::GateVerdict;

    fn make_feature(id: &str) -> Feature {
        Feature {
            id: id.to_string(), problem: format!("problem {}", id),
            branch_name: format!("feature/{}", id), status: FeatureStatus::Proposed,
            acceptance_criteria: vec!["crit 1".to_string()], test_plan: vec!["test 1".to_string()],
            agent_handoff: "do stuff".to_string(), dependencies: Vec::new(), parallel_safe: false,
            parallel_group: None, kind: crate::model::FeatureKind::Feature, risk: 5,
            expected_touchpoints: Vec::new(), test_surfaces: Vec::new(),
            pr_number: None, pr_head_sha: None, pr_is_draft: true, pr_mergeable: false,
            ci_checks_green: false, ci_tests_collected: 0, ci_tests_executed: 0,
            compliance_verdict: GateVerdict::None, compliance_head_sha: None,
            review_verdict: GateVerdict::None, review_head_sha: None, spec_quality: None,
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
        f.status = FeatureStatus::Qa;
        f.pr_number = Some(1);
        f.pr_head_sha = Some("abc".to_string());
        f.pr_is_draft = false;
        f.pr_mergeable = true;
        f.ci_checks_green = true;
        f.ci_tests_executed = 10;
        f.compliance_verdict = GateVerdict::Pass;
        f.compliance_head_sha = Some("abc".to_string());
        f.review_verdict = GateVerdict::Pass;
        f.review_head_sha = Some("abc".to_string());
        features.insert("a".to_string(), f);
        assert!(check_merge_ready(&features, "a").is_empty());
    }
}
