// `ci-run-records-empty-sha` — `include!`d into the same `mod tests` as
// `sync.rs`, sharing its helpers.

    /// `ci-run-records-empty-sha`: with no `branch_sha` recorded (sync-branch
    /// never ran), `run_ci` resolves the branch head from git, records it on
    /// the feature, and stamps the verdict with it instead of running under
    /// an empty sha.
    #[test]
    fn ci_without_a_recorded_branch_sha_runs_under_the_branch_head() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree_ahead("forge-workflow-ci-empty-sha-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        assert!(db.features["x"].branch_sha.is_none());
        sh(
            &repo.join("../wt-x"),
            "echo hi > f.txt && git add -A && git commit -qm wt",
        );
        set_ci_command(&mut db, "true");
        let head = forge_git::git_head_sha("feature/x").unwrap();

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(msg.contains("ci=PASS"), "got: {}", msg);
        assert_eq!(head.len(), 40);
        assert_eq!(db.features["x"].branch_sha.as_deref(), Some(head.as_str()));
        assert_eq!(db.features["x"].ci_head_sha.as_deref(), Some(head.as_str()));

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }
