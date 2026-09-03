    // Unit tests for the forgectl subprocess boundary (`forge_binary.rs`).
    // The end-to-end version of these — the real `workctl` binary, no
    // `forgectl` on `PATH`, checking process exit codes and stderr — lives in
    // `workctl/tests/standalone.rs`.

    #[test]
    fn probe_forge_binary_accepts_anything_the_os_can_spawn() {
        // `true --version` is a real, spawnable command (coreutils' `true`
        // understands `--version` and exits 0), so this is the "forgectl is
        // fine" case without depending on a real forgectl being built.
        assert!(probe_forge_binary("true").is_ok());
    }

    #[test]
    fn probe_forge_binary_rejects_a_binary_that_does_not_exist() {
        let err = probe_forge_binary("forgectl-definitely-does-not-exist-anywhere-xyz")
            .expect_err("nothing on PATH can answer to this name");
        assert!(!err.is_empty());
    }

    #[test]
    fn require_forge_passes_through_a_runnable_binary_without_printing_anything_useful() {
        // No assertion on stdout/stderr here — just that the happy path does
        // not refuse. The message itself is covered by
        // `forge_refusal_message_names_the_binary_flag_and_operations` below.
        assert!(require_forge("true", "--forge", &[ForgeOp::SyncAll]).is_ok());
    }

    #[test]
    fn require_forge_refuses_a_missing_binary_with_exit_refused() {
        let outcome = require_forge(
            "forgectl-definitely-does-not-exist-anywhere-xyz",
            "--forge",
            &[ForgeOp::EnsureWorktree],
        )
        .expect_err("a binary the OS cannot spawn must be refused, not silently accepted");
        assert_eq!(outcome.exit_code(), forge_core::exit::EXIT_REFUSED);
        assert!(!outcome.is_dirty(), "a refusal before any claim changes nothing");
    }

    #[test]
    fn forge_refusal_message_names_the_binary_flag_and_operations() {
        let msg = forge_refusal_message(
            "my-forgectl",
            "--forge",
            &[ForgeOp::EnsureWorktree, ForgeOp::SyncAll],
            "No such file or directory (os error 2)",
        );
        assert!(msg.contains("my-forgectl"), "must name the binary: {}", msg);
        assert!(msg.contains("--forge"), "must name the flag: {}", msg);
        assert!(
            msg.contains("ensure-worktree") && msg.contains("sync-all"),
            "must name the operations that need it: {}",
            msg
        );
        assert!(
            msg.contains("No such file or directory"),
            "must carry the actual OS error, not just say something failed: {}",
            msg
        );
    }

    /// The registry is the whole boundary (criterion 1) — pinned here so an
    /// added or removed shell-out is a deliberate edit to this list, not a
    /// silent drift between what `workctl` actually does and what this array
    /// says it can do.
    #[test]
    fn the_forge_op_registry_names_exactly_the_known_subprocess_calls() {
        let subcommands: Vec<&str> = FORGE_OPS.iter().map(|op| op.subcommand()).collect();
        assert_eq!(
            subcommands,
            vec![
                "ensure-worktree",
                "find-worktree",
                "sync-all",
                "merge-feature",
                "cleanup-worktrees",
            ],
            "`auto-loop` is gone as of `workctl-continuous-loop`: `workctl run` no \
             longer shells out to `forgectl auto-loop` at all — see `continuous.rs`"
        );
    }

    #[test]
    fn release_claim_and_save_clears_the_claim_on_disk() {
        let store = TempStore::new("release-claim-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        f.claimed_by = Some(TEST_CALLER.to_string());
        f.claimed_at = Some(1_000);
        db.add_feature(f);
        db.save(&db_path).unwrap();

        release_claim_and_save(&mut db, &db_path, "auth");

        assert!(
            db.features["auth"].claimed_by.is_none(),
            "the in-memory claim must be gone"
        );
        assert!(db.features["auth"].claimed_at.is_none());

        let on_disk = Database::load(&db_path).unwrap();
        assert!(
            on_disk.features["auth"].claimed_by.is_none(),
            "and the release has to be on disk, or a concurrent workctl would still see the \
             old claim"
        );
    }

    #[test]
    fn release_claim_and_save_is_a_no_op_on_an_unclaimed_feature() {
        let store = TempStore::new("release-claim-noop-test");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        f.claimed_by = None;
        f.claimed_at = None;
        db.add_feature(f);
        db.save(&db_path).unwrap();

        // Must not panic or corrupt anything when there was nothing to release.
        release_claim_and_save(&mut db, &db_path, "auth");
        assert!(db.features["auth"].claimed_by.is_none());
    }

    /// The scenario this whole feature exists to close: a forge that vanishes
    /// between claiming a feature and preparing its worktree must not leave
    /// the claim standing.
    #[test]
    fn a_worktree_that_cannot_be_prepared_releases_the_claim_it_was_taken_under() {
        let store = TempStore::new("work-release-on-worktree-failure");
        let db_path = store.path();

        let mut db = Database::new();
        let mut f = work_feature();
        f.dependencies.clear();
        db.add_feature(f.clone());
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        let outcome = run_work(
            &mut db,
            &db_path,
            WorkArgs {
                vendor: "v".into(),
                flow: "test-flow".into(),
                feature: Some(f.id.clone()),
                sync: false,
                // Spawnable (so the preflight check passes and the claim is
                // taken) but not forgectl-shaped, so `ensure-worktree`
                // itself fails once `run_work` actually gets there.
                forge: "true".into(),
                worktree: true,
                allow_unsandboxed: true,
                max_steps: 5,
                timeout: 10,
                verbose: false,
                dry_run: false,
            },
            TEST_CALLER,
        );

        assert!(
            !outcome.succeeded(),
            "the worktree never materialized, so this run did not do what it was asked"
        );
        assert!(
            db.features[&f.id].claimed_by.is_none(),
            "a claim that never got as far as an agent must not strand the feature"
        );
        let on_disk = Database::load(&db_path).unwrap();
        assert!(
            on_disk.features[&f.id].claimed_by.is_none(),
            "the release has to be on disk, not just in this process's memory"
        );
    }
