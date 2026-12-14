//! Integration tests for the speculative merge queue (`forgectl-speculative-merge-queue`).

use crate::support;
use support::lib_helpers::*;

#[test]
fn test_cli_queue_add_and_inspection() {
    let _guard = lock_cwd();

    let (repo, mut db) = repo_with_ready_feature("forgectl-spec-queue-cli-test", "feat-a");

    // Add second feature
    sh(
        &repo,
        "git checkout -qb feature/b && echo b > b.txt && git add -A && git commit -qm feat-b \
         && git checkout -q main",
    );
    let sha_b = in_dir(&repo, || forge_git::git_head_sha("feature/b")).unwrap();
    let mut fb = make_feature("feat-b");
    fb.branch_name = "feature/b".to_string();
    fb.branch_sha = Some(sha_b);
    db.add_feature(fb);

    // 1. queue-add feat-a: returns changed and adds to queue
    let outcome = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::QueueAdd {
                id: "feat-a".to_string(),
            },
            None,
            100,
        )
    });
    assert!(outcome.is_dirty());
    assert_eq!(db.queue_position("feat-a"), Some(1));

    // 2. queue-add feat-a again: idempotent (still position 1)
    let outcome2 = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::QueueAdd {
                id: "feat-a".to_string(),
            },
            None,
            101,
        )
    });
    assert!(outcome2.is_dirty());
    assert_eq!(db.queue_position("feat-a"), Some(1));

    // 3. queue-add feat-b: position 2
    let outcome3 = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::QueueAdd {
                id: "feat-b".to_string(),
            },
            None,
            102,
        )
    });
    assert!(outcome3.is_dirty());
    assert_eq!(db.queue_position("feat-b"), Some(2));

    // Compose speculative tree for feat-a
    let comp_a = forge_workflow::speculative_queue::compose_speculative_tree(
        &db,
        "feat-a",
        Some(repo.to_str().unwrap()),
    )
    .expect("compose feat-a succeeds");
    if let Some(entry) = db.queue_entry_mut("feat-a") {
        entry.speculative_tree = Some(comp_a.tree_sha.clone());
        entry.speculative_commit = Some(comp_a.commit_sha.clone());
        entry.speculative_entries = comp_a.entries_included.clone();
        entry.expected_trunk_parent = Some(comp_a.expected_trunk_parent.clone());
    }

    // 4. show-feature executes with success
    let show_outcome = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::ShowFeature {
                id: "feat-a".to_string(),
            },
            None,
            0,
        )
    });
    assert_eq!(show_outcome.exit_code(), 0);

    // 5. check-merge-ready executes with success
    let check_outcome = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::CheckMergeReady {
                id: "feat-a".to_string(),
                batch: false,
            },
            None,
            0,
        )
    });
    assert_eq!(check_outcome.exit_code(), 0);

    // 6. Fast-forward merge via merge-feature --no-push
    let (socket, _log_root) = start_scratch_flowd_granting(&["merge-feature"], None);
    set_flowd_socket(&mut db, &socket, "spec-queue-test");

    let merge_outcome = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "feat-a".to_string(),
                no_push: true,
                batch: false,
            },
            None,
            0,
        )
    });
    assert!(merge_outcome.is_dirty());
    let current_trunk = in_dir(&repo, || forge_git::git_head_sha("main")).unwrap();
    assert_eq!(current_trunk, comp_a.commit_sha);
    assert_eq!(db.features["feat-a"].status, FeatureStatus::Merged);

    let _ = std::fs::remove_dir_all(&repo);
}

