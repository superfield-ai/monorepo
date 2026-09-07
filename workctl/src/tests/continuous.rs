    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    /// A throwaway plan store, bootstrapped with a trivial one-step flow and
    /// an `echo` vendor — everything `run_continuous`'s upfront vendor/flow
    /// checks need, with zero features until a test adds one.
    fn bootstrapped_store(name: &str) -> (TempStore, std::path::PathBuf) {
        let store = TempStore::new(name);
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);
        db.save(&db_path).unwrap();
        (store, db_path)
    }

    fn base_continuous_config(vendor: &str) -> ContinuousConfig {
        ContinuousConfig {
            vendor: vendor.to_string(),
            flow: "test-flow".to_string(),
            // A real, universally-present no-op binary: `true --version`
            // exits 0 (GNU coreutils prints a version banner; POSIX `true`
            // just exits 0 either way), and `true <anything else>` ignores
            // every argument and exits 0 too — a harmless stand-in for
            // `sync-all`/`ensure-worktree`, exactly like `loop_args`'s own
            // `forge: "true".into()` above.
            forge: "true".to_string(),
            merge: false,
            worktree: false,
            allow_unsandboxed: true,
            max_steps: 5,
            timeout: 10,
            verbose: false,
            max_stalls: 2,
            idle_timeout: Duration::from_millis(200),
            work_timeout: Duration::from_secs(10),
            limit: None,
            max_idle: None,
            backoff: BackoffPolicy {
                initial_secs: 1,
                cap_secs: 4,
                max_attempts: 5,
            },
            granted_gate: false,
            stall_timeout: Duration::from_secs(300),
            cooldown: Duration::from_secs(60),
        }
    }

    /// Poll `cond` until it's true or `deadline` passes, failing the test
    /// rather than hanging the suite forever if the loop under test never
    /// produces the event being waited for.
    fn wait_until(deadline: Duration, mut cond: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !cond() {
            if start.elapsed() > deadline {
                panic!("condition was not observed within {:?}", deadline);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    // --- The backoff schedule itself, with no sleeping at all ---

    /// Criterion 4 of `workctl-continuous-loop`, checked directly against the
    /// numbers the plan names: 5s, 10s, 20s, 40s, 80s, then a 6th failure is
    /// past the retry budget. The behavioural tests below use much smaller
    /// injected values — this is the one place the literal defaults are
    /// checked, and it costs no wall-clock time to do it.
    #[test]
    fn default_backoff_schedule_matches_the_plan() {
        let backoff = BackoffPolicy::default();
        let schedule: Vec<u64> = (1..=5).map(|n| backoff.delay_for(n).as_secs()).collect();
        assert_eq!(schedule, vec![5, 10, 20, 40, 80]);
        assert_eq!(backoff.max_attempts, 5);
        // The cap holds past the named schedule too.
        assert_eq!(backoff.delay_for(6).as_secs(), 80);
        assert_eq!(backoff.delay_for(10).as_secs(), 80);
    }

    // --- `$FORGECTL_CAPS` parsing, as a pure function ---

    #[test]
    fn forgectl_caps_grants_gate_reads_the_same_grammar_forgectl_does() {
        assert!(!forgectl_caps_grants_gate(None), "unset is the default grant: no gate");
        assert!(!forgectl_caps_grants_gate(Some("")));
        assert!(!forgectl_caps_grants_gate(Some("spec,plan")));
        assert!(forgectl_caps_grants_gate(Some("gate")));
        assert!(forgectl_caps_grants_gate(Some("spec, gate")));
        assert!(forgectl_caps_grants_gate(Some("ALL")));
        assert!(forgectl_caps_grants_gate(Some("spec,plan,replan,gate")));
    }

    // --- Test plan item 1: idle, then work appears, with no restart ---

    #[test]
    fn adding_ready_work_while_idle_is_picked_up_without_restarting() {
        let (_store, db_path) = bootstrapped_store("continuous-idle-then-work");
        let mut initial = Database::load(&db_path).unwrap();

        let shutdown = AtomicBool::new(false);
        let events: Mutex<Vec<ContinuousEvent>> = Mutex::new(Vec::new());
        let cfg = base_continuous_config("v");

        std::thread::scope(|scope| {
            let shutdown_ref = &shutdown;
            let events_ref = &events;
            let db_path_ref = &db_path;
            let handle = scope.spawn(move || {
                run_continuous(&mut initial, db_path_ref, cfg, TEST_CALLER, shutdown_ref, |e| {
                    events_ref.lock().unwrap().push(e.clone());
                })
            });

            wait_until(Duration::from_secs(5), || {
                events_ref
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, ContinuousEvent::NoReadyWork))
            });

            // Simulate a second process (or an operator) adding ready work —
            // a fresh load/save of the same store, never touching `initial`.
            let mut fresh = Database::load(db_path_ref).unwrap();
            fresh.add_feature(ready_to_work_feature());
            fresh.save(db_path_ref).unwrap();

            wait_until(Duration::from_secs(5), || {
                events_ref.lock().unwrap().iter().any(
                    |e| matches!(e, ContinuousEvent::Dispatching { id } if id == "auth"),
                )
            });

            shutdown_ref.store(true, Ordering::SeqCst);
            let _ = handle.join().expect("run_continuous must not panic");
        });

        let events = events.into_inner().unwrap();
        assert!(
            events.iter().any(|e| matches!(e, ContinuousEvent::ShuttingDown)),
            "a set shutdown flag must produce a clean stop, not a hang: {:?}",
            events
        );
    }

    // --- Test plan item 2: transient failure, capped backoff, recovery ---

    /// A fake forge whose `sync-all` answers `fail_first` times with a
    /// non-zero exit and succeeds after that; `--version` and everything
    /// else always succeeds. The counter lives in a file since each
    /// invocation is a fresh process.
    ///
    /// Keyed on `sync-all` rather than `--version` deliberately:
    /// `probe_forge_binary` (what `--version` feeds) only checks that the
    /// binary could be *spawned*, never its exit status — a `--version`
    /// that starts and exits non-zero is not the failure that check exists
    /// to catch (see its own doc comment in `forge_binary.rs`), so it would
    /// never actually classify anything as transient here. `forge_sync`
    /// checks `sync-all`'s real exit status, which `dispatch_one_unit` maps
    /// straight to `DispatchOutcome::Transient` — the real, reachable path
    /// this test means to exercise.
    fn flaky_forge(store: &TempStore, fail_first: u32) -> std::path::PathBuf {
        let counter = store.dir().join("sync-all-calls");
        std::fs::write(&counter, "0").unwrap();
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"sync-all\" ]; then\n\
             n=$(cat {counter})\n\
             n=$((n + 1))\n\
             echo \"$n\" > {counter}\n\
             if [ \"$n\" -le {fail_first} ]; then echo 'sync-all: transient failure' >&2; exit 1; fi\n\
             exit 0\n\
             fi\n\
             exit 0\n",
            counter = counter.display(),
            fail_first = fail_first,
        );
        let path = store.dir().join("flaky-forge");
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Wait until it will actually run — the same `ETXTBSY` dance
        // `fake_forge` in `outcomes.rs` uses, for the same reason.
        for _ in 0..200 {
            match std::process::Command::new(&path).arg("--version").output() {
                Ok(_) => return path,
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("the flaky forge must be runnable: {}", e),
            }
        }
        panic!("the flaky forge at {} never became runnable", path.display());
    }

    #[test]
    fn a_transient_forge_failure_backs_off_and_then_succeeds() {
        let store = TempStore::new("continuous-transient-backoff");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();

        // The first two `sync-all` calls fail; the third succeeds.
        let forge = flaky_forge(&store, 2);
        let mut db = Database::load(&db_path).unwrap();

        let shutdown = AtomicBool::new(false);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let mut cfg = base_continuous_config("v");
        cfg.forge = forge.to_str().unwrap().to_string();
        cfg.idle_timeout = Duration::from_millis(200);
        cfg.backoff = BackoffPolicy {
            initial_secs: 1,
            cap_secs: 4,
            max_attempts: 5,
        };
        // Three dispatch attempts: two transient failures, then success.
        cfg.limit = Some(3);
        // Belt and braces against this test hanging the suite if an
        // assumption above turns out wrong: once the single feature
        // recovers it will keep being reselected forever with nothing left
        // to change its state, so `--limit` alone should already stop this,
        // but an idle bound costs nothing and fails fast instead of hanging
        // if it doesn't.
        cfg.max_idle = Some(20);

        let outcome = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| {
            events.push(e.clone());
        });

        let transient_attempts: Vec<u32> = events
            .iter()
            .filter_map(|e| match e {
                ContinuousEvent::TransientFailure { attempt, .. } => Some(*attempt),
                _ => None,
            })
            .collect();
        assert_eq!(
            transient_attempts,
            vec![1, 2],
            "exactly two transient failures, in order, before recovery: {:?}",
            events
        );
        let retry_delays: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                ContinuousEvent::RetryScheduled { delay_secs, .. } => Some(*delay_secs),
                _ => None,
            })
            .collect();
        assert_eq!(
            retry_delays,
            vec![1, 2],
            "capped exponential backoff: 1s then 2s at these injected settings: {:?}",
            events
        );
        assert!(
            !events.iter().any(|e| matches!(e, ContinuousEvent::NeedsOperator { .. })),
            "recovering within the retry budget must never reach needs-operator: {:?}",
            events
        );
        let dispatches = events
            .iter()
            .filter(|e| matches!(e, ContinuousEvent::Dispatching { .. }))
            .count();
        assert_eq!(dispatches, 3, "--limit 3 must mean exactly three dispatch attempts");
        assert!(
            events.iter().any(|e| matches!(e, ContinuousEvent::LimitReached { limit: 3 })),
            "{:?}",
            events
        );
        assert!(outcome.succeeded(), "a run that recovered has nothing to report as trouble");
    }

    // --- Test plan item 3: permanent refusal beside healthy work ---

    #[test]
    fn a_permanent_refusal_is_isolated_and_healthy_work_still_runs() {
        let store = TempStore::new("continuous-permanent-refusal");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);

        // Merge-ready from the start (mirrors
        // `the_loop_stops_retrying_a_feature_the_forge_refused` in
        // outcomes.rs), so `dispatch_one_unit` goes straight to a merge
        // attempt with no agent round in between.
        db.add_feature(Feature {
            id: "ready".to_string(),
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
            // `parallel_safe: true` and a distinct touchpoint from
            // "healthy"'s below: `select_batch`'s speculative slots require
            // both (`parallel_safe`, and no shared touchpoint with an
            // already-accepted pick) — `work_feature()`'s defaults
            // (`parallel_safe: false`) would otherwise make "ready"
            // unreachable once "healthy" is `select_next`'s primary pick,
            // for reasons that have nothing to do with what this test means
            // to exercise: `pick_candidate`'s own fallback to `select_batch`
            // once the primary is excluded by *this run's* bookkeeping.
            parallel_safe: true,
            expected_touchpoints: vec!["src/ready.rs".into()],
            ..work_feature()
        });
        let mut healthy = ready_to_work_feature();
        healthy.id = "healthy".to_string();
        healthy.branch_name = "feature/healthy".to_string();
        healthy.parallel_safe = true;
        healthy.expected_touchpoints = vec!["src/healthy.rs".into()];
        db.add_feature(healthy);
        db.save(&db_path).unwrap();

        let shutdown = AtomicBool::new(false);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let mut cfg = base_continuous_config("v");
        cfg.merge = true;
        // The operator has not granted `gate` — the exact condition
        // criterion 9 exists to make workctl refuse rather than paper over.
        cfg.granted_gate = false;
        // One no-progress attempt is enough to exclude "healthy" from
        // reselection — with two equally-eligible features and no group to
        // rank them by, `select_next` may keep favoring the same one for
        // several cycles running, so `--limit` alone (bounding *attempts*,
        // not *distinct features reached*) is not a reliable way to
        // guarantee both get a turn within a small budget. `--max-idle`
        // is: once both are resolved (one merged-or-refused, one
        // needs-operator), the loop goes idle and this stops on its own
        // regardless of the order they were picked in.
        cfg.max_stalls = 1;
        cfg.idle_timeout = Duration::from_millis(50);
        cfg.max_idle = Some(5);

        let outcome = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| {
            events.push(e.clone());
        });

        let needs_operator: Vec<&String> = events
            .iter()
            .filter_map(|e| match e {
                ContinuousEvent::NeedsOperator { id, .. } if id == "ready" => Some(id),
                _ => None,
            })
            .collect();
        assert_eq!(
            needs_operator.len(),
            1,
            "the ungranted merge must be reported exactly once: {:?}",
            events
        );
        let reason = events
            .iter()
            .find_map(|e| match e {
                ContinuousEvent::NeedsOperator { id, reason } if id == "ready" => Some(reason),
                _ => None,
            })
            .unwrap();
        assert!(
            reason.contains("FORGECTL_CAPS"),
            "the reason must name the fix: {}",
            reason
        );
        assert!(
            events.iter().any(
                |e| matches!(e, ContinuousEvent::Dispatching { id } if id == "healthy"),
            ),
            "one feature refusing permanently must not stop the other from being tried: {:?}",
            events
        );
        assert!(
            !outcome.succeeded(),
            "a run that leaves a feature needing an operator is not a clean run"
        );
    }

    // --- Test plan items 4 and 6: a per-unit timeout stalls one feature,
    // and the supervisor moves on to (and completes) the other. ---

    /// A fake forge whose `merge-feature <id>` sleeps well past the per-unit
    /// timeout when `id == hang_for_id`, and answers immediately (as a real
    /// merge would) for anything else. Keyed on the feature id — the second
    /// merge-feature argument — rather than on which vendor is configured,
    /// since `run_continuous` takes one `--vendor` for the whole run and a
    /// per-feature hang has to come from somewhere that *does* see the id.
    fn forge_that_hangs_merging_one_feature(store: &TempStore, hang_for_id: &str) -> std::path::PathBuf {
        let script = format!(
            "#!/bin/sh\n\
             case \"$1\" in\n\
             --version) exit 0 ;;\n\
             merge-feature)\n\
             if [ \"$2\" = \"{hang}\" ]; then sleep 5; fi\n\
             echo \"Merged $2 (feature/$2) into main. Branch deleted.\"\n\
             exit 0 ;;\n\
             esac\n\
             exit 0\n",
            hang = hang_for_id,
        );
        let path = store.dir().join("hanging-merge-forge");
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for _ in 0..200 {
            match std::process::Command::new(&path).arg("--version").output() {
                Ok(_) => return path,
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("the hanging-merge forge must be runnable: {}", e),
            }
        }
        panic!("the hanging-merge forge at {} never became runnable", path.display());
    }

    /// One feature merge-ready from the start (so its dispatch goes straight
    /// to a merge attempt, with no agent round to add timing noise) and one
    /// ordinary feature that needs a full — but fast — agent round. The
    /// forge hangs merging only the first, well past the configured
    /// per-unit timeout; the second is unaffected and reaches
    /// `Dispatching` regardless of which order the loop picks them in.
    #[test]
    fn a_stalled_unit_times_out_without_blocking_healthy_work() {
        let store = TempStore::new("continuous-stall-and-healthy");
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"novel": true}"#);
        db.add_feature(Feature {
            id: "stuck".to_string(),
            branch_name: "feature/stuck".to_string(),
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
            // See the matching comment in
            // `a_permanent_refusal_is_isolated_and_healthy_work_still_runs`:
            // both `parallel_safe` and a distinct touchpoint from
            // "healthy"'s are what let `pick_candidate`'s `select_batch`
            // fallback ever reach the other feature, once one of the two
            // is excluded by this run's own bookkeeping.
            parallel_safe: true,
            expected_touchpoints: vec!["src/stuck.rs".into()],
            ..work_feature()
        });
        let mut healthy = ready_to_work_feature();
        healthy.id = "healthy".to_string();
        healthy.branch_name = "feature/healthy".to_string();
        healthy.parallel_safe = true;
        healthy.expected_touchpoints = vec!["src/healthy.rs".into()];
        db.add_feature(healthy);
        db.save(&db_path).unwrap();

        let shutdown = AtomicBool::new(false);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let mut cfg = base_continuous_config("v");
        cfg.merge = true;
        cfg.granted_gate = true; // this test is about timeouts, not capability grants
        cfg.forge = forge_that_hangs_merging_one_feature(&store, "stuck")
            .to_str()
            .unwrap()
            .to_string();
        cfg.work_timeout = Duration::from_secs(1);
        // One timeout is enough to exclude "stuck" from reselection (see
        // `record_no_progress`, which a per-unit timeout feeds exactly like
        // a no-progress agent round) — without this, `pick_candidate` would
        // keep re-offering whichever of the two `select_next` ranks first,
        // and the other would never be reached within any small `--limit`.
        cfg.max_stalls = 1;
        cfg.idle_timeout = Duration::from_millis(50);
        cfg.max_idle = Some(5);

        let started = std::time::Instant::now();
        let _ = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| {
            events.push(e.clone());
        });
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "a stalled unit must not block the loop for anywhere near the forge's 5s hang: {:?}",
            started.elapsed()
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                ContinuousEvent::Stalled { id, timeout_secs: 1 } if id == "stuck"
            )),
            "the per-unit timeout must fire on the hung feature and be reported: {:?}",
            events
        );
        assert!(
            events.iter().any(
                |e| matches!(e, ContinuousEvent::Dispatching { id } if id == "healthy"),
            ),
            "the healthy feature must still be dispatched in the same run: {:?}",
            events
        );
    }

    // --- Test plan item 7: no fixed lifetime ---

    /// Criterion 8: with no errors, `workctl run` must not kill a healthy
    /// process after a fixed lifetime the way the retired `forge-supervisor`
    /// design's `tick_timeout_secs` would have. There is no equivalent
    /// concept left to configure in the new design — nothing here bounds
    /// how long the loop may run — so what this proves is exactly that
    /// absence: left with no `--limit`/`--max-idle` and no shutdown signal,
    /// the loop keeps cycling (idle, since nothing is ever selectable) well
    /// past what a short "old-style" lifetime would have allowed, until the
    /// shutdown flag is finally set.
    #[test]
    fn the_loop_outlives_a_short_fixed_lifetime_with_no_errors() {
        let (_store, db_path) = bootstrapped_store("continuous-no-fixed-lifetime");
        let mut db = Database::load(&db_path).unwrap();

        let shutdown = AtomicBool::new(false);
        let events: Mutex<Vec<ContinuousEvent>> = Mutex::new(Vec::new());
        let mut cfg = base_continuous_config("v");
        cfg.idle_timeout = Duration::from_millis(30);

        // What an "old-style" fixed lifetime this short would have killed
        // the process at — the retired design's `tick_timeout_secs`, here
        // stood in for by a wall-clock bound this test runs well past.
        let old_style_fixed_lifetime = Duration::from_millis(300);

        std::thread::scope(|scope| {
            let shutdown_ref = &shutdown;
            let events_ref = &events;
            let handle = scope.spawn(move || {
                run_continuous(&mut db, &db_path, cfg, TEST_CALLER, shutdown_ref, |e| {
                    events_ref.lock().unwrap().push(e.clone());
                })
            });

            std::thread::sleep(old_style_fixed_lifetime * 2);
            assert!(
                !handle.is_finished(),
                "the loop must still be running well past a short fixed-lifetime bound, \
                 with nothing having gone wrong"
            );
            let cycles_so_far = events_ref.lock().unwrap().len();
            assert!(
                cycles_so_far > 5,
                "and it must have kept actually cycling (idle, since nothing is ever \
                 selectable), not merely not-yet-exited: {} events",
                cycles_so_far
            );

            shutdown_ref.store(true, Ordering::SeqCst);
            let outcome = handle.join().expect("run_continuous must not panic");
            assert!(outcome.succeeded(), "a clean, requested shutdown is not trouble");
        });
    }

    // --- SIGTERM plumbing (the real handler is exercised by
    // `workctl/tests/continuous_run.rs`, a subprocess-level test — see its
    // module doc for why a raw process-wide signal handler is never
    // installed from inside this shared test binary) ---

    #[test]
    fn an_already_set_shutdown_flag_stops_before_dispatching_anything() {
        let (_store, db_path) = bootstrapped_store("continuous-preset-shutdown");
        let mut db = Database::load(&db_path).unwrap();
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();
        let mut db = Database::load(&db_path).unwrap();

        let shutdown = AtomicBool::new(true);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let cfg = base_continuous_config("v");

        let outcome = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| {
            events.push(e.clone());
        });

        assert_eq!(
            events,
            vec![ContinuousEvent::ShuttingDown],
            "a shutdown flag set before the first cycle must stop immediately, dispatching nothing"
        );
        assert!(outcome.succeeded());
        assert!(
            db.features["auth"].claimed_by.is_none(),
            "nothing may have been claimed"
        );
    }
