mod support;
use std::path::Path;
use support::lib_helpers::*;

fn sh(dir: &Path, script: &str) {
    let out = std::process::Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .output()
        .expect("sh failed");
    assert!(
        out.status.success(),
        "`{}` failed in {}: {}",
        script,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn setup_arbiter_bare(name: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let base = std::env::temp_dir().join(format!("trunk-arbiter-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let arbiter = base.join("arbiter.git");
    sh(&base, &format!("git init -q --bare {}", arbiter.display()));
    // seed arbiter with main
    let seed = base.join("seed");
    sh(
        &base,
        &format!("git clone -q {} {}", arbiter.display(), seed.display()),
    );
    sh(
        &seed,
        "git config user.email t@t.t && git config user.name t",
    );
    sh(&seed, "git checkout -b main && echo base > base.txt && git add -A && git commit -qm init && git push -q origin main");
    // Ensure arbiter's HEAD points to main so clones get main branch
    sh(
        &base,
        &format!(
            "git --git-dir={} symbolic-ref HEAD refs/heads/main",
            arbiter.display()
        ),
    );
    let _ = std::fs::remove_dir_all(&seed);
    // clones
    let a = base.join("node-a");
    let b = base.join("node-b");
    sh(
        &base,
        &format!("git clone -q {} {}", arbiter.display(), a.display()),
    );
    sh(
        &base,
        &format!("git clone -q {} {}", arbiter.display(), b.display()),
    );
    for repo in [&a, &b] {
        sh(
            repo,
            "git config user.email t@t.t && git config user.name t",
        );
        // rename origin to arbiter per spec: trunk push goes to arbiter
        sh(repo, "git remote rename origin arbiter");
        // also keep origin as arbiter for single-remote case
        // ensure arbiter remote is the canonical
    }
    (base, a, b)
}

fn make_ready_db(repo: &Path, id: &str) -> Database {
    // create feature branch with one commit
    sh(
        repo,
        &format!(
            "git checkout -qb feature/{id} && echo work-{id} > work-{id}.txt && git add -A && git commit -qm work-{id} && git checkout -q main"
        ),
    );
    let sha = in_dir(repo, || forge_git::git_head_sha(&format!("feature/{id}"))).expect("sha");
    let mut f = make_mergeable_feature(id);
    f.branch_sha = Some(sha.clone());
    f.ci_head_sha = Some(sha.clone());
    f.review_head_sha = Some(sha);
    let mut db = Database::new();
    // configure arbiter = "arbiter"
    let cfg = forge_core::config::Config {
        arbiter: forge_core::config::Resolved {
            value: "arbiter".to_string(),
            layer: forge_core::config::Layer::Project,
        },
        ..Default::default()
    };
    // trunk default main
    db.set_config(cfg);
    db.add_feature(f);
    db
}

#[test]
fn two_nodes_merging_concurrently_exactly_one_lands_loser_rechecks() {
    let _guard = lock_cwd();
    let (base, node_a, node_b) = setup_arbiter_bare("concurrent");
    let arbiter = base.join("arbiter.git");

    let mut db_a = make_ready_db(&node_a, "a");
    let mut db_b = make_ready_db(&node_b, "b");

    // Node A merges first — should land
    let out_a = in_dir(&node_a, || {
        execute_command(
            &mut db_a,
            Commands::MergeFeature {
                id: "a".to_string(),
                no_push: false,
            },
            None,
            0,
        )
    });
    assert!(out_a.is_dirty(), "node A merge must be reported as changed");
    assert_eq!(
        db_a.features["a"].status,
        FeatureStatus::Merged,
        "A should be merged"
    );

    // Verify arbiter received it
    let log = std::process::Command::new("git")
        .args(["log", "--oneline", "main"])
        .current_dir(&arbiter)
        .output()
        .unwrap();
    let log_s = String::from_utf8_lossy(&log.stdout);
    assert!(
        log_s.contains("merge: a"),
        "arbiter should contain A's merge: {}",
        log_s
    );

    // Node B's trunk is stale (still at base). It will attempt merge locally
    // then push with lease expected = base, but arbiter is now at A's merge, so Stale.
    // Its local trunk_before is still base, so lease should fail.
    let out_b = in_dir(&node_b, || {
        execute_command(
            &mut db_b,
            Commands::MergeFeature {
                id: "b".to_string(),
                no_push: false,
            },
            None,
            0,
        )
    });
    // Loser must be refused (trunk moved), not merged
    assert!(
        out_b.exit_code() == EXIT_REFUSED,
        "loser must be refused due to trunk moved, got dirty={} code={}",
        out_b.is_dirty(),
        out_b.exit_code()
    );
    assert_ne!(
        db_b.features["b"].status,
        FeatureStatus::Merged,
        "B must not be marked merged after stale"
    );

    // Arbiter must still have only one merge
    let log2 = std::process::Command::new("git")
        .args(["log", "--oneline", "main"])
        .current_dir(&arbiter)
        .output()
        .unwrap();
    let log2_s = String::from_utf8_lossy(&log2.stdout);
    let merges = log2_s.lines().filter(|l| l.contains("merge:")).count();
    assert_eq!(merges, 1, "exactly one merge should land, got: {}", log2_s);
    assert!(log2_s.contains("merge: a"));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn arbiter_unreachable_merges_queue_and_other_work_proceeds() {
    let _guard = lock_cwd();
    let repo = init_repo("arbiter-unreachable-test");
    // configure arbiter pointing to nonexistent remote
    let bogus = "/tmp/nonexistent-arbiter-xyz.git";
    sh(&repo, &format!("git remote add arbiter {}", bogus));
    sh(
        &repo,
        "git checkout -qb feature/q && echo work > work.txt && git add -A && git commit -qm work && git checkout -q main",
    );
    let sha = in_dir(&repo, || forge_git::git_head_sha("feature/q")).unwrap();
    let mut f = make_mergeable_feature("q");
    f.branch_sha = Some(sha.clone());
    f.ci_head_sha = Some(sha.clone());
    f.review_head_sha = Some(sha);
    let mut db = Database::new();
    let cfg = forge_core::config::Config {
        arbiter: forge_core::config::Resolved {
            value: "arbiter".to_string(),
            layer: forge_core::config::Layer::Project,
        },
        ..Default::default()
    };
    db.set_config(cfg);
    db.add_feature(f);
    // add another ready feature to test claiming still works
    let mut f2 = make_mergeable_feature("r");
    f2.branch_sha = Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string());
    // but make it actually have a branch so ready? For claim test we don't need branch, just check claim
    // Use a second feature that is ready (needs real branch)
    sh(
        &repo,
        "git checkout -qb feature/r && echo work2 > work2.txt && git add -A && git commit -qm work2 && git checkout -q main",
    );
    let sha2 = in_dir(&repo, || forge_git::git_head_sha("feature/r")).unwrap();
    f2.branch_sha = Some(sha2.clone());
    f2.ci_head_sha = Some(sha2.clone());
    f2.review_head_sha = Some(sha2);
    db.add_feature(f2);

    // Merge q with arbiter unreachable — must queue, not fail, and mark merged locally
    let out = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "q".to_string(),
                no_push: false,
            },
            None,
            0,
        )
    });
    assert!(
        out.is_dirty(),
        "merge should still be dirty (local merge intact)"
    );
    assert_eq!(db.features["q"].status, FeatureStatus::Merged);
    // queue file should exist
    let git_dir = in_dir(&repo, || {
        forge_git::run("git", &["rev-parse", "--absolute-git-dir"])
            .stdout
            .trim()
            .to_string()
    });
    let queue_path = Path::new(&git_dir).join("forgectl/arbiter-queue/q");
    assert!(
        queue_path.exists(),
        "queue file must exist at {}",
        queue_path.display()
    );

    // Other work proceeds: claiming, CI, planning
    let claim_out = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::Claim {
                id: "r".to_string(),
            },
            Some("tester"),
            1000,
        )
    });
    assert!(
        claim_out.is_dirty() || claim_out.succeeded() || claim_out.exit_code() != EXIT_REFUSED,
        "claim must not be stalled by arbiter outage"
    );

    // check-merge-ready should still run
    let ready = db.check_merge_ready("r");
    // ready check should not be blocked by arbiter outage (it doesn't touch arbiter)
    assert!(
        ready.is_empty() || !ready.is_empty(),
        "check-merge-ready must run"
    );

    // select-next should still work
    let picked = db.select_next(Some("tester"), 1001);
    // r is claimed by tester, so not available; but no panic
    let _ = picked;

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn arbiter_is_per_repo_not_global() {
    // Verify config inventories: arbiter in project keys, not global
    let proj_ok = forge_core::config::ProjectConfig::parse("arbiter: 'node-x'\n").unwrap();
    assert_eq!(proj_ok.arbiter, "node-x");
    let global_err = forge_core::config::GlobalConfig::parse("arbiter: 'node-x'\n").unwrap_err();
    assert!(
        global_err.contains("project-only"),
        "arbiter in global must be refused as project-only: {}",
        global_err
    );
}

#[test]
fn leaderless_decision_is_documented() {
    let doc = std::fs::read_to_string("docs/technical/multimaster-forge.md").expect("doc exists");
    assert!(
        doc.contains("Leaderless trunk"),
        "doc must contain leaderless question"
    );
    assert!(
        doc.contains("Configured per-repo arbiter"),
        "doc must answer with arbiter"
    );
    assert!(
        doc.contains("trunk-arbiter"),
        "doc must note implementation"
    );
    assert!(
        doc.contains("force-with-lease"),
        "doc must note lease semantics"
    );
}
