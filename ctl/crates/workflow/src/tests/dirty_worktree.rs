// `run-ci-refuses-dirty-worktree` — `include!`d into the same `mod tests` as
// `sync.rs`, sharing its helpers.

    /// Nothing a refused run may leave behind: no CI verdict on the feature
    /// and no node state (slots, logs, caches) under the process's cwd.
    fn assert_nothing_recorded(db: &Database, repo: &Path) {
        let f = &db.features["x"];
        assert!(!f.ci_checks_green);
        assert!(f.ci_head_sha.is_none(), "ci_head_sha recorded: {:?}", f.ci_head_sha);
        assert!(f.ci_run_id.is_none(), "ci_run_id recorded: {:?}", f.ci_run_id);
        assert!(f.ci_output.is_none(), "ci_output recorded");
        assert!(
            !repo.join(".forgectl.state").exists(),
            "a refused run created node state (slot, log or cache)"
        );
    }

    /// A worktree with a modified, a staged and a deleted tracked file is
    /// refused by name, listing every path, before anything is recorded.
    #[test]
    fn ci_refuses_a_worktree_with_uncommitted_tracked_changes() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree_ahead("forge-workflow-ci-dirty-worktree-test");
        let wt = repo.join("../wt-x");
        sh(
            &wt,
            "echo a > staged.txt && echo b > deleted.txt && git add -A && git commit -qm wt",
        );
        sh(
            &wt,
            "echo changed > marker.txt && echo s >> staged.txt && git add staged.txt && rm deleted.txt",
        );
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "true");
        let err = run_ci(&mut db, "x").unwrap_err();
        std::env::set_current_dir(&previous).unwrap();

        assert!(err.contains("refused"), "got: {}", err);
        assert!(err.contains("uncommitted tracked changes"), "got: {}", err);
        assert!(err.contains("commit or stash"), "got: {}", err);
        for path in ["marker.txt", "staged.txt", "deleted.txt"] {
            assert!(err.contains(path), "{} not named in: {}", path, err);
        }
        assert!(db.features["x"].branch_sha.is_none(), "branch_sha recorded");
        assert_nothing_recorded(&db, &repo);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// `sync-all` runs the same gate: its ci step fails by name on a dirty
    /// worktree instead of recording a verdict.
    #[test]
    fn sync_all_refuses_a_worktree_with_uncommitted_tracked_changes() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree_ahead("forge-workflow-sync-all-dirty-worktree-test");
        let wt = repo.join("../wt-x");
        sh(&wt, "echo changed > marker.txt");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "true");
        let report = sync_all_feature(&mut db, "x");
        std::env::set_current_dir(&previous).unwrap();

        assert!(!report.every_gate_ran(), "got: {:?}", report.messages);
        let ci_line = report
            .messages
            .iter()
            .find(|m| m.contains("ci FAILED"))
            .unwrap_or_else(|| panic!("no failed ci gate in {:?}", report.messages));
        assert!(ci_line.contains("uncommitted tracked changes"), "got: {}", ci_line);
        assert!(ci_line.contains("marker.txt"), "got: {}", ci_line);
        assert_nothing_recorded(&db, &repo);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Untracked build output alone, ignored or not, passes the dirty check.
    /// Needs no container, so the CI lane runs it; the end-to-end run below
    /// is in `ci/not-run-in-ci.tsv` with its siblings.
    #[test]
    fn untracked_build_output_alone_does_not_refuse() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree("forge-workflow-untracked-output-check-test");
        let wt = repo.join("../wt-x");
        sh(
            &wt,
            "echo target/ > .gitignore && git add -A && git commit -qm wt \
             && mkdir -p target/debug .forge-tmp && echo o > target/debug/out \
             && echo t > .forge-tmp/scratch",
        );
        let wt = wt.canonicalize().unwrap();
        let wt = wt.to_str().unwrap();

        assert_eq!(forge_git::git_tracked_changes_in(Some(wt)), Ok(Vec::new()));
        assert!(refuse_dirty_checkout("x", Some(wt)).is_ok());
        sh(Path::new(wt), "echo changed > marker.txt");
        let err = refuse_dirty_checkout("x", Some(wt)).unwrap_err();
        assert!(err.contains("marker.txt"), "got: {}", err);
        // The checkout's own path is not an untracked path: the CI lane's TMPDIR is
        // `<workspace>/.forge-tmp`, so the scratch checkout lives under that name.
        let listed = err.replace(wt, "<checkout>");
        assert!(!listed.contains(".forge-tmp"), "untracked path named: {}", err);
        assert!(!listed.contains("target/"), "untracked path named: {}", err);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// Untracked build output alone, ignored or not, does not refuse: the
    /// run goes ahead and passes.
    #[test]
    fn ci_ignores_untracked_build_output() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree_ahead("forge-workflow-ci-untracked-output-test");
        let wt = repo.join("../wt-x");
        sh(
            &wt,
            "echo hi > f.txt && echo target/ > .gitignore && git add -A && git commit -qm wt \
             && mkdir -p target/debug .forge-tmp && echo o > target/debug/out \
             && echo t > .forge-tmp/scratch",
        );
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        set_ci_command(&mut db, "test -f f.txt");
        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(msg.contains("ci=PASS"), "got: {}", msg);
        assert!(db.features["x"].ci_checks_green);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A worktree whose HEAD moved past the sha the plan recorded is refused
    /// by name, both shas given, before anything is recorded.
    #[test]
    fn ci_refuses_a_worktree_head_that_is_not_the_recorded_branch_sha() {
        let _guard = lock_cwd();
        let repo = repo_with_worktree_ahead("forge-workflow-ci-head-moved-test");
        let wt = repo.join("../wt-x");
        sh(&wt, "echo one > f.txt && git add -A && git commit -qm one");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();
        let recorded = forge_git::git_head_sha("feature/x").unwrap();
        sh(&wt, "echo two > f.txt && git add -A && git commit -qm two");
        let head = forge_git::git_head_sha("feature/x").unwrap();

        let mut db = Database::new();
        let mut f = feature("x", "feature/x");
        f.branch_sha = Some(recorded.clone());
        db.add_feature(f);
        set_ci_command(&mut db, "true");
        let err = run_ci(&mut db, "x").unwrap_err();
        std::env::set_current_dir(&previous).unwrap();

        assert_ne!(recorded, head);
        assert!(err.contains("refused"), "got: {}", err);
        assert!(err.contains(&head), "head not named in: {}", err);
        assert!(err.contains(&recorded), "recorded sha not named in: {}", err);
        assert!(err.contains("sync-branch x"), "got: {}", err);
        assert_eq!(db.features["x"].branch_sha.as_deref(), Some(recorded.as_str()));
        assert_nothing_recorded(&db, &repo);

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }
