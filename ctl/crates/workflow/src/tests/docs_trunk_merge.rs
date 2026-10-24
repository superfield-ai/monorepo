// `ci-green-survives-docs-only-trunk-merge` — `include!`d into the same
// `mod tests` as `sync.rs`, sharing its helpers and `profiled_db`.
//
// End to end against real git and a real confined run: a branch green under
// the full command takes a trunk merge, and the trunk commit decides whether
// the green carries. A Markdown-only trunk commit runs the docs profile
// alone and leaves the feature ready. A trunk commit with one `.rs` file in
// it (the defeat run) needs the full command again, as before.

/// The head of the checkout at `dir`.
fn branch_head_in(dir: &Path) -> String {
    String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string()
}

/// A feature branch changing `src/lib.rs`, green under the full command,
/// then a trunk commit writing `trunk_files`, merged into the branch with a
/// plain `git merge` and synced. Leaves cwd at the fixture repo, the way
/// `forgectl` runs from the main checkout: the caller holds `lock_cwd` and
/// restores it. Returns the db, the repo, the full run's sha and the merged
/// head.
fn green_then_trunk_merge(name: &str, trunk_files: &[&str]) -> (Database, PathBuf, String, String) {
    let (mut db, repo, _store) = profiled_db(name, &["src/lib.rs"]);
    std::env::set_current_dir(&repo).unwrap();
    let wt = repo.join("../wt-x");
    // The branch was cut before trunk committed `.forgectl.yaml`, which is
    // code: take it into the branch before the green, so the only trunk
    // change after the green is the one the test names.
    sh(&wt, "git merge -q --no-edit main");
    // Everything the gate checks that CI does not decide.
    {
        let f = db.features.get_mut("x").unwrap();
        f.branch_sha = Some(branch_head_in(&wt));
        f.acceptance_criteria = vec!["it works".to_string()];
        f.draft = false;
        f.mergeable = true;
    }
    let msg = run_ci(&mut db, "x").unwrap();
    assert!(msg.contains("ci=PASS") && !msg.contains("profile="), "{msg}");
    assert!(wt.join("ran-full").exists(), "the first run is the full command");
    let green = db.features["x"].ci_head_sha.clone().unwrap();
    assert_eq!(db.features["x"].ci_code_sha, None);
    std::fs::remove_file(wt.join("ran-full")).unwrap();

    let mut script = String::from("true");
    for file in trunk_files {
        script.push_str(&format!(" && mkdir -p $(dirname {file}) && echo trunk > {file}"));
    }
    // Only the named files: the run above left its node state in the repo.
    script.push_str(&format!(
        " && git add {} && git commit -qm trunk-moves",
        trunk_files.join(" ")
    ));
    sh(&repo, &script);
    sh(&wt, "git merge -q --no-edit main");
    let head = branch_head_in(&wt);
    assert_ne!(head, green);
    sync_branch(&mut db, "x").unwrap();
    assert_eq!(db.features["x"].branch_sha.as_deref(), Some(head.as_str()));
    let f = db.features.get_mut("x").unwrap();
    f.review_verdict = GateVerdict::Pass;
    f.review_head_sha = Some(head.clone());
    (db, repo, green, head)
}

#[test]
fn a_markdown_only_trunk_merge_runs_the_docs_profile_alone_and_is_ready() {
    if skip_without_docker() {
        return;
    }
    let _guard = lock_cwd();
    let previous = std::env::current_dir().unwrap();
    let (mut db, repo, green, head) = green_then_trunk_merge(
        "forge-workflow-docs-trunk-merge",
        &["docs/guide.md", "docs/deep/notes.md"],
    );
    let wt = repo.join("../wt-x");
    let pending = db.check_merge_ready("x");
    let msg = run_ci(&mut db, "x");
    let ready = db.check_merge_ready("x");
    std::env::set_current_dir(&previous).unwrap();

    assert_eq!(db.features["x"].ci_code_sha.as_deref(), Some(green.as_str()));
    assert!(
        pending.contains(&"docs-ci-needed") && !pending.contains(&"ci-stale"),
        "before the docs run the gate asks for it, not for a full run: {pending:?}"
    );
    let msg = msg.unwrap();
    assert!(msg.contains("ci=PASS"), "{msg}");
    assert!(msg.contains("profile=docs"), "{msg}");
    assert!(msg.contains(&format!("code-covered-by={green}")), "{msg}");
    assert!(wt.join("ran-docs").exists(), "the docs profile ran");
    assert!(!wt.join("ran-full").exists(), "the full command did not run again");
    let f = &db.features["x"];
    assert_eq!(f.ci_head_sha.as_deref(), Some(head.as_str()));
    assert_eq!(f.ci_code_sha.as_deref(), Some(green.as_str()));
    let line = forge_core::ci_profile::carried_green_line(f).unwrap();
    assert!(line.contains(&green) && line.contains(&head), "{line}");
    assert!(ready.is_empty(), "READY after the docs run: {ready:?}");
    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

/// The defeat run: the same trunk merge with one `.rs` file in it. Nothing
/// carries, the gate says `ci-stale`, and `run-ci` runs the full command
/// until the head is green under it.
#[test]
fn a_trunk_merge_touching_one_rs_file_runs_the_full_command_again() {
    if skip_without_docker() {
        return;
    }
    let _guard = lock_cwd();
    let previous = std::env::current_dir().unwrap();
    let (mut db, repo, _green, head) = green_then_trunk_merge(
        "forge-workflow-code-trunk-merge",
        &["docs/guide.md", "src/other.rs"],
    );
    let wt = repo.join("../wt-x");
    let stale = db.check_merge_ready("x");
    let msg = run_ci(&mut db, "x");
    let ready = db.check_merge_ready("x");
    std::env::set_current_dir(&previous).unwrap();

    assert_eq!(db.features["x"].ci_code_sha, None);
    assert!(stale.contains(&"ci-stale"), "{stale:?}");
    assert!(!stale.contains(&"docs-ci-needed"), "{stale:?}");
    let msg = msg.unwrap();
    assert!(msg.contains("ci=PASS") && !msg.contains("profile="), "{msg}");
    assert!(wt.join("ran-full").exists(), "the full command ran again");
    assert!(!wt.join("ran-docs").exists());
    assert_eq!(db.features["x"].ci_head_sha.as_deref(), Some(head.as_str()));
    assert!(ready.is_empty(), "READY once the full run is green: {ready:?}");
    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

/// A branch commit of its own after the green, even a Markdown one, is not
/// a trunk merge: the green does not carry.
#[test]
fn a_branch_commit_after_the_green_does_not_carry_it() {
    let _guard = lock_cwd();
    let previous = std::env::current_dir().unwrap();
    let (mut db, repo, _store) = profiled_db("forge-workflow-own-commit", &["src/lib.rs"]);
    std::env::set_current_dir(&repo).unwrap();
    let wt = repo.join("../wt-x");
    let green = branch_head_in(&wt);
    {
        let f = db.features.get_mut("x").unwrap();
        f.ci_checks_green = true;
        f.ci_head_sha = Some(green.clone());
    }
    sh(&wt, "mkdir -p docs && echo own > docs/own.md && git add -A && git commit -qm own");
    let msg = sync_branch(&mut db, "x");
    std::env::set_current_dir(&previous).unwrap();
    assert!(!msg.unwrap().contains("ci-code-sha"));
    assert_eq!(db.features["x"].ci_code_sha, None);
    let profiles = forge_core::config::ProjectConfig::parse(PROFILED_MANIFEST)
        .unwrap()
        .ci
        .profiles;
    let head = branch_head_in(&wt);
    let why = scope::docs_only_trunk_merge(Some(wt.to_str().unwrap()), "main", &green, &head, &profiles)
        .unwrap_err();
    assert!(why.contains("is not a merge of trunk"), "{why}");
    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

/// A trunk merge whose conflict was resolved by hand is not clean: its tree
/// is not git's own merge of its parents, so the green does not carry.
#[test]
fn a_conflicted_trunk_merge_does_not_carry_the_green() {
    let _guard = lock_cwd();
    let previous = std::env::current_dir().unwrap();
    let (_db, repo, _store) = profiled_db("forge-workflow-conflict-merge", &["docs/a.md"]);
    let wt = repo.join("../wt-x");
    sh(&wt, "git merge -q --no-edit main");
    let green = branch_head_in(&wt);
    sh(&repo, "mkdir -p docs && echo trunk > docs/a.md && git add -A && git commit -qm trunk");
    sh(
        &wt,
        "git merge -q --no-edit main || true; echo resolved > docs/a.md && git add -A && git commit -qm resolved",
    );
    let head = branch_head_in(&wt);
    std::env::set_current_dir(&previous).unwrap();
    let profiles = forge_core::config::ProjectConfig::parse(PROFILED_MANIFEST)
        .unwrap()
        .ci
        .profiles;
    let why = scope::docs_only_trunk_merge(Some(wt.to_str().unwrap()), "main", &green, &head, &profiles)
        .unwrap_err();
    assert!(why.contains("is not a clean merge"), "{why}");
    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}
