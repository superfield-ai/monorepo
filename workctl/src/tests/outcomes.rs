    // --- Outcomes that used to be discarded ---

    /// A store path occupied by something that is not a plan store.
    ///
    /// Every save into it fails, and re-running will not help, so it is
    /// `SaveOutcome::Failed` and exit 5 — the same fixture
    /// `tests/save_exit_codes.rs` uses on the `forgectl` side, for the same
    /// reason: it is the one way to make a save fail that does not depend on
    /// timing.
    fn unsaveable(store: &TempStore) -> PathBuf {
        let path = store.path();
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("someone-elses-file.txt"), "not a plan\n").unwrap();
        path
    }

    /// The plan store's code for a save that re-running cannot fix. A literal
    /// on purpose, as in `tests/save_exit_codes.rs`: 5 is the part callers
    /// depend on.
    const SAVE_FAILED: i32 = 5;

    /// The command started, checked, and correctly refused. A literal for the
    /// same reason.
    const REFUSED: i32 = 6;

    /// A budget halt the store would not accept is not a halt anybody can act
    /// on: the marker exists only in memory, and the next `flow auto` resumes
    /// an execution that never learned it was stopped.
    #[test]
    fn a_budget_halt_that_cannot_be_written_down_is_reported() {
        let store = TempStore::new("flow-budget-halt-unsaved");
        let db_path = unsaveable(&store);

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "fake", r#"{"novel": true}"#);
        let exec_id = db
            .flow_start_with_options(
                "test-flow",
                StartOptions {
                    // Spent before the first step, so the budget check is the
                    // first thing in the loop that touches the store.
                    budget: Some(Budget {
                        max_tokens: Some(0),
                        max_usd: None,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();

        let err = flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        )
        .expect_err("an unsaved halt must not read as a clean stop");
        assert_eq!(err.exit_code(), SAVE_FAILED, "got: {}", err);
        assert!(
            err.to_string().contains("spend past its budget"),
            "the report must say what the lost write costs: {}",
            err
        );
    }

    /// A step that ran, was paid for, and whose record did not land ends the
    /// run rather than buying the next one.
    #[test]
    fn a_step_whose_result_cannot_be_saved_stops_the_run() {
        let store = TempStore::new("flow-advance-unsaved");
        let db_path = unsaveable(&store);

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "fake", r#"{"novel": true}"#);
        let exec_id = db.flow_start("test-flow").unwrap();

        let err = flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        )
        .expect_err("an advance nobody can resume from must not read as progress");
        assert_eq!(err.exit_code(), SAVE_FAILED, "got: {}", err);
        assert!(
            err.to_string().contains("pay for it twice"),
            "the report must say what re-running would cost: {}",
            err
        );
    }

    /// When the advance fails *and* the save fails, the save is the one the
    /// caller hears about: "could not advance" claims the record is on disk.
    #[test]
    fn a_failed_advance_that_also_could_not_save_reports_the_lost_write() {
        let store = TempStore::new("flow-badreply-unsaved");
        let db_path = unsaveable(&store);

        let mut db = Database::new();
        register_test_flow(&mut db);
        // The first step expects JSON; this vendor returns prose.
        echo_vendor(&mut db, "fake", "I am not JSON");
        let exec_id = db.flow_start("test-flow").unwrap();

        let err = flow_engine::run_flow_to_completion(
            &mut db,
            &db_path,
            &exec_id,
            &exec_id,
            &test_run_config("fake"),
        )
        .expect_err("a reply the step cannot use is still an error");
        assert!(
            matches!(err, flow_engine::RunError::NotSaved { .. }),
            "the lost write outranks the unusable reply: {:?}",
            err
        );
        assert_eq!(err.exit_code(), SAVE_FAILED);
    }

    /// A claim that never reached the disk closes no race, so `run_work` stops
    /// rather than running an agent on a feature it only thinks it holds.
    #[test]
    fn work_stops_when_its_claim_could_not_be_saved() {
        let store = TempStore::new("work-claim-unsaved");
        let db_path = unsaveable(&store);

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", "hi");
        db.add_feature(ready_to_work_feature());

        let outcome = run_work(
            &mut db,
            &db_path,
            WorkArgs {
                vendor: "v".into(),
                flow: "test-flow".into(),
                feature: Some("auth".into()),
                sync: false,
                forge: "forgectl".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 1,
                timeout: 10,
                verbose: false,
                dry_run: false,
            },
            TEST_CALLER,
        );
        assert_eq!(
            outcome.exit_code(),
            SAVE_FAILED,
            "an unsaved claim must not read as a claim"
        );
        assert!(
            !outcome.is_dirty(),
            "the save already failed; asking for it again would print the same loss twice"
        );
    }

    /// A feature with no dependencies, so `run_work` gets past selection.
    fn ready_to_work_feature() -> Feature {
        Feature {
            dependencies: Vec::new(),
            ..work_feature()
        }
    }

    // --- The forge's merge verdict, as workctl reads it ---

    /// Write an executable stand-in for the forge binary.
    ///
    /// `body` is a shell script; it is handed the same argv the real forge
    /// gets, so it can answer `merge-feature` one way and `cleanup-worktrees`
    /// another.
    fn fake_forge(store: &TempStore, name: &str, body: &str) -> PathBuf {
        let path = store.dir().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{}\n", body)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Then wait until it will actually run. Writing a program and
        // immediately executing it races with every other test in this binary:
        // the tests run in parallel, and a `fork` in any of them during the
        // window where this file was open for writing leaves the child holding
        // that descriptor, which is `ETXTBSY` to the exec here. The file is
        // finished and correct; the only question is when the unrelated child
        // exits, so this asks rather than assuming.
        for _ in 0..200 {
            match std::process::Command::new(&path).arg("probe").output() {
                Ok(_) => return path,
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("the fake forge must be runnable: {}", e),
            }
        }
        panic!("the fake forge at {} never became runnable", path.display());
    }

    /// The defect this whole feature is named for, from the harness side: a
    /// forge that refuses and exits 0 must not be read as a forge that merged.
    ///
    /// This is what an older `forgectl` on `PATH` does, and `--forge` names a
    /// binary rather than a build, so it is reachable today.
    #[test]
    fn a_refusal_that_exits_zero_is_not_a_merge() {
        let store = TempStore::new("merge-refusal-exit-zero");
        let forge = fake_forge(
            &store,
            "old-forge",
            "echo \"auth: NOT ready — checks-not-green\"; exit 0",
        );

        let err = merge_feature(forge.to_str().unwrap(), &store.path(), "auth", true)
            .expect_err("a refusal must not come back as Ok");
        assert!(
            err.contains("without reporting a merge"),
            "the harness must say why it did not believe it: {}",
            err
        );
    }

    /// A forge that refuses with a non-zero status — what this build does —
    /// reports the reason it printed rather than an empty string.
    #[test]
    fn a_refusal_that_exits_non_zero_carries_its_reason() {
        let store = TempStore::new("merge-refusal-exit-six");
        let forge = fake_forge(
            &store,
            "forge",
            "echo \"auth: NOT ready — checks-not-green\" >&2; exit 6",
        );

        let err = merge_feature(forge.to_str().unwrap(), &store.path(), "auth", true)
            .expect_err("exit 6 is a refusal");
        assert!(err.contains("exit 6"), "got: {}", err);
        assert!(err.contains("checks-not-green"), "got: {}", err);
    }

    /// And a forge that actually merged is still believed.
    #[test]
    fn a_reported_merge_is_a_merge() {
        let store = TempStore::new("merge-reported");
        let forge = fake_forge(
            &store,
            "forge",
            "case \"$1\" in merge-feature) echo \"Merged auth (feature/auth) into main. \
             Branch deleted.\";; esac",
        );

        let said = merge_feature(forge.to_str().unwrap(), &store.path(), "auth", true)
            .expect("a reported merge must be accepted");
        assert!(said.contains("Merged auth"), "got: {}", said);
    }

    /// `workctl-continuous-loop` (criterion 9): `merge_feature` must never
    /// grant itself the `gate` capability on the subprocess it spawns.
    /// Merge authority has to come from the operator's own configuration —
    /// `granted_gate` says whether the operator granted it, computed once
    /// from `$FORGECTL_CAPS` at the CLI dispatch boundary
    /// (`forgectl_caps_grants_gate`) — and `merge_feature` must refuse
    /// before it ever spawns anything when that grant is absent, rather
    /// than silently lacking authority or crashing on `forgectl`'s own
    /// capability refusal deep inside a run.
    #[test]
    fn merge_feature_refuses_without_a_call_when_the_operator_has_not_granted_gate() {
        let store = TempStore::new("merge-ungranted-gate");
        // A forge that would merge *anything* it is asked — if this ever ran,
        // the test would pass for the wrong reason, so the fixture is built
        // to make "the subprocess was never spawned" the only way to pass.
        let forge = fake_forge(
            &store,
            "forge",
            "echo \"Merged auth (feature/auth) into main. Branch deleted.\"",
        );

        let err = merge_feature(forge.to_str().unwrap(), &store.path(), "auth", false)
            .expect_err("without an operator grant, merge_feature must refuse on its own");
        assert!(
            err.contains("FORGECTL_CAPS"),
            "the refusal has to name the fix: {}",
            err
        );
        assert!(
            !err.contains("Merged auth"),
            "and must not have run the forge to get it: {}",
            err
        );
    }

    /// The other half: with the operator's own grant present (`granted_gate:
    /// true`, standing in for an ambient `$FORGECTL_CAPS=gate` the operator
    /// set), `merge_feature` proceeds — and sets no `FORGECTL_CAPS` of its
    /// own on the child, unlike the self-granting version this replaced.
    #[test]
    fn merge_feature_proceeds_once_the_operator_has_granted_gate() {
        let store = TempStore::new("merge-granted-gate");
        let forge = fake_forge(
            &store,
            "forge",
            "case \"$1\" in merge-feature) \
               echo \"Merged auth (feature/auth) into main. Branch deleted.\";; \
             esac",
        );

        let said = merge_feature(forge.to_str().unwrap(), &store.path(), "auth", true)
            .expect("an operator-granted gate must let the merge through");
        assert!(said.contains("Merged auth"), "got: {}", said);
    }

    /// The loop gives up on a feature the forge would not merge, instead of
    /// re-offering it every iteration on the strength of a zero exit.
    #[test]
    fn the_loop_stops_retrying_a_feature_the_forge_refused() {
        let store = TempStore::new("merge-loop-gives-up");
        let forge = fake_forge(
            &store,
            "old-forge",
            "echo \"auth: NOT ready — checks-not-green\"; exit 0",
        );

        let mut db = Database::new();
        // Every gate green, so the harness itself has no objection and the
        // question is entirely what it does with the forge's answer.
        db.add_feature(Feature {
            dependencies: Vec::new(),
            draft: false,
            mergeable: true,
            branch_behind: false,
            branch_sha: Some("a".repeat(40)),
            ci_checks_green: true,
            ci_tests_collected: 1,
            ci_tests_executed: 1,
            ci_head_sha: Some("a".repeat(40)),
            review_verdict: forge_core::GateVerdict::Pass,
            review_head_sha: Some("a".repeat(40)),
            ..work_feature()
        });

        assert!(
            db.check_merge_ready("auth").is_empty(),
            "the fixture must reach the forge call: {:?}",
            db.check_merge_ready("auth")
        );

        let keep_going = merge_if_ready(&mut db, &store.path(), forge.to_str().unwrap(), "auth", true);
        assert!(
            !keep_going,
            "a merge the forge refused must take the feature out of the retry set"
        );
    }

    /// Every forge invocation writes a version banner to stderr, so "stderr is
    /// not empty" says nothing about whether the forge explained itself. Read
    /// raw, that banner *became* the explanation: `forge ensure-worktree
    /// failed: forgectl 0.1.0 (…) · by superfield.co`.
    #[test]
    fn the_forges_version_banner_is_never_the_reason_something_failed() {
        let banner = forge_core::version_line("forgectl", "0.1.0");

        let real = why_it_failed(
            format!(
                "{}\nRefusing to ensure-worktree: main has 1 uncommitted path(s).\n",
                banner
            )
            .as_bytes(),
            "",
        );
        assert_eq!(
            real,
            "Refusing to ensure-worktree: main has 1 uncommitted path(s)."
        );

        // With nothing but the banner on stderr, the fallback to stdout is
        // reachable at last — which is the whole point of having it: an older
        // forge named by `--forge` printed its reasons there.
        let older = why_it_failed(
            format!("{}\n", banner).as_bytes(),
            "auth: NOT ready — checks-not-green\n",
        );
        assert_eq!(older, "auth: NOT ready — checks-not-green");
    }

    /// End to end through the subprocess boundary: a forge that refuses on
    /// stderr behind its banner must be reported by what it said.
    #[test]
    fn a_refused_ensure_worktree_is_reported_by_its_reason() {
        let store = TempStore::new("ensure-worktree-refusal");
        let banner = forge_core::version_line("forgectl", "0.1.0");
        let forge = fake_forge(
            &store,
            "forge",
            &format!(
                "echo \"{}\" >&2\ncase \"$1\" in ensure-worktree) \
                 echo 'Refusing to ensure-worktree: main has 1 uncommitted path(s).' >&2; \
                 exit 6;; esac",
                banner
            ),
        );

        let err = ensure_worktree(forge.to_str().unwrap(), &store.path(), "auth")
            .expect_err("a refusing forge must not yield a worktree");
        assert!(
            err.contains("uncommitted path(s)"),
            "the operator needs the refusal, not the build id: {}",
            err
        );
        assert!(
            !err.contains("superfield.co"),
            "and must not be handed the banner instead: {}",
            err
        );
    }

    /// The merge happened, so it is still a merge — but a worktree that would
    /// not go away makes the next `ensure-worktree` for that id ambiguous, and
    /// discarding the forge's answer meant nobody ever heard about it.
    #[test]
    fn a_cleanup_that_failed_is_reported_without_unmaking_the_merge() {
        let store = TempStore::new("merge-cleanup-failed");
        let forge = fake_forge(
            &store,
            "forge",
            "case \"$1\" in \
               merge-feature) echo \"Merged auth (feature/auth) into main. Branch deleted.\";; \
               cleanup-worktrees) echo 'thaw failed' >&2; exit 1;; \
             esac",
        );

        let said = merge_feature(forge.to_str().unwrap(), &store.path(), "auth", true)
            .expect("a cleanup failure must not undo a merge that happened");
        assert!(said.contains("Merged auth"), "got: {}", said);

        // And the failure itself is a value, not just a line of output.
        let why = cleanup_worktrees(forge.to_str().unwrap(), &store.path())
            .expect_err("a non-zero cleanup is a failed cleanup");
        assert!(why.contains("thaw failed"), "got: {}", why);
    }

    /// The `--parallel` twin of the claim `run_work` already stops for. Two
    /// processes racing for the same features is exactly what this path is
    /// for, so dispatching agents on a claim that is not on disk is running
    /// the race the claim exists to close.
    #[test]
    fn a_batch_whose_claims_cannot_be_saved_dispatches_nobody() {
        let store = TempStore::new("batch-claim-unsaved");
        let db_path = unsaveable(&store);

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);
        db.add_feature(work_feature());

        let args = LoopArgs {
            worktree: false,
            ..loop_args("v", "test-flow")
        };
        let execs = ExecutionStore::at(&db_path);
        let report = run_batch(&mut db, &db_path, &args, &["auth".to_string()], TEST_CALLER, &execs);

        assert_eq!(
            report.outcome.exit_code(),
            SAVE_FAILED,
            "an unsaved claim must not read as a claim"
        );
        assert!(
            report.worked.is_empty(),
            "and no agent may have been dispatched under it"
        );
    }

    /// `workctl work` and `workctl flow auto` are two implementations of one
    /// loop, and they must not disagree about whether a vendor that would not
    /// start is a successful run. The feature-bound one — the path the harness
    /// actually drives — was the one saying yes.
    #[test]
    fn work_reports_a_vendor_that_will_not_start() {
        let store = TempStore::new("work-vendor-error");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        db.vendor_register(
            "broken",
            "/nonexistent-vendor-xyz",
            Vec::new(),
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
        db.add_feature(ready_to_work_feature());

        let outcome = run_work(
            &mut db,
            &db_path,
            WorkArgs {
                vendor: "broken".into(),
                flow: "test-flow".into(),
                feature: Some("auth".into()),
                sync: false,
                forge: "true".into(),
                worktree: false,
                allow_unsandboxed: true,
                max_steps: 1,
                timeout: 10,
                verbose: false,
                dry_run: false,
            },
            TEST_CALLER,
        );

        assert!(
            !outcome.succeeded(),
            "a run in which no agent ever ran is not a run that worked"
        );
        assert!(
            outcome.is_dirty(),
            "and the claim it did make still has to reach the disk"
        );
    }

    /// The fourth save the flow engine stopped discarding, and the only one
    /// with no test: a spin-check that judged the run stuck, halted it, and
    /// could not write the halt down. An unrecorded halt is picked straight
    /// back up by the next `flow auto`, which resumes an execution already
    /// judged stuck — the same event as the budget halt, one judge along.
    #[test]
    fn a_spin_check_halt_that_cannot_be_written_down_is_reported() {
        let store = TempStore::new("spin-check-halt-unsaved");
        let db_path = unsaveable(&store);

        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "fake", r#"{"novel": true}"#);
        echo_vendor(
            &mut db,
            "judge",
            r#"{"progressing": false, "reason": "going in circles"}"#,
        );

        let exec_id = db
            .flow_start_with_options(
                "test-flow",
                StartOptions {
                    spin_check: Some(SpinCheckConfig {
                        vendor_id: "judge".to_string(),
                        every_n_steps: 1,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        // One step in the transcript and the flow still running, which is the
        // only state a spin-check is consulted in.
        db.flow_advance(&exec_id, r#"{"novel": true}"#).unwrap();
        assert!(!db.flow_executions[&exec_id].state.done);

        let err =
            flow_engine::maybe_spin_check(&mut db, &db_path, &exec_id, &test_run_config("fake"))
                .expect_err("a halt nobody recorded must not read as a run still going");
        assert_eq!(err.exit_code(), SAVE_FAILED, "got: {}", err);
        assert!(
            err.to_string().contains("already judged stuck"),
            "the report must say what resuming would do: {}",
            err
        );
    }

    /// The loop's own status has to carry the round's. `run_batch` returned
    /// ids nobody read, so the only thing that could ever make `workctl loop`
    /// non-zero was a feature stalling `--max-stalls` times — and a run that
    /// stops before then, `--max-iterations 1` most obviously, reported
    /// success no matter how much of it failed.
    #[test]
    fn a_loop_whose_round_failed_does_not_report_success() {
        let store = TempStore::new("loop-round-failed");
        let db_path = store.path();

        let mut db = Database::new();
        register_test_flow(&mut db);
        db.vendor_register(
            "broken",
            "/nonexistent-vendor-xyz",
            Vec::new(),
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
        db.add_feature(ready_to_work_feature());

        let outcome = run_loop(
            &mut db,
            &db_path,
            LoopArgs {
                max_iterations: 1,
                ..loop_args("broken", "test-flow")
            },
            TEST_CALLER,
        );

        assert!(
            !outcome.succeeded(),
            "one iteration in which the agent never started is not a successful loop"
        );
    }

    /// `flow show`/`flow versions` obey the rule `vendor show` already does:
    /// an id the plan does not hold is not an answer.
    #[test]
    fn a_flow_inspection_of_an_unknown_id_is_refused() {
        let store = TempStore::new("flow-unknown-id");
        let db_path = store.path();
        let mut db = Database::new();

        for command in [
            FlowCommands::Show { id: "nope".into() },
            FlowCommands::Versions { id: "nope".into() },
        ] {
            let outcome = execute_flow(&mut db, &db_path, command);
            assert_eq!(
                outcome.exit_code(),
                REFUSED,
                "a typo must read as a typo, as it does for `vendor show`"
            );
        }
    }
