mod support;
use support::lib_helpers::*;

#[test]

fn merge_feature_pushes_trunk_when_origin_is_configured() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-push-test", "a");

    let origin = repo
        .parent()
        .unwrap()
        .join("forgectl-lib-merge-push-test-origin.git");

    sh(&repo, &format!("git init -q --bare {}", origin.display()));

    sh(
        &repo,
        &format!("git remote add origin {}", origin.display()),
    );

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: false,
            },
            None,
            0,
        )
        .is_dirty()
    });

    assert!(dirty);

    assert_eq!(db.features["a"].status, FeatureStatus::Merged);

    let remote_main = forge_git::run_in(
        "git",
        &["ls-remote", origin.to_str().unwrap(), "main"],
        repo.to_str(),
    );

    assert!(
        remote_main.exit_ok && !remote_main.stdout.trim().is_empty(),
        "origin should have received the pushed main branch"
    );

    let _ = std::fs::remove_dir_all(&repo);

    let _ = std::fs::remove_dir_all(&origin);
}

#[test]

fn merge_feature_releases_the_claim() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-claim-test", "a");

    if let Some(f) = db.get_feature_mut("a") {
        f.claimed_by = Some("agent-1".to_string());

        f.claimed_at = Some(1_000);
    }

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: true,
            },
            None,
            1_000,
        )
        .is_dirty()
    });

    assert!(dirty);

    assert_eq!(db.features["a"].status, FeatureStatus::Merged);

    assert_eq!(
        db.features["a"].claimed_by, None,
        "a merged feature must not still name a holder"
    );

    assert_eq!(db.features["a"].claimed_at, None);

    assert_eq!(claim_state(&db.features["a"], 1_000), ClaimState::Unclaimed);

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]

fn merge_feature_with_no_origin_skips_push_but_still_merges() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-noorigin-test", "a");

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: false,
            },
            None,
            0,
        )
        .is_dirty()
    });

    assert!(dirty);

    assert_eq!(db.features["a"].status, FeatureStatus::Merged);

    let branch_gone = in_dir(&repo, || !forge_git::git_branch_exists("feature/a"));

    assert!(branch_gone, "feature branch should be deleted after merge");

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]

fn merge_feature_no_push_flag_skips_push_even_with_origin() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-nopush-test", "a");

    let origin = repo
        .parent()
        .unwrap()
        .join("forgectl-lib-merge-nopush-test-origin.git");

    sh(&repo, &format!("git init -q --bare {}", origin.display()));

    sh(
        &repo,
        &format!("git remote add origin {}", origin.display()),
    );

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: true,
            },
            None,
            0,
        )
        .is_dirty()
    });

    assert!(dirty);

    assert_eq!(db.features["a"].status, FeatureStatus::Merged);

    let remote_refs = forge_git::run_in(
        "git",
        &["ls-remote", origin.to_str().unwrap()],
        repo.to_str(),
    );

    assert!(
        remote_refs.exit_ok && remote_refs.stdout.trim().is_empty(),
        "--no-push must not push anything, but origin has: {}",
        remote_refs.stdout
    );

    let _ = std::fs::remove_dir_all(&repo);

    let _ = std::fs::remove_dir_all(&origin);
}

#[test]

fn merge_feature_survives_a_push_failure() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-pushfail-test", "a");

    sh(
        &repo,
        "git remote add origin /nonexistent/does-not-exist.git",
    );

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: false,
            },
            None,
            0,
        )
        .is_dirty()
    });

    assert!(dirty, "the local merge must still count as a change");

    assert_eq!(db.features["a"].status, FeatureStatus::Merged);

    let branch_gone = in_dir(&repo, || !forge_git::git_branch_exists("feature/a"));

    assert!(
        branch_gone,
        "feature branch should still be deleted despite the push failure"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

#[test]

fn merge_feature_refuses_when_the_branch_moved_since_the_gate_ran() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-race-test", "a");

    let gated_sha = db.features["a"].branch_sha.clone();

    // The race: a commit lands on `feature/a` that `db` never gated.

    sh(
        &repo,
        "git checkout -q feature/a && echo race > race.txt && git add -A && \
         git commit -qm race && git checkout -q main",
    );

    let raced_sha = in_dir(&repo, || forge_git::git_head_sha("feature/a")).unwrap();

    assert_ne!(
        gated_sha,
        Some(raced_sha),
        "the race must actually move the branch tip"
    );

    let dirty = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: true,
            },
            None,
            0,
        )
        .is_dirty()
    });

    assert!(!dirty, "a refused merge must not be reported as a change");

    assert_ne!(
        db.features["a"].status,
        FeatureStatus::Merged,
        "the ungated commit must not have been merged"
    );

    let main_log = in_dir(&repo, || {
        forge_git::run("git", &["log", "--oneline", "-1", "main"]).stdout
    });

    assert!(
        !main_log.contains("merge: a"),
        "trunk must not have advanced: {}",
        main_log
    );

    let branch_still_there = in_dir(&repo, || forge_git::git_branch_exists("feature/a"));

    assert!(
        branch_still_there,
        "a refused merge must not delete the feature branch"
    );

    let _ = std::fs::remove_dir_all(&repo);
}
