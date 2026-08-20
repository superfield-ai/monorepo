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
    f.draft = ahead > 0 && !merged;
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

    if !forge_git::git_checkout(&branch) {
        return Err(format!("failed to checkout {}", branch));
    }

    let ci = forge_ci::run_ci_script(&ci_command);

    let _ = forge_git::git_checkout("main");

    let f = db.features.get_mut(feature_id).unwrap();
    f.ci_checks_green = ci.green;

    let status_label = if ci.green { "PASS" } else { "FAIL" };
    Ok(format!(
        "{}: ci={} stdout={} stderr={}",
        feature_id,
        status_label,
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

    let verdict = forge_ci::run_compliance_script(&compliance_command);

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

pub fn sync_all_feature(db: &mut Database, feature_id: &str) -> Vec<String> {
    let mut msgs = Vec::new();
    if let Ok(m) = sync_branch(db, feature_id) {
        msgs.push(m);
    }
    if let Ok(m) = run_ci(db, feature_id) {
        msgs.push(m);
    }
    if let Ok(m) = sync_compliance(db, feature_id) {
        msgs.push(m);
    }
    if let Ok(m) = sync_review(db, feature_id) {
        msgs.push(m);
    }
    msgs
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}...", &s[..max])
    }
}
