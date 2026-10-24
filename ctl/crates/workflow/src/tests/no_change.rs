// `ctl-no-change-ci-skip` — `include!`d into the same `mod tests` as
// `sync.rs`, sharing its helpers.

    /// A branch equal to trunk records a no-change result with its reason,
    /// and starts nothing: no slot, log or cache under the process's cwd,
    /// and no CI verdict on the feature. Needs no container.
    #[test]
    fn run_ci_on_a_branch_equal_to_trunk_records_no_change_and_starts_nothing() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-no-change-test");
        sh(&repo.join("../wt-x"), "git reset -q --hard main");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        // A command that would leave a mark if anything ran it.
        set_ci_command(&mut db, "touch ran-the-ci-command");
        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(msg.contains("ci=NO-CHANGE"), "got: {}", msg);
        let f = &db.features["x"];
        assert!(!f.ci_checks_green);
        assert!(f.ci_run_id.is_none(), "a run was logged: {:?}", f.ci_run_id);
        assert!(f.ci_head_sha.is_none());
        assert_eq!(f.ci_output.as_deref(), Some(NO_CHANGE_REASON));
        assert!(f.draft);
        assert!(!repo.join(".forgectl.state").exists(), "node state was created");
        assert!(!repo.join("../wt-x/ran-the-ci-command").exists());

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Defeat run: one commit ahead, and the run goes on to the profile or
    /// the full command instead of recording no-change.
    #[test]
    fn run_ci_with_one_commit_ahead_does_not_record_no_change() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-ci-one-commit-test");
        sh(
            &repo.join("../wt-x"),
            "echo hi > f.txt && git add -A && git commit -qm wt",
        );
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "true");
        // With docker it runs; without, it is refused by name. Either way it
        // is not the no-change shortcut.
        let outcome = run_ci(&mut db, "x");
        std::env::set_current_dir(&previous).unwrap();

        let text = match outcome {
            Ok(m) | Err(m) => m,
        };
        assert!(!text.contains("NO-CHANGE"), "got: {}", text);
        assert_ne!(db.features["x"].ci_output.as_deref(), Some(NO_CHANGE_REASON));

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }
