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
