// Split from `tests/sync.rs` to keep that file under the navigation ceiling.

    /// The gap this closes: a rebase moves `branch_sha` forward, but until CI
    /// runs again `ci_head_sha` still points at the old commit — that mismatch
    /// is what makes the staleness detectable by `check_merge_ready`.
    #[test]
    fn sync_branch_alone_leaves_ci_head_sha_pointing_at_the_old_commit() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree_ahead("forge-workflow-ci-stale-sync-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "true");

        sync_branch(&mut db, "x").unwrap();
        run_ci(&mut db, "x").unwrap();
        let ci_head_sha_before = db.features["x"].ci_head_sha.clone();

        // A new commit lands on the branch (e.g. a rebase), but CI is not
        // re-run — only the branch sync happens.
        sh(
            &repo.join("../wt-x"),
            "echo more > more.txt && git add -A && git commit -qm more",
        );
        sync_branch(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        let branch_sha_after = db.features["x"].branch_sha.clone();
        assert_ne!(
            branch_sha_after, ci_head_sha_before,
            "the new commit should have moved branch_sha"
        );
        assert_eq!(
            db.features["x"].ci_head_sha, ci_head_sha_before,
            "ci_head_sha must not move without CI actually running again"
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }
