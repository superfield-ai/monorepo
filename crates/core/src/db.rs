use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

use crate::model::{FeatureStatus, GateVerdict};
use crate::types::{Feature, Phase, Release};
use crate::dag;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Database {
    pub features: HashMap<String, Feature>,
    pub phases: HashMap<String, Phase>,
    pub releases: HashMap<String, Release>,
    #[serde(default)]
    pub ci_command: String,
    #[serde(default)]
    pub compliance_command: String,
}

impl Database {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_feature(&mut self, feature: Feature) {
        self.features.insert(feature.id.clone(), feature);
    }

    pub fn get_feature_mut(&mut self, id: &str) -> Option<&mut Feature> {
        self.features.get_mut(id)
    }

    pub fn add_phase(&mut self, phase: Phase) {
        self.phases.insert(phase.id.clone(), phase);
    }

    pub fn get_phase_mut(&mut self, id: &str) -> Option<&mut Phase> {
        self.phases.get_mut(id)
    }

    pub fn add_release(&mut self, release: Release) {
        self.releases.insert(release.id.clone(), release);
    }

    pub fn get_release_mut(&mut self, id: &str) -> Option<&mut Release> {
        self.releases.get_mut(id)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::new());
        }
        let bytes =
            std::fs::read(path).map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
        bincode::deserialize(&bytes)
            .map_err(|e| format!("failed to decode {}: {}", path.display(), e))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let dir = path.parent().unwrap_or(Path::new("."));
        let tmp = dir.join(".project-status.db.tmp");
        let bytes =
            bincode::serialize(self).map_err(|e| format!("failed to encode: {}", e))?;
        {
            let mut f = std::fs::File::create(&tmp)
                .map_err(|e| format!("failed to create {}: {}", tmp.display(), e))?;
            f.write_all(&bytes)
                .map_err(|e| format!("failed to write {}: {}", tmp.display(), e))?;
            f.sync_all()
                .map_err(|e| format!("failed to sync {}: {}", tmp.display(), e))?;
        }
        std::fs::rename(&tmp, path).map_err(|e| {
            format!(
                "failed to rename {} -> {}: {}",
                tmp.display(),
                path.display(),
                e
            )
        })
    }

    // --- DAG queries ---

    pub fn phase_complete(&self, phase_id: &str) -> bool {
        match self.phases.get(phase_id) {
            Some(phase) => phase
                .feature_ids
                .iter()
                .all(|fid| self.features.get(fid).is_some_and(|f| f.status.is_done())),
            None => false,
        }
    }

    pub fn phase_blocked(&self, phase_id: &str) -> Vec<String> {
        let mut blockers = Vec::new();
        if let Some(phase) = self.phases.get(phase_id) {
            for dep_id in &phase.depends_on {
                if !self.phase_complete(dep_id) {
                    blockers.push(dep_id.clone());
                }
            }
        }
        blockers
    }

    pub fn feature_deps_closed(&self, feature_id: &str) -> bool {
        self.features.get(feature_id).is_some_and(|f| {
            f.dependencies
                .iter()
                .all(|dep_id| self.features.get(dep_id).is_some_and(|d| d.status.is_done()))
        })
    }

    pub fn has_cycle(&self, feature_id: &str, dep: &str) -> bool {
        dag::has_cycle(&self.features, feature_id, dep)
    }

    pub fn status_transition_valid(from: FeatureStatus, to: FeatureStatus) -> bool {
        if to == FeatureStatus::Wontfix || to == FeatureStatus::Merged {
            return true;
        }
        to.ordinal() > from.ordinal()
    }

    pub fn ready_features(&self) -> Vec<String> {
        dag::ready_features(&self.features, &self.phases)
    }

    pub fn check_merge_ready(&self, feature_id: &str) -> Vec<&'static str> {
        dag::check_merge_ready(&self.features, feature_id)
    }

    pub fn select_next(&self) -> Option<String> {
        dag::select_next(&self.features, &self.phases)
    }

    pub fn phase_position(&self, feature_id: &str) -> Option<String> {
        dag::phase_position(&self.features, &self.phases, feature_id)
    }

    // --- Audit (pure, no I/O) ---

    pub fn audit_features_pure(&self) -> Vec<String> {
        dag::audit_features(&self.features, &self.phases)
    }

    pub fn audit_phases(&self) -> Vec<String> {
        dag::audit_phases(&self.features, &self.phases)
    }

    pub fn audit_gates(&self) -> Vec<String> {
        dag::audit_gates(&self.features)
    }

    // --- Sync methods (I/O — will move to workflow) ---

    pub fn sync_branch(&mut self, feature_id: &str) -> Result<String, String> {
        let f = self
            .features
            .get(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        let branch = f.branch_name.clone();

        let r = crate::git_cmd("git", &["rev-parse", "--verify", &branch]);
        if !r.exit_ok {
            return Ok(format!("{}: branch '{}' does not exist", feature_id, branch));
        }

        let sha = crate::git_head_sha(&branch).ok_or("failed to get HEAD SHA")?;
        let merged = crate::git_is_ancestor(&branch, "main");
        let ahead = crate::git_branch_ahead(&branch, "main");
        let mergeable = if merged {
            true
        } else {
            crate::git_merge_dry_run(&branch)
        };

        let f = self.features.get_mut(feature_id).unwrap();
        f.pr_head_sha = Some(sha.clone());
        f.pr_is_draft = ahead > 0 && !merged;
        f.pr_mergeable = mergeable;

        Ok(format!(
            "{}: branch='{}' sha={} merged={} ahead={} mergeable={}",
            feature_id, branch, &sha[..8], merged, ahead, mergeable
        ))
    }

    pub fn run_ci(&mut self, feature_id: &str) -> Result<String, String> {
        let f = self
            .features
            .get(feature_id)
            .ok_or_else(|| format!("feature {} not found", feature_id))?;
        let branch = f.branch_name.clone();

        let r = crate::git_cmd("git", &["rev-parse", "--verify", &branch]);
        if !r.exit_ok {
            return Ok(format!("{}: branch '{}' does not exist", feature_id, branch));
        }

        let r = crate::git_cmd("git", &["checkout", &branch]);
        if !r.exit_ok {
            return Err(format!("failed to checkout {}: {}", branch, r.stderr));
        }

        let ci = crate::run_ci_suite();

        let r = crate::git_cmd("git", &["checkout", "main"]);
        if !r.exit_ok {
            eprintln!("warning: failed to checkout main: {}", r.stderr);
        }

        let f = self.features.get_mut(feature_id).unwrap();
        f.ci_checks_green = ci.green;
        f.ci_tests_collected = ci.tests_collected;
        f.ci_tests_executed = ci.tests_executed;

        Ok(format!(
            "{}: green={} collected={} executed={}",
            feature_id, ci.green, ci.tests_collected, ci.tests_executed
        ))
    }

    pub fn sync_compliance(&mut self, feature_id: &str) -> Result<String, String> {
        let sha = self
            .features
            .get(feature_id)
            .and_then(|f| f.pr_head_sha.clone())
            .ok_or_else(|| format!("{}: no SHA (run sync-branch first)", feature_id))?;

        let check = crate::git_cmd("cargo", &["check"]);
        let clippy = crate::git_cmd("cargo", &["clippy", "--", "-D", "warnings"]);
        let fmt = crate::git_cmd("cargo", &["fmt", "--", "--check"]);

        let verdict = if check.exit_ok && clippy.exit_ok && fmt.exit_ok {
            GateVerdict::Pass
        } else {
            GateVerdict::Fail
        };

        let f = self.features.get_mut(feature_id).unwrap();
        f.compliance_verdict = verdict;
        f.compliance_head_sha = Some(sha.clone());

        Ok(format!("{}: compliance={} sha={}", feature_id, verdict, &sha[..8]))
    }

    pub fn sync_review(&mut self, feature_id: &str) -> Result<String, String> {
        let sha = self
            .features
            .get(feature_id)
            .and_then(|f| f.pr_head_sha.clone())
            .ok_or_else(|| format!("{}: no SHA (run sync-branch first)", feature_id))?;

        let f = self.features.get(feature_id).unwrap();
        let tests_ok = f.ci_tests_executed > 0 || f.status == FeatureStatus::Proposed;
        let coverage_ok = if f.ci_tests_collected > 0 {
            f.ci_tests_executed as f64 / f.ci_tests_collected as f64 >= 0.8
        } else {
            true
        };

        let verdict = if tests_ok && coverage_ok {
            GateVerdict::Pass
        } else if tests_ok {
            GateVerdict::Advisory
        } else {
            GateVerdict::Fail
        };

        let f = self.features.get_mut(feature_id).unwrap();
        f.review_verdict = verdict;
        f.review_head_sha = Some(sha.clone());

        Ok(format!("{}: review={} sha={}", feature_id, verdict, &sha[..8]))
    }

    pub fn sync_all_feature(&mut self, feature_id: &str) -> Vec<String> {
        let mut msgs = Vec::new();
        if let Ok(m) = self.sync_branch(feature_id) {
            msgs.push(m);
        }
        if let Ok(m) = self.sync_compliance(feature_id) {
            msgs.push(m);
        }
        if let Ok(m) = self.sync_review(feature_id) {
            msgs.push(m);
        }
        msgs
    }
}

// --- Thin git/CI wrappers used by sync methods ---
// These will move to ps-git and ps-ci crates later.

pub(crate) struct CmdResult {
    pub exit_ok: bool,
    pub stdout: String,
    pub stderr: String,
}

pub(crate) fn git_cmd(cmd: &str, args: &[&str]) -> CmdResult {
    let output = std::process::Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run {} {}: {}", cmd, args.join(" "), e));
    match output {
        Ok(o) => CmdResult {
            exit_ok: o.status.success(),
            stdout: String::from_utf8_lossy(&o.stdout).to_string(),
            stderr: String::from_utf8_lossy(&o.stderr).to_string(),
        },
        Err(e) => CmdResult {
            exit_ok: false,
            stdout: String::new(),
            stderr: e,
        },
    }
}

pub(crate) fn git_head_sha(branch: &str) -> Option<String> {
    let r = git_cmd("git", &["rev-parse", branch]);
    if r.exit_ok {
        Some(r.stdout.trim().to_string())
    } else {
        None
    }
}

pub(crate) fn git_is_ancestor(branch: &str, base: &str) -> bool {
    git_cmd("git", &["merge-base", "--is-ancestor", branch, base]).exit_ok
}

pub(crate) fn git_branch_ahead(branch: &str, base: &str) -> u32 {
    let r = git_cmd(
        "git",
        &["rev-list", "--count", &format!("{}..{}", base, branch)],
    );
    if r.exit_ok {
        r.stdout.trim().parse().unwrap_or(0)
    } else {
        0
    }
}

pub(crate) fn git_merge_dry_run(branch: &str) -> bool {
    let r = git_cmd("git", &["merge-tree", "HEAD", branch]);
    r.exit_ok && !r.stdout.contains("CONFLICT")
}

pub(crate) fn run_ci_suite() -> CiResult {
    let check = git_cmd("cargo", &["check"]);
    let tests_collected = if check.exit_ok {
        let test_r = git_cmd("cargo", &["test", "--", "--list"]);
        if test_r.exit_ok {
            test_r.stdout.lines().filter(|l| l.contains("test result:"))
                .filter_map(|l| l.split_whitespace().find(|w| w.chars().all(|c| c.is_ascii_digit())))
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0)
        } else {
            0
        }
    } else {
        0
    };

    let test_r = git_cmd("cargo", &["test"]);
    let tests_executed: u32 = if test_r.exit_ok {
        test_r.stdout.lines()
            .filter(|l| l.contains("test result:"))
            .filter_map(|l| l.split_whitespace().find(|w| w.chars().all(|c| c.is_ascii_digit())))
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    } else {
        0
    };

    let clippy = git_cmd("cargo", &["clippy"]);
    let fmt = git_cmd("cargo", &["fmt", "--", "--check"]);

    CiResult {
        green: check.exit_ok && clippy.exit_ok && fmt.exit_ok && test_r.exit_ok,
        tests_collected,
        tests_executed,
    }
}

