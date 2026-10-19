// `merge-feature-checks-merged-tree`: a green verdict must contain the trunk
// tip the merge lands on. `include!`d into the same `mod tests` as `sync.rs`,
// sharing its `sh` and `feature` helpers and the real-git fixture style.

fn verdict_repo(name: &str) -> PathBuf {
    let root = { sweep_dead_scratch_dirs_a4cba1f2(); std::env::temp_dir() }
        .join(format!("{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -qb main && git config user.email t@t.t && git config user.name t \
         && echo base > base.txt && git add -A && git commit -qm base",
    );
    repo
}

fn head_of(repo: &Path, rev: &str) -> String {
    let out = std::process::Command::new("git")
        .args(["rev-parse", rev])
        .current_dir(repo)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A feature `x` whose branch holds one commit on the base, with a green
/// verdict recorded at that commit.
fn green_verdict_db(repo: &Path, verdict: &str) -> Database {
    let mut db = Database::new();
    let mut f = feature("x", "feature/x");
    f.branch_sha = Some(verdict.to_string());
    f.ci_checks_green = true;
    f.ci_head_sha = Some(verdict.to_string());
    db.add_feature(f);
    db.set_config(forge_core::config::Config {
        project_root: Some(repo.to_path_buf()),
        ..Default::default()
    });
    db
}

#[test]
fn a_green_verdict_that_contains_trunk_is_not_gapped() {
    let _guard = lock_cwd();
    let repo = verdict_repo("forge-workflow-verdict-contains");
    sh(
        &repo,
        "git checkout -qb feature/x && echo x > x.txt && git add -A && git commit -qm x1 \
         && git checkout -q main",
    );
    let x1 = head_of(&repo, "feature/x");
    let db = green_verdict_db(&repo, &x1);
    assert_eq!(trunk_gap(&db, "x"), Ok(None));
    assert_eq!(verdict_blocker(&db, "x"), None);
}

#[test]
fn a_second_green_branch_is_gapped_by_the_first_branchs_merge_commit() {
    let _guard = lock_cwd();
    let repo = verdict_repo("forge-workflow-verdict-gap");
    sh(
        &repo,
        "git checkout -qb feature/x && echo x > x.txt && git add -A && git commit -qm x1 \
         && git checkout -q main",
    );
    let x1 = head_of(&repo, "feature/x");
    sh(
        &repo,
        "git checkout -qb feature/y && echo y > y.txt && git add -A && git commit -qm y1 \
         && git checkout -q main && git merge -q --no-ff -m 'merge: y' feature/y",
    );
    let merge_y = head_of(&repo, "main");
    let db = green_verdict_db(&repo, &x1);

    let gap = trunk_gap(&db, "x")
        .expect("git can read the verdict")
        .expect("trunk moved past the verdict");
    assert_eq!(gap.missing.len(), 2, "{:?}", gap.missing);
    assert!(
        gap.missing[0].starts_with(&merge_y[..7]) && gap.missing[0].ends_with("merge: y"),
        "{:?}",
        gap.missing
    );

    let refusal = gap.refusal("x", "feature/x");
    assert!(refusal.contains(&merge_y[..7]), "{refusal}");
    assert!(refusal.contains("git rebase main"), "{refusal}");
    assert!(refusal.contains("forgectl sync-all x"), "{refusal}");
    assert_eq!(verdict_blocker(&db, "x"), Some(VERDICT_BEHIND_TRUNK));
}

#[test]
fn a_verdict_rerun_after_rebasing_onto_moved_trunk_is_not_gapped() {
    let _guard = lock_cwd();
    let repo = verdict_repo("forge-workflow-verdict-rebased");
    sh(
        &repo,
        "git checkout -qb feature/x && echo x > x.txt && git add -A && git commit -qm x1 \
         && git checkout -q main",
    );
    let x1 = head_of(&repo, "feature/x");
    sh(
        &repo,
        "git checkout -qb feature/y && echo y > y.txt && git add -A && git commit -qm y1 \
         && git checkout -q main && git merge -q --no-ff -m 'merge: y' feature/y",
    );
    let mut db = green_verdict_db(&repo, &x1);
    assert!(trunk_gap(&db, "x").unwrap().is_some());

    sh(&repo, "git checkout -q feature/x && git rebase -q main");
    let x2 = head_of(&repo, "feature/x");
    {
        let f = db.features.get_mut("x").unwrap();
        f.branch_sha = Some(x2.clone());
        f.ci_head_sha = Some(x2);
    }
    assert_eq!(trunk_gap(&db, "x"), Ok(None));
}

#[test]
fn a_verdict_the_repo_does_not_hold_is_an_error_not_a_pass() {
    let _guard = lock_cwd();
    let repo = verdict_repo("forge-workflow-verdict-unknown");
    let db = green_verdict_db(&repo, "0123456789012345678901234567890123456789");
    assert!(trunk_gap(&db, "x").is_err());
    assert_eq!(verdict_blocker(&db, "x"), Some(VERDICT_BEHIND_TRUNK));
}

#[test]
fn a_red_verdict_is_not_judged_against_trunk() {
    let _guard = lock_cwd();
    let repo = verdict_repo("forge-workflow-verdict-red");
    sh(
        &repo,
        "git checkout -qb feature/x && echo x > x.txt && git add -A && git commit -qm x1 \
         && git checkout -q main && echo more > more.txt && git add -A \
         && git commit -qm trunk-moves",
    );
    let x1 = head_of(&repo, "feature/x");
    let mut db = green_verdict_db(&repo, &x1);
    db.features.get_mut("x").unwrap().ci_checks_green = false;
    assert_eq!(trunk_gap(&db, "x"), Ok(None));
}
