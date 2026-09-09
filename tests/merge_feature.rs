//! `execute_command`'s `MergeFeature` arm, against a real, in-process flowd
//! (`flowd-gate-authority`): the merge commit and the push are flowd's own
//! work now, in flowd's own private clone, never a `git merge`/`git push`
//! this process runs itself. See `tests/gate_authority.rs` for the CLI-level
//! (real `forgectl` subprocess) proof of the same mechanism, including the
//! `FORGECTL_CAPS=all` defeat test the feature's own test plan names first.

mod support;
use support::lib_helpers::*;

fn push_config(remote: &str) -> forge_flowd::config::PushConfig {
    forge_flowd::config::PushConfig {
        remote: remote.to_string(),
        key: PathBuf::from("/nonexistent/unused-for-local-remotes"),
        git_identity: "flowd <flowd@test-node>".to_string(),
    }
}

#[test]

fn merge_feature_pushes_trunk_when_origin_is_configured() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-push-test", "a");

    let origin = repo
        .parent()
        .unwrap()
        .join("forgectl-lib-merge-push-test-origin.git");

    sh(&repo, &format!("git init -q --bare {}", origin.display()));
    sh(&origin, "git symbolic-ref HEAD refs/heads/main");
    sh(
        &repo,
        &format!("git remote add origin {}", origin.display()),
    );
    sh(&repo, "git push -q origin main");

    let head_sha = db.features["a"].branch_sha.clone().unwrap();
    let workflow_hash = db.config().ci_cost_workflow_hash();
    let (socket, log_root) =
        start_scratch_flowd_granting(&["merge-feature"], Some(push_config("origin")));
    set_flowd_socket(&mut db, &socket, "merge-push-test");
    seed_passing_run(&log_root, "merge-push-test", &head_sha, &workflow_hash);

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

    let branch_gone = in_dir(&repo, || !forge_git::git_branch_exists("feature/a"));
    assert!(branch_gone, "feature branch should be deleted after merge");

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

    // `--no-push` never advances shared trunk, so flowd's role for it is
    // policy-plus-audit only (this arm's own doc comment) — no run-ledger
    // seeding, no push config needed, just the policy grant.
    let (socket, _log_root) = start_scratch_flowd_granting(&["merge-feature"], None);
    set_flowd_socket(&mut db, &socket, "merge-claim-test");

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

    // `--no-push`: policy-plus-audit only, same as `merge_feature_releases_the_claim`.
    let (socket, _log_root) = start_scratch_flowd_granting(&["merge-feature"], None);
    set_flowd_socket(&mut db, &socket, "merge-nopush-test");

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

/// `docs/technical/daemon.md` §8: a node with no `push:` configured cannot
/// perform a real `merge-feature` at all — there is no more silent
/// "single-node, no origin, stays local" fallback the way the pre-flowd
/// implementation had. flowd refuses cleanly (`error{internal}`, naming the
/// missing config), and nothing about the caller's repo or plan store
/// changes.
#[test]

fn merge_feature_without_a_push_config_fails_cleanly_and_merges_nothing() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-no-push-config-test", "a");

    let head_sha = db.features["a"].branch_sha.clone().unwrap();
    let workflow_hash = db.config().ci_cost_workflow_hash();
    let (socket, log_root) = start_scratch_flowd_granting(&["merge-feature"], None);
    set_flowd_socket(&mut db, &socket, "merge-no-push-config-test");
    seed_passing_run(
        &log_root,
        "merge-no-push-config-test",
        &head_sha,
        &workflow_hash,
    );

    let outcome = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: false,
            },
            None,
            0,
        )
    });

    assert!(
        !outcome.is_dirty(),
        "a merge flowd could not perform must not be reported as a change"
    );

    assert_ne!(
        db.features["a"].status,
        FeatureStatus::Merged,
        "nothing was actually merged"
    );

    let branch_still_there = in_dir(&repo, || forge_git::git_branch_exists("feature/a"));
    assert!(
        branch_still_there,
        "a failed merge must not delete the feature branch"
    );

    let _ = std::fs::remove_dir_all(&repo);
}

/// The test plan's own line: "flowd stopped: forgectl merge-feature refuses
/// by name; nothing is merged." No local fallback, ever — the client refuses
/// the moment the socket does not answer, before any git command runs.
#[test]

fn merge_feature_refuses_cleanly_when_flowd_is_not_running() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-lib-merge-flowd-down-test", "a");
    set_flowd_socket(
        &mut db,
        &unreachable_flowd_socket(),
        "merge-flowd-down-test",
    );

    let outcome = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "a".to_string(),

                no_push: false,
            },
            None,
            0,
        )
    });

    assert!(
        !outcome.is_dirty(),
        "a merge that never reached flowd must not be reported as a change"
    );
    assert_eq!(outcome.exit_code(), forge_core::exit::EXIT_REFUSED);

    assert_ne!(db.features["a"].status, FeatureStatus::Merged);

    let branch_still_there = in_dir(&repo, || forge_git::git_branch_exists("feature/a"));
    assert!(
        branch_still_there,
        "nothing was merged; nothing should be deleted"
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

    // No flowd needed at all: the re-verify check refuses before this arm
    // ever sends a gate request.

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
