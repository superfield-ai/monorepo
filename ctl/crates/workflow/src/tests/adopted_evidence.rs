// `include!`d into the same `mod tests` as `sync.rs`, sharing its helpers.

    /// `adopt-merged-external-evidence`: a recorded CI run rewrites every
    /// `ci_*` fact on the feature, including `ci_output`. The advisory exit
    /// `adopt-merged --ci-exit` recorded lives in its own field, so the run
    /// leaves it standing.
    #[test]
    fn a_recorded_ci_run_leaves_adopted_ci_evidence_in_place() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let repo = repo_with_worktree_ahead("forge-workflow-ci-adopted-evidence-test");
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&repo).unwrap();

        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        let sha = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .args(["rev-parse", "main"])
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();
        let adoption = forge_core::adopt::Adoption {
            sha: &sha,
            on_trunk: true,
            branch: None,
            ci_exit: Some(3),
            replaces: None,
        };
        forge_core::adopt::adopt_merged(&mut db, "x", &adoption, 0).unwrap();
        let expected = forge_core::adopt::evidence_line(&db.features["x"]).unwrap();
        set_ci_command(&mut db, "echo from-the-run");

        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();

        assert!(msg.contains("ci=PASS"), "{msg}");
        assert_eq!(
            forge_core::adopt::evidence_line(&db.features["x"]).as_deref(),
            Some(expected.as_str()),
            "the run cleared the adopted evidence; ci_output is now {:?}",
            db.features["x"].ci_output
        );

        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }
