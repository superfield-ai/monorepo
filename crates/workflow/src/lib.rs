use forge_core::Database;

pub fn sync_branch(db: &mut Database, feature_id: &str) -> Result<String, String> {
    let f = db
        .features
        .get(feature_id)
        .ok_or_else(|| format!("feature {} not found", feature_id))?;
    let branch = f.branch_name.clone();

    if !forge_git::git_branch_exists(&branch) {
        return Ok(format!("{}: branch '{}' does not exist", feature_id, branch));
    }

    let sha = forge_git::git_head_sha(&branch).ok_or("failed to get HEAD SHA")?;
    let merged = forge_git::git_is_ancestor(&branch, "main");
    let ahead = forge_git::git_branch_ahead(&branch, "main");
    let behind = forge_git::git_branch_behind(&branch, "main") > 0;
    let mergeable = if merged {
        true
    } else {
        forge_git::git_merge_dry_run(&branch)
    };

    let f = db.features.get_mut(feature_id).unwrap();
    f.branch_sha = Some(sha.clone());
    // A branch is a draft while it has no commits of its own — there is simply
    // nothing to merge. This used to be `ahead > 0 && !merged`, which was
    // self-contradictory: a branch earned "draft" precisely by having the
    // commits that make it worth merging, so the merge gate could never pass,
    // and it was this very sync that set it.
    //
    // `merged` is deliberately not consulted: a freshly created branch sitting
    // on main's commit reports as merged, and that is still a draft.
    f.draft = ahead == 0;
    f.mergeable = mergeable;
    f.branch_behind = behind;

    Ok(format!(
        "{}: branch='{}' sha={} merged={} ahead={} mergeable={}",
        feature_id, branch, &sha[..8], merged, ahead, mergeable
    ))
}

pub fn run_ci(db: &mut Database, feature_id: &str) -> Result<String, String> {
    let ci_command = db.ci_command.clone();
    if ci_command.is_empty() {
        return Err("no ci_command configured (use set-ci-command)".to_string());
    }

    let f = db
        .features
        .get(feature_id)
        .ok_or_else(|| format!("feature {} not found", feature_id))?;
    let branch = f.branch_name.clone();

    if !forge_git::git_branch_exists(&branch) {
        return Ok(format!("{}: branch '{}' does not exist", feature_id, branch));
    }

    // If the branch lives in a worktree, run CI *there*. Git refuses to check
    // out a branch that is already in a worktree, so the old checkout-in-place
    // approach failed for exactly the features being actively worked on — and
    // the gate silently never ran.
    let worktree = forge_git::git_worktree_for_branch(&branch);
    let ci = match &worktree {
        Some(dir) => forge_ci::run_ci_script_in(&ci_command, Some(dir)),
        None => {
            if !forge_git::git_checkout(&branch) {
                return Err(format!("failed to checkout {}", branch));
            }
            let ci = forge_ci::run_ci_script(&ci_command);
            let _ = forge_git::git_checkout("main");
            ci
        }
    };

    let f = db.features.get_mut(feature_id).unwrap();
    f.ci_checks_green = ci.green;

    let status_label = if ci.green { "PASS" } else { "FAIL" };
    let where_label = match &worktree {
        Some(dir) => format!(" in={}", dir),
        None => String::new(),
    };
    Ok(format!(
        "{}: ci={}{} stdout={} stderr={}",
        feature_id,
        status_label,
        where_label,
        truncate(&ci.stdout, 200),
        truncate(&ci.stderr, 200),
    ))
}

pub fn sync_compliance(db: &mut Database, feature_id: &str) -> Result<String, String> {
    let compliance_command = db.compliance_command.clone();
    if compliance_command.is_empty() {
        return Ok(format!("{}: no compliance_command configured", feature_id));
    }

    let sha = db
        .features
        .get(feature_id)
        .and_then(|f| f.branch_sha.clone())
        .ok_or_else(|| format!("{}: no SHA (run sync-branch first)", feature_id))?;

    // Same worktree rule as CI: check the feature's own checkout.
    let branch = db.features.get(feature_id).map(|f| f.branch_name.clone()).unwrap_or_default();
    let worktree = forge_git::git_worktree_for_branch(&branch);
    let verdict = forge_ci::run_compliance_script_in(&compliance_command, worktree.as_deref());

    let f = db.features.get_mut(feature_id).unwrap();
    f.compliance_verdict = verdict;
    f.compliance_head_sha = Some(sha.clone());

    Ok(format!("{}: compliance={} sha={}", feature_id, verdict, &sha[..8]))
}

pub fn sync_review(db: &mut Database, feature_id: &str) -> Result<String, String> {
    let sha = db
        .features
        .get(feature_id)
        .and_then(|f| f.branch_sha.clone())
        .ok_or_else(|| format!("{}: no SHA (run sync-branch first)", feature_id))?;

    let f = db.features.get(feature_id).unwrap();
    let verdict = forge_ci::run_review(f.ci_tests_executed, f.ci_tests_collected, f.status);

    let f = db.features.get_mut(feature_id).unwrap();
    f.review_verdict = verdict;
    f.review_head_sha = Some(sha.clone());

    Ok(format!("{}: review={} sha={}", feature_id, verdict, &sha[..8]))
}

/// Run every gate for a feature, reporting what each one said.
///
/// Failures are reported, not dropped. Silently swallowing them hid a bug where
/// CI never ran for any feature that had a worktree, leaving `ci_checks_green`
/// false forever with nothing in the output to explain why.
pub fn sync_all_feature(db: &mut Database, feature_id: &str) -> Vec<String> {
    // Order matters: sync_branch records the SHA the later gates report against.
    [
        ("sync-branch", sync_branch(db, feature_id)),
        ("ci", run_ci(db, feature_id)),
        ("compliance", sync_compliance(db, feature_id)),
        ("review", sync_review(db, feature_id)),
    ]
    .into_iter()
    .map(|(gate, result)| match result {
        Ok(m) => m,
        Err(e) => format!("{}: {} FAILED: {}", feature_id, gate, e),
    })
    .collect()
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}...", &s[..max])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_core::{Feature, FeatureKind, FeatureStatus, GateVerdict};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    /// These tests drive git through the *process* working directory, which is
    /// global state, so they must not run concurrently with each other.
    static CWD: Mutex<()> = Mutex::new(());

    fn lock_cwd() -> std::sync::MutexGuard<'static, ()> {
        // A panicking test poisons the lock; the guarded state is just cwd, so
        // recovering is correct here rather than cascading failures.
        CWD.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sh(dir: &Path, script: &str) {
        let out = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(dir)
            .output()
            .expect("failed to run shell");
        assert!(out.status.success(), "`{}` failed: {}", script, String::from_utf8_lossy(&out.stderr));
    }

    fn feature(id: &str, branch: &str) -> Feature {
        Feature {
            id: id.to_string(),
            problem: "p".to_string(),
            branch_name: branch.to_string(),
            status: FeatureStatus::Specced,
            acceptance_criteria: Vec::new(),
            test_plan: Vec::new(),
            agent_handoff: String::new(),
            dependencies: Vec::new(),
            parallel_safe: false,
            parallel_group: None,
            kind: FeatureKind::Feature,
            risk: 1,
            expected_touchpoints: Vec::new(),
            test_surfaces: Vec::new(),
            branch_sha: None,
            draft: true,
            mergeable: false,
            branch_behind: false,
            adhoc: false,
            bumped_now: false,
            ci_checks_green: false,
            ci_tests_collected: 0,
            ci_tests_executed: 0,
            compliance_verdict: GateVerdict::None,
            compliance_head_sha: None,
            review_verdict: GateVerdict::None,
            review_head_sha: None,
            spec_quality: None,
        }
    }

    /// Build a repo on `main` plus a worktree holding `feature/x`, and return
    /// the repo root. The caller must run from inside it.
    fn repo_with_worktree(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(&repo, "git init -qb main && git config user.email t@t.t && git config user.name t");
        sh(&repo, "echo ok > marker.txt && git add -A && git commit -qm init");
        sh(&repo, "git worktree add -q ../wt-x -b feature/x main");
        repo
    }

    /// Regression: git refuses to check out a branch already held by a worktree.
    /// `run_ci` used to `git checkout` the branch in the main repo, so CI never
    /// ran for exactly the features being actively worked on — and
    /// `sync_all_feature` swallowed the error, leaving no trace.
    #[test]
    fn ci_runs_inside_the_worktree_holding_the_branch() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-worktree-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        // Passes only in the worktree: the file exists solely on feature/x.
        sh(&repo.join("../wt-x"), "echo hi > only-in-worktree.txt && git add -A && git commit -qm wt");
        db.ci_command = "test -f only-in-worktree.txt".to_string();

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(msg.contains("ci=PASS"), "CI should have run in the worktree, got: {}", msg);
        assert!(msg.contains("in="), "should report where it ran, got: {}", msg);
        assert!(db.features["x"].ci_checks_green);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Regression: `draft` used to be `ahead > 0 && !merged`, so a branch
    /// earned "draft" precisely by having the commits that make it worth
    /// merging — and it was this very sync that set it, so the merge gate could
    /// never pass. A branch is a draft only while it has no work of its own.
    #[test]
    fn a_branch_with_commits_is_not_a_draft() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-draft-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));

        // Fresh branch, no commits of its own yet.
        sync_branch(&mut db, "x").unwrap();
        assert!(db.features["x"].draft, "an empty branch is still a draft");

        // The agent commits something.
        sh(&repo.join("../wt-x"), "echo work > done.txt && git add -A && git commit -qm work");
        sync_branch(&mut db, "x").unwrap();
        let draft = db.features["x"].draft;
        std::env::set_current_dir(&previous).unwrap();

        assert!(!draft, "a branch with commits must not be marked draft");

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Failures must appear in the output rather than being dropped.
    #[test]
    fn sync_all_reports_gate_failures_instead_of_dropping_them() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-sync-report-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        // No ci_command configured, so the CI gate errors.
        let msgs = sync_all_feature(&mut db, "x");
        std::env::set_current_dir(&previous).unwrap();

        assert_eq!(msgs.len(), 4, "every gate should report: {:?}", msgs);
        assert!(msgs.iter().any(|m| m.contains("ci FAILED") && m.contains("no ci_command")),
            "the CI failure should be visible, got: {:?}", msgs);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }
}