/// `forgectl-merge-feature-lands-batch-local`: a queued feature cannot join a
/// batch, and a batch member cannot join the queue. Each refusal is exit 6.
#[test]
fn test_batch_compose_of_a_queued_feature_is_refused() {
    let _guard = lock_cwd();
    let (repo, mut db) = repo_with_ready_feature("forgectl-spec-queue-batch-a", "feat-a");
    in_dir(&repo, || {
        let added = execute_command(
            &mut db,
            Commands::QueueAdd {
                id: "feat-a".into(),
            },
            None,
            1,
        );
        assert!(added.is_dirty());
        let compose = forgectl::BatchCommands::BatchCompose {
            name: "n".into(),
            members: vec!["feat-a".into()],
        };
        let refused = execute_command(&mut db, Commands::Batch(compose), None, 2);
        assert_eq!(refused.exit_code(), EXIT_REFUSED);
        assert!(db.batch("n").is_none());
    });
    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn test_queue_add_of_a_batch_member_is_refused() {
    let _guard = lock_cwd();
    let (repo, mut db) = repo_with_ready_feature("forgectl-spec-queue-batch-b", "feat-a");
    in_dir(&repo, || {
        let compose = forgectl::BatchCommands::BatchCompose {
            name: "n".into(),
            members: vec!["feat-a".into()],
        };
        let composed = execute_command(&mut db, Commands::Batch(compose), None, 1);
        assert!(composed.is_dirty(), "compose stores the batch");
        let refused = execute_command(
            &mut db,
            Commands::QueueAdd {
                id: "feat-a".into(),
            },
            None,
            2,
        );
        assert_eq!(refused.exit_code(), EXIT_REFUSED);
        assert_eq!(db.queue_position("feat-a"), None);
    });
    let _ = std::fs::remove_dir_all(&repo);
}

/// `forgectl-batch-ci-through-flowd`: on the push path a queued feature sends
/// its speculative commit as `head_sha` and the queue's expected trunk parent
/// as the expected trunk. flowd finds the queue's ledger run under that
/// commit, and the remote trunk becomes that commit.
#[test]
fn test_push_path_of_a_queued_feature_lands_its_speculative_commit() {
    let _guard = lock_cwd();
    let (repo, mut db) = repo_with_ready_feature("forgectl-spec-queue-push", "feat-a");
    let origin = repo.parent().unwrap().join(format!(
        "{}-origin.git",
        repo.file_name().unwrap().to_string_lossy()
    ));
    let _ = std::fs::remove_dir_all(&origin);
    sh(&repo, &format!("git init -q --bare {}", origin.display()));
    sh(&origin, "git symbolic-ref HEAD refs/heads/main");
    sh(
        &repo,
        &format!("git remote add origin {}", origin.display()),
    );
    sh(&repo, "git push -q origin main");

    let added = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::QueueAdd {
                id: "feat-a".to_string(),
            },
            None,
            1,
        )
    });
    assert!(added.is_dirty());
    let comp = forge_workflow::speculative_queue::compose_speculative_tree(
        &db,
        "feat-a",
        Some(repo.to_str().unwrap()),
    )
    .expect("compose feat-a succeeds");
    let branch_sha = db.features["feat-a"].branch_sha.clone().unwrap();
    assert_ne!(
        comp.commit_sha, branch_sha,
        "the queue tests a composed commit"
    );
    if let Some(entry) = db.queue_entry_mut("feat-a") {
        entry.speculative_tree = Some(comp.tree_sha.clone());
        entry.speculative_commit = Some(comp.commit_sha.clone());
        entry.speculative_entries = comp.entries_included.clone();
        entry.expected_trunk_parent = Some(comp.expected_trunk_parent.clone());
    }

    let push = forge_flowd::config::PushConfig {
        remote: "origin".to_string(),
        key: PathBuf::from("/nonexistent/unused-for-local-remotes"),
        git_identity: "flowd <flowd@test-node>".to_string(),
    };
    let (socket, log_root) = start_scratch_flowd_granting(&["merge-feature"], Some(push));
    set_flowd_socket(&mut db, &socket, "spec-queue-push");
    // The queue's ledger run is under the speculative commit only.
    let hash = db.config().ci_cost_workflow_hash();
    seed_passing_run(&log_root, "spec-queue-push", &comp.commit_sha, &hash);

    let outcome = in_dir(&repo, || {
        execute_command(
            &mut db,
            Commands::MergeFeature {
                id: "feat-a".to_string(),
                no_push: false,
                batch: false,
            },
            None,
            0,
        )
    });
    assert_eq!(outcome.exit_code(), 0);
    let remote = forge_git::run_in(
        "git",
        &["rev-parse", "main"],
        Some(origin.to_str().unwrap()),
    );
    assert_eq!(
        remote.stdout.trim(),
        comp.commit_sha,
        "the remote trunk is the speculative commit"
    );
    assert_eq!(
        in_dir(&repo, || forge_git::git_head_sha("main")).unwrap(),
        comp.commit_sha
    );
    assert_eq!(db.features["feat-a"].status, FeatureStatus::Merged);
    assert_eq!(db.queue_position("feat-a"), None);

    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&origin);
}