pub(crate) struct CiResult {
    pub green: bool,
    pub tests_collected: u32,
    pub tests_executed: u32,
}

// --- Tests ---

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FeatureKind;

    fn make_feature(id: &str) -> Feature {
        Feature {
            id: id.to_string(), problem: format!("problem {}", id),
            branch_name: format!("feature/{}", id), status: FeatureStatus::Proposed,
            acceptance_criteria: vec!["crit 1".to_string()], test_plan: vec!["test 1".to_string()],
            agent_handoff: "do stuff".to_string(), dependencies: Vec::new(), parallel_safe: false,
            parallel_group: None, kind: FeatureKind::Feature, risk: 5,
            expected_touchpoints: Vec::new(), test_surfaces: Vec::new(),
            pr_number: None, pr_head_sha: None, pr_is_draft: true, pr_mergeable: false,
            ci_checks_green: false, ci_tests_collected: 0, ci_tests_executed: 0,
            compliance_verdict: GateVerdict::None, compliance_head_sha: None,
            review_verdict: GateVerdict::None, review_head_sha: None, spec_quality: None,
        }
    }

    fn make_phase(id: &str) -> Phase {
        Phase {
            id: id.to_string(), name: format!("Phase {}", id), goal: format!("goal {}", id),
            feature_ids: Vec::new(), release_id: None, depends_on: Vec::new(),
            parallelizable: true, serialization_reason: None, parallel_groups: Vec::new(),
            scout_feature_id: None,
        }
    }

    fn make_mergeable_feature(id: &str) -> Feature {
        let mut f = make_feature(id);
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
        f
    }

    // --- Status lifecycle ---

    #[test]
    fn is_done_only_for_merged_and_wontfix() {
        assert!(!FeatureStatus::Proposed.is_done());
        assert!(!FeatureStatus::Specced.is_done());
        assert!(!FeatureStatus::InProgress.is_done());
        assert!(!FeatureStatus::Coded.is_done());
        assert!(!FeatureStatus::Qa.is_done());
        assert!(FeatureStatus::Merged.is_done());
        assert!(FeatureStatus::Wontfix.is_done());
    }

    #[test]
    fn status_parse_roundtrip() {
        for s in &["proposed", "specced", "wontfix", "in-progress", "coded", "qa", "merged"] {
            let parsed: FeatureStatus = s.parse().unwrap();
            assert_eq!(parsed.to_string(), *s);
        }
    }

    #[test]
    fn status_parse_invalid() {
        assert!("bogus".parse::<FeatureStatus>().is_err());
    }

    #[test]
    fn valid_forward_transitions() {
        assert!(Database::status_transition_valid(FeatureStatus::Proposed, FeatureStatus::Specced));
        assert!(Database::status_transition_valid(FeatureStatus::Specced, FeatureStatus::InProgress));
        assert!(Database::status_transition_valid(FeatureStatus::InProgress, FeatureStatus::Coded));
        assert!(Database::status_transition_valid(FeatureStatus::Coded, FeatureStatus::Qa));
        assert!(Database::status_transition_valid(FeatureStatus::Qa, FeatureStatus::Merged));
    }

    #[test]
    fn backward_transitions_rejected() {
        assert!(!Database::status_transition_valid(FeatureStatus::Merged, FeatureStatus::Proposed));
        assert!(!Database::status_transition_valid(FeatureStatus::Qa, FeatureStatus::Coded));
        assert!(!Database::status_transition_valid(FeatureStatus::Coded, FeatureStatus::Specced));
    }

    #[test]
    fn wontfix_allowed_from_any() {
        assert!(Database::status_transition_valid(FeatureStatus::Proposed, FeatureStatus::Wontfix));
        assert!(Database::status_transition_valid(FeatureStatus::Qa, FeatureStatus::Wontfix));
    }

    // --- Feature dependencies ---

    #[test]
    fn feature_deps_closed_no_deps() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        assert!(db.feature_deps_closed("a"));
    }

    #[test]
    fn feature_deps_closed_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        assert!(db.feature_deps_closed("b"));
    }

    #[test]
    fn feature_deps_closed_one_open() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        assert!(!db.feature_deps_closed("b"));
    }

    #[test]
    fn feature_deps_closed_transitive() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        let mut c = make_feature("c"); c.dependencies = vec!["b".to_string()]; db.add_feature(c);
        assert!(!db.feature_deps_closed("c"));
        db.features.get_mut("b").unwrap().status = FeatureStatus::Wontfix;
        assert!(db.feature_deps_closed("c"));
    }

    #[test]
    fn feature_deps_closed_missing_dep() {
        let mut db = Database::new();
        let mut b = make_feature("b"); b.dependencies = vec!["nonexistent".to_string()]; db.add_feature(b);
        assert!(!db.feature_deps_closed("b"));
    }

    // --- Cycle detection ---

    #[test]
    fn no_cycle_direct() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
        assert!(!db.has_cycle("a", "b"));
    }

    #[test]
    fn cycle_direct() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        assert!(db.has_cycle("a", "a"));
    }

    #[test]
    fn cycle_indirect() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.dependencies = vec!["b".to_string()]; db.add_feature(a);
        let mut b = make_feature("b"); b.dependencies = vec!["c".to_string()]; db.add_feature(b);
        db.add_feature(make_feature("c"));
        assert!(db.has_cycle("c", "a"));
    }

    // --- Phase completion ---

    #[test]
    fn phase_complete_empty() {
        let mut db = Database::new(); db.add_phase(make_phase("p1"));
        assert!(db.phase_complete("p1"));
    }

    #[test]
    fn phase_complete_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string()]; db.add_phase(p);
        assert!(db.phase_complete("p1"));
    }

    #[test]
    fn phase_complete_one_open() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        db.add_feature(make_feature("b"));
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string(), "b".to_string()]; db.add_phase(p);
        assert!(!db.phase_complete("p1"));
    }

    #[test]
    fn phase_complete_wontfix_counts() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Wontfix; db.add_feature(a);
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string()]; db.add_phase(p);
        assert!(db.phase_complete("p1"));
    }

    #[test]
    fn phase_complete_nonexistent() {
        let db = Database::new();
        assert!(!db.phase_complete("nope"));
    }

    // --- Phase blocking ---

    #[test]
    fn phase_blocked_no_deps() {
        let mut db = Database::new(); db.add_phase(make_phase("p1"));
        assert!(db.phase_blocked("p1").is_empty());
    }

    #[test]
    fn phase_blocked_dep_not_complete() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut p1 = make_phase("p1"); p1.feature_ids = vec!["a".to_string()]; db.add_phase(p1);
        let mut p2 = make_phase("p2"); p2.depends_on = vec!["p1".to_string()]; db.add_phase(p2);
        assert_eq!(db.phase_blocked("p2"), vec!["p1"]);
    }

    #[test]
    fn phase_blocked_dep_complete() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut p1 = make_phase("p1"); p1.feature_ids = vec!["a".to_string()]; db.add_phase(p1);
        let mut p2 = make_phase("p2"); p2.depends_on = vec!["p1".to_string()]; db.add_phase(p2);
        assert!(db.phase_blocked("p2").is_empty());
    }

    #[test]
    fn phase_blocked_multiple_deps() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut p1 = make_phase("p1"); p1.feature_ids = vec!["a".to_string()]; db.add_phase(p1);
        db.add_feature(make_feature("x"));
        let mut p2 = make_phase("p2"); p2.feature_ids = vec!["x".to_string()]; db.add_phase(p2);
        let mut p3 = make_phase("p3"); p3.depends_on = vec!["p1".to_string(), "p2".to_string()]; db.add_phase(p3);
        assert_eq!(db.phase_blocked("p3"), vec!["p2"]);
    }

    // --- Ready features ---

    #[test]
    fn ready_features_none_when_deps_open() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        assert_eq!(db.ready_features(), vec!["a"]);
    }

    #[test]
    fn ready_features_excludes_done() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        assert!(db.ready_features().is_empty());
    }

    #[test]
    fn ready_features_respects_phase_blocking() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("x"));
        let mut p2 = make_phase("p2"); p2.feature_ids = vec!["x".to_string()]; db.add_phase(p2);
        let mut p1 = make_phase("p1"); p1.depends_on = vec!["p2".to_string()];
        p1.feature_ids = vec!["a".to_string()]; db.add_phase(p1);
        let ready = db.ready_features();
        assert!(!ready.contains(&"a".to_string()));
        assert!(ready.contains(&"x".to_string()));
    }

    #[test]
    fn ready_features_includes_eligible() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
        let ready = db.ready_features();
        assert!(ready.contains(&"a".to_string()));
        assert!(ready.contains(&"b".to_string()));
    }

    // --- Merge readiness ---

    #[test]
    fn merge_ready_not_found() {
        let db = Database::new();
        assert_eq!(db.check_merge_ready("nope"), vec!["feature-not-found"]);
    }

    #[test]
    fn merge_ready_clean() {
        let mut db = Database::new(); db.add_feature(make_mergeable_feature("a"));
        assert!(db.check_merge_ready("a").is_empty());
    }

    #[test]
    fn merge_ready_already_done() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a"); f.status = FeatureStatus::Merged; db.add_feature(f);
        assert_eq!(db.check_merge_ready("a"), vec!["already-done"]);
    }

    #[test]
    fn merge_ready_none_verdict_blocks() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.compliance_verdict = GateVerdict::None; f.review_verdict = GateVerdict::None; db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(reasons.contains(&"compliance-fail"));
        assert!(reasons.contains(&"review-fail"));
    }

    #[test]
    fn merge_ready_fail_verdict_blocks() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.compliance_verdict = GateVerdict::Fail; f.review_verdict = GateVerdict::Fail; db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(reasons.contains(&"compliance-fail"));
        assert!(reasons.contains(&"review-fail"));
    }

    #[test]
    fn merge_ready_advisory_ok() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.compliance_verdict = GateVerdict::Advisory; f.review_verdict = GateVerdict::Advisory;
        db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(!reasons.contains(&"compliance-fail"));
        assert!(!reasons.contains(&"review-fail"));
    }

    #[test]
    fn merge_ready_pr_not_mergeable() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a"); f.pr_mergeable = false; db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"pr-not-mergeable"));
    }

    #[test]
    fn merge_ready_no_pr_not_mergeable_skipped() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a"); f.pr_number = None; f.pr_mergeable = false;
        f.pr_head_sha = None; f.compliance_head_sha = None; f.review_head_sha = None;
        db.add_feature(f);
        let reasons = db.check_merge_ready("a");
        assert!(reasons.contains(&"no-pr"));
        assert!(!reasons.contains(&"pr-not-mergeable"));
    }

    #[test]
    fn merge_ready_tests_not_executed() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a"); f.ci_tests_executed = 0; db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"tests-did-not-execute"));
    }

    #[test]
    fn merge_ready_proposed_no_tests_ok() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a"); f.status = FeatureStatus::Proposed;
        f.ci_tests_executed = 0; db.add_feature(f);
        assert!(!db.check_merge_ready("a").contains(&"tests-did-not-execute"));
    }

    #[test]
    fn merge_ready_no_pr() {
        let mut db = Database::new();
        let mut f = make_mergeable_feature("a");
        f.pr_number = None; f.pr_head_sha = None;
        f.compliance_head_sha = None; f.review_head_sha = None; db.add_feature(f);
        assert!(db.check_merge_ready("a").contains(&"no-pr"));
    }

    // --- Persistence ---

    #[test]
    fn persistence_roundtrip() {
        let dir = std::env::temp_dir().join("project-status-test");
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");
        let mut db = Database::new();
        let mut f = make_feature("auth"); f.status = FeatureStatus::Coded;
        f.dependencies = vec!["scout".to_string()]; f.pr_number = Some(42);
        f.ci_checks_green = true; f.compliance_verdict = GateVerdict::Pass; db.add_feature(f);
        let mut p = make_phase("foundation"); p.feature_ids = vec!["auth".to_string()];
        p.depends_on = vec!["setup".to_string()]; db.add_phase(p);
        db.add_release(Release { id: "0.1.0".to_string(), phase_ids: vec!["foundation".to_string()] });
        db.save(&db_path).unwrap();
        let loaded = Database::load(&db_path).unwrap();
        assert_eq!(loaded.features.len(), 1);
        let lf = &loaded.features["auth"];
        assert_eq!(lf.status, FeatureStatus::Coded);
        assert_eq!(lf.dependencies, vec!["scout"]);
        assert_eq!(lf.pr_number, Some(42));
        assert!(lf.ci_checks_green);
        assert_eq!(lf.compliance_verdict, GateVerdict::Pass);
        assert_eq!(loaded.phases.len(), 1);
        assert_eq!(loaded.releases.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn persistence_load_missing_file() {
        let db = Database::load(Path::new("/tmp/nonexistent-project-status-test.db")).unwrap();
        assert!(db.features.is_empty());
    }

    // --- Gate verdict ---

    #[test]
    fn verdict_parse_roundtrip() {
        for s in &["pass", "advisory", "fail", "blocker", "none"] {
            let parsed: GateVerdict = s.parse().unwrap();
            assert_eq!(parsed.to_string(), *s);
        }
    }

    #[test]
    fn verdict_is_acceptable() {
        assert!(GateVerdict::Pass.is_acceptable());
        assert!(GateVerdict::Advisory.is_acceptable());
        assert!(!GateVerdict::Fail.is_acceptable());
        assert!(!GateVerdict::Blocker.is_acceptable());
        assert!(!GateVerdict::None.is_acceptable());
    }

    // --- Feature kind ---

    #[test]
    fn kind_parse_roundtrip() {
        for s in &["feature", "dev-scout", "chore"] {
            let parsed: FeatureKind = s.parse().unwrap();
            assert_eq!(parsed.to_string(), *s);
        }
    }

    // --- Full scenario ---

    #[test]
    fn full_scenario_waterfall_ordering() {
        let mut db = Database::new();
        let mut scout = make_feature("scout"); scout.kind = FeatureKind::DevScout;
        scout.status = FeatureStatus::Merged; db.add_feature(scout);
        let mut auth = make_feature("auth"); auth.dependencies = vec!["scout".to_string()]; db.add_feature(auth);
        db.add_feature(make_feature("db"));
        let mut api = make_feature("api"); api.dependencies = vec!["auth".to_string(), "db".to_string()]; db.add_feature(api);
        let mut p_foundation = make_phase("foundation"); p_foundation.feature_ids = vec!["scout".to_string()]; db.add_phase(p_foundation);
        let mut p_core = make_phase("core"); p_core.depends_on = vec!["foundation".to_string()];
        p_core.feature_ids = vec!["auth".to_string(), "db".to_string()]; db.add_phase(p_core);
        let mut p_api = make_phase("api"); p_api.depends_on = vec!["core".to_string()];
        p_api.feature_ids = vec!["api".to_string()]; db.add_phase(p_api);
        assert!(db.phase_complete("foundation"));
        assert!(db.phase_blocked("core").is_empty());
        assert_eq!(db.phase_blocked("api"), vec!["core"]);
        let ready = db.ready_features();
        assert!(ready.contains(&"auth".to_string()));
        assert!(ready.contains(&"db".to_string()));
        assert!(!ready.contains(&"api".to_string()));
        db.features.get_mut("auth").unwrap().status = FeatureStatus::Merged;
        db.features.get_mut("db").unwrap().status = FeatureStatus::Merged;
        assert!(db.phase_complete("core"));
        assert!(db.phase_blocked("api").is_empty());
        assert!(db.ready_features().contains(&"api".to_string()));
    }

    #[test]
    fn add_duplicate_dep_idempotent() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
        let b = db.features.get_mut("b").unwrap();
        b.dependencies.push("a".to_string()); b.dependencies.push("a".to_string());
        db.features.get_mut("a").unwrap().status = FeatureStatus::Merged;
        assert!(db.feature_deps_closed("b"));
    }

    // --- Release readiness ---

    #[test]
    fn release_ready_all_phases_complete() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string()]; db.add_phase(p);
        db.add_release(Release { id: "r1".to_string(), phase_ids: vec!["p1".to_string()] });
        let incomplete: Vec<String> = db.releases["r1"].phase_ids.iter()
            .filter(|pid| !db.phase_complete(pid)).cloned().collect();
        assert!(incomplete.is_empty());
    }

    #[test]
    fn release_not_ready() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut p = make_phase("p1"); p.feature_ids = vec!["a".to_string()]; db.add_phase(p);
        db.add_release(Release { id: "r1".to_string(), phase_ids: vec!["p1".to_string()] });
        let incomplete: Vec<String> = db.releases["r1"].phase_ids.iter()
            .filter(|pid| !db.phase_complete(pid)).cloned().collect();
        assert_eq!(incomplete, vec!["p1"]);
    }

    #[test]
    fn release_add_phase_sets_phase_release_id() {
        let mut db = Database::new();
        db.add_phase(make_phase("p1"));
        db.add_release(Release { id: "r1".to_string(), phase_ids: Vec::new() });
        if let Some(r) = db.get_release_mut("r1") { r.phase_ids.push("p1".to_string()); }
        if let Some(p) = db.get_phase_mut("p1") { p.release_id = Some("r1".to_string()); }
        assert_eq!(db.phases["p1"].release_id.as_deref(), Some("r1"));
        assert!(db.releases["r1"].phase_ids.contains(&"p1".to_string()));
    }

    #[test]
    fn remove_dependency() {
        let mut db = Database::new();
        db.add_feature(make_feature("a"));
        let mut b = make_feature("b"); b.dependencies = vec!["a".to_string()]; db.add_feature(b);
        db.features.get_mut("b").unwrap().dependencies.retain(|d| d != "a");
        assert!(db.feature_deps_closed("b"));
    }

    #[test]
    fn parallel_safe_default_is_false() {
        assert!(!make_feature("a").parallel_safe);
    }

    // --- Select next (pure DB query) ---

    #[test]
    fn select_next_returns_ready() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
        let next = db.select_next();
        assert!(next.is_some());
    }

    #[test]
    fn select_next_none_when_all_done() {
        let mut db = Database::new();
        let mut a = make_feature("a"); a.status = FeatureStatus::Merged; db.add_feature(a);
        assert!(db.select_next().is_none());
    }

    #[test]
    fn select_next_respects_phase_order() {
        let mut db = Database::new();
        db.add_feature(make_feature("a")); db.add_feature(make_feature("b"));
        let mut p1 = make_phase("p1"); p1.feature_ids = vec!["b".to_string()]; db.add_phase(p1);
        let mut p2 = make_phase("p2"); p2.feature_ids = vec!["a".to_string()]; db.add_phase(p2);
        let next = db.select_next().unwrap();
        assert_eq!(next, "b");
    }

    // --- Audit ---

    #[test]
    fn audit_features_catches_empty_criteria() {
        let mut db = Database::new();
        let mut f = make_feature("a"); f.acceptance_criteria = Vec::new(); db.add_feature(f);
        let issues = db.audit_features_pure();
        assert!(issues.iter().any(|i| i.contains("acceptance_criteria")));
    }

    #[test]
    fn audit_phases_catches_missing_goal() {
        let mut db = Database::new();
        let mut p = make_phase("p1"); p.goal = String::new(); db.add_phase(p);
        let issues = db.audit_phases();
        assert!(issues.iter().any(|i| i.contains("goal")));
    }

    #[test]
    fn audit_gates_catches_stale_sha() {
        let mut db = Database::new();
        let mut f = make_feature("a");
        f.pr_head_sha = Some("abc".to_string());
        f.compliance_head_sha = Some("xyz".to_string());
        db.add_feature(f);
        let issues = db.audit_gates();
        assert!(issues.iter().any(|i| i.contains("compliance SHA stale")));
    }
}
