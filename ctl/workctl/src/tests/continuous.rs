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
            override_checklist: Vec::new(),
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
            stall_timeout: Duration::from_secs(300),
            cooldown: Duration::from_secs(60),
            park_probe: Duration::from_secs(3_600),
            workers: 1,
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
        // Root cause of the flake (`continuous.rs`, `run_with_timeout` at the
        // `Dispatching` call): `work_timeout` is a wall-clock bound on one
        // whole dispatch (claim, worktree, `sync-all` forge process). On a
        // host loaded by concurrent CI runs one dispatch can exceed the
        // default 10 s, so the loop emitted `Stalled` and parked the feature
        // `Busy` with a 1 s retry, and the second transient failure never
        // happened within `limit`. That is correct product behaviour for a
        // real stall, so this test must not trigger it: the bound here only
        // guards against a hang. The behaviour under test (two transient
        // failures in order, 1 s then 2 s backoff, then success) is asserted
        // by event content below, not by elapsed time.
        cfg.work_timeout = Duration::from_secs(900);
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
            ci_interrupted: false,
            ci_infrastructure_class: None,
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
        // `base_continuous_config`'s stub forge (`true`) exits 0 without
        // ever printing a "Merged ..." line, so `merge_feature`'s own
        // two-check contract refuses this the same way a real `forgectl`
        // refused by flowd would: exit-status success is not enough on its
        // own (`flowd-gate-authority` — merge authority now lives entirely
        // in flowd's policy, and workctl has no local grant left to check).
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
            reason.contains("without reporting a merge"),
            "the reason must come from merge_feature's own two-check contract, not a local \
             capability pre-check that no longer exists: {}",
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

    /// The file whose appearance ends the hanging merge. The test creates it
    /// only after `run_continuous` has returned, so a loop that returned at
    /// all did so while the stuck merge was still running.
    fn hang_release_path(store: &TempStore) -> std::path::PathBuf {
        store.dir().join("release-hanging-merge")
    }

    /// A fake forge whose `merge-feature <id>` blocks until the release file
    /// appears (capped at 120 s so a broken test leaves no orphan) when
    /// `id == hang_for_id`, and answers immediately (as a real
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
             if [ \"$2\" = \"{hang}\" ]; then\n\
             i=0\n\
             while [ ! -e \"{release}\" ] && [ $i -lt 1200 ]; do sleep 0.1; i=$((i+1)); done\n\
             fi\n\
             echo \"Merged $2 (feature/$2) into main. Branch deleted.\"\n\
             exit 0 ;;\n\
             esac\n\
             exit 0\n",
            hang = hang_for_id,
            release = hang_release_path(store).display(),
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
            ci_interrupted: false,
            ci_infrastructure_class: None,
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
        cfg.forge = forge_that_hangs_merging_one_feature(&store, "stuck")
            .to_str()
            .unwrap()
            .to_string();
        cfg.work_timeout = Duration::from_secs(1);
        // A timeout must exclude the first dispatch while its thread is
        // still alive, even before the no-progress budget is exhausted.
        cfg.max_stalls = 2;
        cfg.idle_timeout = Duration::from_millis(50);
        cfg.max_idle = Some(5);

        let release = hang_release_path(&store);
        let started = std::time::Instant::now();
        let _ = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| {
            events.push(e.clone());
        });
        let elapsed = started.elapsed();
        // Event that ends the hang: the release file. It does not exist yet,
        // so the stuck merge is still blocked; a loop that joined the stuck
        // worker would only have returned once the forge's 120 s cap ran out.
        assert!(
            !release.exists(),
            "the release file must not exist before the loop returns"
        );
        std::fs::write(&release, b"").unwrap();
        // Not blocking on the stalled unit is the property, so a bound
        // stays: 60 s is generous for a loaded 16-cpu host running a 1 s
        // unit timeout plus a few idle polls, and still half the 120 s a
        // loop waiting on the stuck merge would take.
        assert!(
            elapsed < Duration::from_secs(60),
            "a stalled unit must not block the loop until the stuck merge's 120s cap: {:?}",
            elapsed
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
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ContinuousEvent::Dispatching { id } if id == "stuck"))
                .count(),
            1,
            "a timed-out worker must not be dispatched again while it is still running: {:?}",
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

    // --- `workctl-run-skips-parked-top-pick`: a parked first pick that is not
    // yet due must not idle the loop while another feature is ready. ---

    /// A second ready feature with no declared touchpoints. `select_batch`
    /// never offers such a feature beside another pick, so it is only
    /// reachable through the full pick order.
    fn second_ready_feature() -> Feature {
        Feature {
            id: "billing".to_string(),
            branch_name: "feature/billing".to_string(),
            expected_touchpoints: Vec::new(),
            ..ready_to_work_feature()
        }
    }

    /// Park `auth` as a policy denial at `now`, with its probe a full hour out.
    fn park_auth_for_policy(db_path: &std::path::Path, feature: &Feature, now: u64) {
        let fp = refusal_fingerprint(Some(feature), ParkReason::PolicyDenied, "exit 3: denied");
        ParkingStore::at(db_path)
            .park(
                "auth",
                Some("exec-1".to_string()),
                ParkReason::PolicyDenied,
                fp,
                now,
                ParkReason::PolicyDenied.default_policy(1, 3_600),
                Some("exit 3: denied".to_string()),
            )
            .unwrap();
    }

    #[test]
    fn a_parked_first_pick_not_yet_due_yields_the_next_ready_feature() {
        let (_store, db_path) = bootstrapped_store("parking-skip-top-pick");
        let mut db = Database::load(&db_path).unwrap();
        db.add_feature(ready_to_work_feature());
        db.add_feature(second_ready_feature());
        db.save(&db_path).unwrap();
        let db = Database::load(&db_path).unwrap();
        let now = now_secs();
        park_auth_for_policy(&db_path, &db.features["auth"], now);
        let parking = ParkingStore::at(&db_path);

        assert_eq!(
            db.select_next(Some(TEST_CALLER), now).as_deref(),
            Some("auth"),
            "the parked feature must be the plan's first pick for this test to mean anything"
        );
        assert_eq!(
            pick_candidate(&db, TEST_CALLER, now, &HashMap::new(), &HashMap::new(), &ExecutionStore::at(&db_path), &parking),
            Some("billing".to_string()),
            "a parked, not-yet-due first pick must not hide the ready feature behind it"
        );
    }

    #[test]
    fn a_parked_first_pick_is_still_probed_when_due_and_not_starved() {
        let (_store, db_path) = bootstrapped_store("parking-skip-probe-due");
        let mut db = Database::load(&db_path).unwrap();
        db.add_feature(ready_to_work_feature());
        db.add_feature(second_ready_feature());
        db.save(&db_path).unwrap();
        let db = Database::load(&db_path).unwrap();
        let parked_at = now_secs();
        park_auth_for_policy(&db_path, &db.features["auth"], parked_at);
        let parking = ParkingStore::at(&db_path);
        let execs = ExecutionStore::at(&db_path);

        let due = parked_at + 3_600;
        assert_eq!(
            pick_candidate(&db, TEST_CALLER, due, &HashMap::new(), &HashMap::new(), &execs, &parking),
            Some("auth".to_string()),
            "once its probe is due the parked feature is picked first again"
        );
    }

    #[test]
    fn run_dispatches_the_next_ready_feature_in_the_same_cycle_as_a_parked_first_pick() {
        let (_store, db_path) = bootstrapped_store("parking-skip-same-cycle");
        let mut db = Database::load(&db_path).unwrap();
        db.add_feature(ready_to_work_feature());
        db.add_feature(second_ready_feature());
        db.save(&db_path).unwrap();
        let db_now = Database::load(&db_path).unwrap();
        park_auth_for_policy(&db_path, &db_now.features["auth"], now_secs());

        let shutdown = AtomicBool::new(false);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let mut cfg = base_continuous_config("v");
        cfg.limit = Some(1);
        cfg.max_idle = Some(2);
        let _ = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| events.push(e.clone()));

        assert!(
            events.iter().any(|e| matches!(e, ContinuousEvent::Dispatching { id } if id == "billing")),
            "the ready feature must dispatch in the first cycle: {:?}",
            events
        );
        assert!(
            !events.iter().any(|e| matches!(e, ContinuousEvent::Dispatching { id } if id == "auth")),
            "the parked feature is not due and must not dispatch: {:?}",
            events
        );
    }

    // --- `workctl-parking`: durable parked records on the refusal paths ---

    #[test]
    fn classify_refusal_maps_each_refusal_shape_to_its_typed_reason() {
        let cases = [
            ("exit 3: flowd denied gate for this agent", ParkReason::PolicyDenied),
            ("merge-feature refused: capability gate not granted", ParkReason::PolicyDenied),
            ("auth is no longer in the plan", ParkReason::InvalidSpec),
            ("vendor returned 429 rate limit", ParkReason::VendorExhausted),
            ("forge binary forgectl is not runnable: No such file", ParkReason::Busy),
            ("taken by another caller's live claim", ParkReason::Busy),
            ("true exited 0 without reporting a merge of ready", ParkReason::Unknown),
            // A commit list quoting a short sha with `429` in it is not an
            // HTTP status: seen on 2026-10-19 as a merge refusal parked
            // `vendor-exhausted` while every vendor was healthy.
            (REBASE_REFUSAL, ParkReason::Unknown),
        ];
        for (text, want) in cases {
            assert_eq!(classify_refusal(text), want, "{text}");
        }
    }

    /// The permanent-refusal path (a merge the forge would not report) now
    /// leaves a parked record behind with every field the criterion names,
    /// and says so exactly once per refusal.
    #[test]
    fn a_permanent_refusal_parks_a_durable_record_with_evidence_and_fingerprint() {
        let (store, db_path) = bootstrapped_store("parking-permanent");
        let mut db = Database::load(&db_path).unwrap();
        db.add_feature(Feature {
            id: "ready".to_string(),
            dependencies: Vec::new(),
            draft: false,
            mergeable: true,
            branch_behind: false,
            branch_sha: Some("a".repeat(40)),
            ci_checks_green: true,
            ci_interrupted: false,
            ci_infrastructure_class: None,
            ci_tests_collected: 1,
            ci_tests_executed: 1,
            ci_head_sha: Some("a".repeat(40)),
            review_verdict: forge_core::GateVerdict::Pass,
            review_head_sha: Some("a".repeat(40)),
            ..work_feature()
        });
        db.save(&db_path).unwrap();
        let _keep = &store;

        let shutdown = AtomicBool::new(false);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let mut cfg = base_continuous_config("v");
        cfg.merge = true;
        cfg.idle_timeout = Duration::from_millis(50);
        cfg.max_idle = Some(3);
        let before = now_secs();
        let _ = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| events.push(e.clone()));

        let parked: Vec<&ContinuousEvent> = events
            .iter()
            .filter(|e| matches!(e, ContinuousEvent::Parked { id, .. } if id == "ready"))
            .collect();
        assert_eq!(parked.len(), 1, "parked exactly once, then left alone: {:?}", events);
        let dispatches = events
            .iter()
            .filter(|e| matches!(e, ContinuousEvent::Dispatching { id } if id == "ready"))
            .count();
        assert_eq!(dispatches, 1, "an unchanged refusal is never re-dispatched in a loop: {:?}", events);

        let record = ParkingStore::at(&db_path).get("ready").unwrap().expect("durable record");
        assert_eq!(record.feature_id, "ready");
        assert_eq!(record.reason, ParkReason::Unknown);
        assert!(record.last_attempt_at >= before);
        assert_eq!(record.attempts, 1);
        assert_eq!(record.retry_policy, RetryPolicy::AwaitInputsOrOperator { probe_secs: 3_600 });
        let evidence = record.evidence.as_deref().expect("evidence link");
        assert!(evidence.contains("without reporting a merge"), "{evidence}");
        let fresh = Database::load(&db_path).unwrap();
        assert_eq!(
            record.fingerprint,
            refusal_fingerprint(fresh.features.get("ready"), ParkReason::Unknown, evidence),
            "the fingerprint is recomputable from the current inputs"
        );
        match parked[0] {
            ContinuousEvent::Parked { reason, fingerprint, retry_after_secs, .. } => {
                assert_eq!(*reason, ParkReason::Unknown);
                assert_eq!(*fingerprint, record.fingerprint);
                assert!(*retry_after_secs > 0 && *retry_after_secs <= 3_600);
            }
            other => panic!("{other:?}"),
        }
    }

    /// A `Spin` record with an unchanged fingerprint keeps the feature out of
    /// selection across a fresh process; a spec revision (changed inputs)
    /// resumes it at once, and the loop says why.
    #[test]
    fn a_parked_spin_waits_for_changed_inputs_and_resumes_when_the_spec_changes() {
        let (_store, db_path) = bootstrapped_store("parking-spin");
        let mut db = Database::load(&db_path).unwrap();
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();
        let feature = db.features["auth"].clone();
        let parking = ParkingStore::at(&db_path);
        let fp = refusal_fingerprint(Some(&feature), ParkReason::Spin, "no progress");
        parking
            .park(
                "auth",
                None,
                ParkReason::Spin,
                fp,
                now_secs(),
                ParkReason::Spin.default_policy(1, 3_600),
                Some("no progress".to_string()),
            )
            .unwrap();

        // Fresh process, unchanged inputs: idle, never dispatched.
        let shutdown = AtomicBool::new(false);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let mut cfg = base_continuous_config("v");
        cfg.idle_timeout = Duration::from_millis(20);
        cfg.max_idle = Some(3);
        let _ = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| events.push(e.clone()));
        assert!(
            !events.iter().any(|e| matches!(e, ContinuousEvent::Dispatching { .. })),
            "an unchanged fingerprint must not be retried: {:?}",
            events
        );
        assert!(events.iter().any(|e| matches!(e, ContinuousEvent::NoReadyWork)));

        // An operator revises the spec: the inputs changed, so it resumes.
        let mut db = Database::load(&db_path).unwrap();
        db.get_feature_mut("auth").unwrap().problem = "revised problem statement".to_string();
        db.save(&db_path).unwrap();
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let mut cfg = base_continuous_config("v");
        cfg.idle_timeout = Duration::from_millis(20);
        cfg.limit = Some(1);
        cfg.max_idle = Some(3);
        let _ = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| events.push(e.clone()));
        assert!(
            events.iter().any(|e| matches!(
                e,
                ContinuousEvent::Resumed { id, trigger: ResumeTrigger::InputsChanged } if id == "auth"
            )),
            "{:?}",
            events
        );
        assert!(events.iter().any(|e| matches!(e, ContinuousEvent::Dispatching { id } if id == "auth")));
        // One no-progress round is under `max_stalls` (2), so nothing re-parks
        // it: the old record is simply no longer a match for the new inputs.
        let record = parking.get("auth").unwrap().expect("not yet re-parked");
        assert_eq!(record.attempts, 1);
        assert!(
            parking_trigger(&Database::load(&db_path).unwrap(), &parking, "auth", now_secs())
                .unwrap()
                .1
                .is_some(),
            "and it stays admitted while the inputs differ"
        );
    }

    /// `PolicyDenied` and `InvalidSpec` with unchanged inputs are still
    /// probed once their bounded interval passes — the cover for a revision
    /// this harness could not observe.
    #[test]
    fn a_parked_policy_denial_is_probed_once_its_interval_elapses() {
        let (_store, db_path) = bootstrapped_store("parking-probe");
        let mut db = Database::load(&db_path).unwrap();
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();
        let parking = ParkingStore::at(&db_path);
        let feature = db.features["auth"].clone();
        for (reason, detail) in [
            (ParkReason::PolicyDenied, "exit 3: denied"),
            (ParkReason::InvalidSpec, "spec is invalid"),
        ] {
            let fp = refusal_fingerprint(Some(&feature), reason, detail);
            let record = parking
                .park(
                    "auth",
                    Some("exec-9".to_string()),
                    reason,
                    fp.clone(),
                    now_secs() - 10,
                    reason.default_policy(1, 5),
                    Some(detail.to_string()),
                )
                .unwrap();
            assert_eq!(record.exec_id.as_deref(), Some("exec-9"));
            assert_eq!(record.resume_trigger(now_secs() - 8, &fp), None, "{reason:?} parked at first");
            assert_eq!(
                parking_trigger(&db, &parking, "auth", now_secs()).unwrap().1,
                Some(ResumeTrigger::ProbeDue),
                "{reason:?} probed after its interval"
            );
        }

        let shutdown = AtomicBool::new(false);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let mut cfg = base_continuous_config("v");
        cfg.limit = Some(1);
        cfg.max_idle = Some(2);
        let _ = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| events.push(e.clone()));
        assert!(
            events.iter().any(|e| matches!(
                e,
                ContinuousEvent::Resumed { id, trigger: ResumeTrigger::ProbeDue } if id == "auth"
            )),
            "{:?}",
            events
        );
    }

    /// `Busy` is a jittered, bounded backoff that grows while the same
    /// fingerprint keeps being parked, and never a tight retry.
    #[test]
    fn busy_parks_under_a_growing_bounded_backoff() {
        let (_store, db_path) = bootstrapped_store("parking-busy");
        let mut db = Database::load(&db_path).unwrap();
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();
        let execs = ExecutionStore::at(&db_path);
        let parking = ParkingStore::at(&db_path);
        let written = std::cell::RefCell::new(HashSet::new());
        let ctx = ParkCtx { db: &db, execs: &execs, parking: &parking, base_secs: 30, probe_secs: 900, written: &written };
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let t0 = 1_000;
        let first = park_feature(&ctx, "auth", ParkReason::Busy, "taken by another", t0, &mut |e| events.push(e.clone()));
        let second = park_feature(&ctx, "auth", ParkReason::Busy, "taken by another", t0 + 100, &mut |e| events.push(e.clone()));
        let record = parking.get("auth").unwrap().unwrap();
        assert_eq!(record.reason, ParkReason::Busy);
        assert_eq!(record.attempts, 2);
        assert_eq!(record.retry_policy, RetryPolicy::Backoff { base_secs: 30, cap_secs: 480 });
        assert!((15..=30).contains(&(first - t0)), "first wait {}", first - t0);
        assert!((30..=60).contains(&(second - t0 - 100)), "second wait {}", second - t0 - 100);
        assert_eq!(events.len(), 2);
        let fp = refusal_fingerprint(db.features.get("auth"), ParkReason::Busy, "ignored for busy");
        assert_eq!(record.resume_trigger(t0 + 101, &fp), None);
        assert_eq!(record.resume_trigger(second, &fp), Some(ResumeTrigger::BackoffElapsed));
        assert_eq!(
            pick_candidate(&db, TEST_CALLER, t0 + 101, &HashMap::new(), &HashMap::new(), &execs, &parking),
            None,
            "selection honors the parked backoff"
        );
        assert_eq!(
            pick_candidate(&db, TEST_CALLER, second, &HashMap::new(), &HashMap::new(), &execs, &parking),
            Some("auth".to_string())
        );
    }

    // --- `merge-lands-without-push-credential`: a pending push is not a refusal ---

    /// A `--forge` stand-in that behaves the way `forgectl merge-feature` now
    /// does when the node has no usable push credential: the merge landed on
    /// local trunk, the push is recorded as pending, one line says so, exit 0.
    fn pending_push_forge(dir: &Path, exit_code: i32) -> String {
        std::fs::create_dir_all(dir).unwrap();
        let script = dir.join("forge.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncase \"$1\" in\n  merge-feature)\n    echo 'Merged auth (feature/auth) into main. Branch deleted.'\n    echo 'push pending: the push credential /k is unusable (missing); the merge lands on local trunk and `forgectl backup` retries the push'\n    exit {exit_code} ;;\n  *) exit 0 ;;\nesac\n"
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.display().to_string()
    }

    #[test]
    fn a_merge_whose_push_is_pending_is_progress_not_a_refusal() {
        let store = TempStore::new("pending-push-merge");
        let forge = pending_push_forge(&store.path().join("bin"), 0);
        let cfg = DispatchConfig {
            vendor: "v".to_string(),
            flow: "f".to_string(),
            forge,
            merge: true,
            override_checklist: Vec::new(),
            worktree: false,
            allow_unsandboxed: true,
            max_steps: 1,
            timeout: 10,
            verbose: false,
            stall_timeout_secs: 300,
        };
        // The merge gate reads the plan first. An empty plan holds nothing.
        let db_path = store.path().join("plan");
        Database::new().save(&db_path).unwrap();
        assert!(
            attempt_merge(&cfg, &db_path, "auth").is_ok(),
            "a pending push must not park or stop the loop"
        );
        assert!(
            matches!(
                attempt_merge_only(&cfg, &db_path, "auth"),
                DispatchOutcome::Progressed
            ),
            "a pending push is a progressed merge"
        );
    }

    /// The same stand-in exiting non-zero is still a failure: the pending
    /// line alone never reads as success.
    #[test]
    fn a_non_zero_merge_with_a_pending_line_still_fails() {
        let store = TempStore::new("pending-push-merge-nonzero");
        let forge = pending_push_forge(&store.path().join("bin"), 1);
        let cfg = DispatchConfig {
            vendor: "v".to_string(),
            flow: "f".to_string(),
            forge,
            merge: true,
            override_checklist: Vec::new(),
            worktree: false,
            allow_unsandboxed: true,
            max_steps: 1,
            timeout: 10,
            verbose: false,
            stall_timeout_secs: 300,
        };
        // The merge gate reads the plan first. An empty plan holds nothing.
        let db_path = store.path().join("plan");
        Database::new().save(&db_path).unwrap();
        assert!(attempt_merge(&cfg, &db_path, "auth").is_err());
    }

    // --- `workctl-merge-refusal-misclassified-as-vendor-exhaustion` ---

    /// `forgectl merge-feature`'s verdict-behind-trunk refusal, as logged on
    /// 2026-10-19. `57429d3` holds the `429` the old classifier matched.
    const REBASE_REFUSAL: &str = "ready: the green CI verdict for 86ed224498ea does not contain trunk main. \
        Trunk commits it lacks:\n  57429d3 merge: ctx-governed-proposals\n  0260f21 Governed proposals\n\
        Rebase feature/ready onto main (`git rebase main` in its worktree), then run \
        `forgectl sync-all ready` to rerun CI and retry merge-feature.";

    /// A forge whose `merge-feature` refuses with `refusal` on stderr and exit
    /// 6 (`EXIT_REFUSED`), and which logs every `sync-all` it is asked for.
    fn refusing_forge(store: &TempStore, refusal: &str) -> (String, std::path::PathBuf) {
        let refusal_file = store.dir().join("refusal.txt");
        std::fs::write(&refusal_file, refusal).unwrap();
        let syncs = store.dir().join("sync-calls.log");
        let body = format!(
            "case \"$1\" in\n  merge-feature) cat '{}' >&2; exit 6 ;;\n  sync-all) echo \"$2\" >> '{}' ;;\n  *) exit 0 ;;\nesac",
            refusal_file.display(),
            syncs.display()
        );
        (fake_forge(store, "forge", &body).display().to_string(), syncs)
    }

    /// A merge-ready feature with id `ready`, saved into a fresh store.
    fn store_with_ready_feature(name: &str) -> (TempStore, std::path::PathBuf) {
        let (store, db_path) = bootstrapped_store(name);
        let mut db = Database::load(&db_path).unwrap();
        db.add_feature(Feature {
            id: "ready".to_string(),
            branch_name: "feature/ready".to_string(),
            branch_behind: false,
            ..green_feature()
        });
        db.save(&db_path).unwrap();
        (store, db_path)
    }

    fn run_merging(db_path: &std::path::Path, forge: String) -> Vec<ContinuousEvent> {
        let mut db = Database::load(db_path).unwrap();
        let shutdown = AtomicBool::new(false);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let mut cfg = base_continuous_config("v");
        cfg.forge = forge;
        cfg.merge = true;
        cfg.idle_timeout = Duration::from_millis(50);
        cfg.max_idle = Some(3);
        let _ = run_continuous(&mut db, db_path, cfg, TEST_CALLER, &shutdown, |e| events.push(e.clone()));
        events
    }

    /// A non-zero `merge-feature` with a refusal message parks as a merge
    /// refusal that quotes the forge, never as vendor exhaustion, even when
    /// the message happens to contain `429`.
    #[test]
    fn a_merge_refusal_parks_as_merge_refused_and_names_the_refusal() {
        let refusal = "ready: NOT ready — ci-selection-mismatch: the selection recorded for 57429d3 is stale";
        let (store, db_path) = store_with_ready_feature("merge-refused-park");
        let (forge, _syncs) = refusing_forge(&store, refusal);

        let events = run_merging(&db_path, forge);

        let record = ParkingStore::at(&db_path).get("ready").unwrap().expect("parked");
        assert_eq!(record.reason, ParkReason::MergeRefused, "{events:?}");
        assert_eq!(record.reason.as_str(), "merge-refused");
        let evidence = record.evidence.as_deref().expect("evidence");
        assert!(evidence.contains("ci-selection-mismatch"), "{evidence}");
        assert!(evidence.starts_with("exit 6:"), "{evidence}");
    }

    /// The rebase refusal is the one a harness can clear itself: it takes the
    /// trunk-merge-and-resync path, and whatever park follows is never
    /// `vendor-exhausted`.
    #[test]
    fn a_behind_trunk_merge_refusal_resyncs_and_is_never_vendor_exhausted() {
        let (store, db_path) = store_with_ready_feature("merge-refused-behind-trunk");
        let (forge, syncs) = refusing_forge(&store, REBASE_REFUSAL);

        let events = run_merging(&db_path, forge);

        let synced = std::fs::read_to_string(&syncs).unwrap_or_default();
        assert!(
            synced.lines().any(|id| id == "ready"),
            "the refusal must re-sync the feature: {events:?}"
        );
        for event in &events {
            if let ContinuousEvent::Parked { reason, .. } = event {
                assert_ne!(*reason, ParkReason::VendorExhausted, "{events:?}");
            }
        }
        if let Some(record) = ParkingStore::at(&db_path).get("ready").unwrap() {
            assert_ne!(record.reason, ParkReason::VendorExhausted);
        }
        assert!(
            !events.iter().any(|e| matches!(e, ContinuousEvent::NeedsOperator { reason, .. } if reason.starts_with("exit 6"))),
            "a behind-trunk refusal is not handed to an operator as a refusal: {events:?}"
        );
    }

    /// The same refusal through `attempt_merge` directly: it re-syncs and
    /// reports the round's progress, rather than any refusal outcome.
    #[test]
    fn attempt_merge_answers_a_behind_trunk_refusal_with_a_resync() {
        let (store, db_path) = store_with_ready_feature("merge-refused-attempt");
        let (forge, syncs) = refusing_forge(&store, REBASE_REFUSAL);

        let outcome = attempt_merge(&merge_dispatch(forge, Vec::new()), &db_path, "ready");

        match outcome {
            Err(DispatchOutcome::NoProgress(reason)) => assert!(reason.contains("behind trunk"), "{reason}"),
            Err(other) => panic!("expected the resync path, got {other:?}"),
            Ok(()) => panic!("the merge was refused"),
        }
        assert_eq!(std::fs::read_to_string(&syncs).unwrap(), "ready\n");
    }

    // --- The merge gate (`merge_gate.rs`): what `run --merge` must not merge ---

    /// Flow whose one step writes the agent's verdict to `report`, as the
    /// development flow's final step does.
    const REPORT_FLOW_YAML: &str = r#"
name: report-flow
steps:
  - id: implement
    prompt: "Implement the feature. Reply with the verdict JSON."
    expect: json
    output: report
"#;

    fn register_report_flow(db: &mut Database) {
        let flow = forge_flow::parse_flow_yaml(REPORT_FLOW_YAML).unwrap();
        let steps = flow.steps;
        db.register_flow("report-flow", &flow.name, None, REPORT_FLOW_YAML, steps);
    }

    /// A feature forgectl calls merge-ready: green CI and a passing review on
    /// its branch head, with no dependencies to hold it back.
    fn green_feature() -> Feature {
        Feature {
            dependencies: Vec::new(),
            draft: false,
            mergeable: true,
            branch_sha: Some("a".repeat(40)),
            ci_checks_green: true,
            ci_interrupted: false,
            ci_infrastructure_class: None,
            ci_tests_collected: 1,
            ci_tests_executed: 1,
            ci_head_sha: Some("a".repeat(40)),
            review_verdict: forge_core::GateVerdict::Pass,
            review_head_sha: Some("a".repeat(40)),
            ..work_feature()
        }
    }

    /// A forge whose `merge-feature` succeeds the way flowd does, and records
    /// the id of every merge it is asked for.
    fn recording_forge(store: &TempStore) -> (String, std::path::PathBuf) {
        let calls = store.dir().join("merge-calls.log");
        let body = format!(
            "case \"$1\" in\n  merge-feature) echo \"$2\" >> '{}'; echo 'Merged auth (feature/auth) into main. Branch deleted.' ;;\n  *) exit 0 ;;\nesac",
            calls.display()
        );
        (fake_forge(store, "forge", &body).display().to_string(), calls)
    }

    fn merge_calls(calls: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(calls)
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    fn merge_dispatch(forge: String, override_checklist: Vec<String>) -> DispatchConfig {
        DispatchConfig {
            vendor: "v".to_string(),
            flow: "report-flow".to_string(),
            forge,
            merge: true,
            override_checklist,
            worktree: false,
            allow_unsandboxed: true,
            max_steps: 5,
            timeout: 10,
            verbose: false,
            stall_timeout_secs: 300,
        }
    }

    /// Record an attempt on `auth` whose flow finished with `report` in its
    /// `report` variable, and save the plan.
    fn attach_report(db: &mut Database, db_path: &std::path::Path, report: &str) {
        let mut variables = std::collections::HashMap::new();
        variables.insert(crate::merge_gate::REPORT_VARIABLE.to_string(), report.to_string());
        db.flow_executions.insert(
            "exec-report".to_string(),
            forge_core::FlowExecution {
                flow_id: "report-flow".to_string(),
                state: forge_core::FlowState {
                    current_step: "implement".to_string(),
                    variables,
                    executed: Vec::new(),
                    done: true,
                    outcome: None,
                },
                feedback: None,
                budget: None,
                spend: forge_core::Spend { tokens: 0, usd: 0.0 },
                spin_check: None,
                halted: None,
                apply_to: None,
                apply_var: None,
                apply_draft: false,
            },
        );
        db.save(db_path).unwrap();
        crate::execution_store::ExecutionStore::at(db_path)
            .record_started(crate::execution_store::ExecutionRecord {
                feature_id: "auth".to_string(),
                exec_id: "exec-report".to_string(),
                owner: "workctl-test".to_string(),
                worktree: None,
                started_at: 0,
                last_checkpoint_at: 0,
                cooldown_until: None,
                stalled: false,
                runtime: None,
                worker_dead_at: None,
                stop: None,
            })
            .unwrap();
    }

    #[test]
    fn a_green_feature_whose_latest_report_is_not_done_is_not_merged() {
        let store = TempStore::new("merge-gate-report-not-done");
        let (forge, calls) = recording_forge(&store);
        let db_path = store.path();
        let mut db = Database::new();
        db.add_feature(green_feature());
        attach_report(&mut db, &db_path, r#"{"done": false, "unmet": ["docs gate"]}"#);
        assert!(
            db.check_merge_ready("auth").is_empty(),
            "forgectl must call the feature ready, or this proves nothing"
        );

        match attempt_merge(&merge_dispatch(forge, Vec::new()), &db_path, "auth") {
            Err(DispatchOutcome::NoProgress(reason)) => {
                assert!(reason.contains("not done") && reason.contains("docs gate"), "{reason}")
            }
            other => panic!("the merge should be held with its reason, got {other:?}"),
        }
        assert!(merge_calls(&calls).is_empty(), "merge-feature must not run");
    }

    #[test]
    fn run_merge_on_a_green_feature_whose_round_reports_not_done_does_not_merge() {
        let store = TempStore::new("merge-gate-run-round");
        let (forge, calls) = recording_forge(&store);
        let db_path = store.path();
        let mut db = Database::new();
        register_report_flow(&mut db);
        echo_vendor(&mut db, "v", r#"{"done": false, "unmet": ["docs gate"]}"#);
        db.add_feature(green_feature());
        // The last attempt left a not-done report, so the first dispatch
        // sees the hold before any round and must run one more round.
        attach_report(&mut db, &db_path, r#"{"done": false, "unmet": ["docs gate"]}"#);

        let outcome = dispatch_one_unit(
            db_path.clone(),
            "auth".to_string(),
            merge_dispatch(forge, Vec::new()),
            "workctl-test".to_string(),
        );
        // Progressed is fine here: the round moved the branch, so the loop
        // keeps working it. What must not happen is a merge.
        assert!(
            matches!(outcome, DispatchOutcome::Progressed | DispatchOutcome::NoProgress(_)),
            "the round should finish and be held, not fail: {outcome:?}"
        );
        assert!(merge_calls(&calls).is_empty(), "merge-feature must not run");
    }

    #[test]
    fn an_open_checklist_holds_a_green_merge_until_the_operator_names_the_feature() {
        let store = TempStore::new("merge-gate-open-checklist");
        let (forge, calls) = recording_forge(&store);
        let db_path = store.path();
        let mut db = Database::new();
        let mut feature = green_feature();
        feature.checklist = vec![forge_core::ChecklistGroup {
            id: "docs".to_string(),
            title: "Docs".to_string(),
            ordering: forge_core::ChecklistOrdering::Unordered,
            items: vec![forge_core::ChecklistItem::new("docs-gate", "docs gate passes")],
        }];
        db.add_feature(feature);
        db.save(&db_path).unwrap();

        match dispatch_one_unit(
            db_path.clone(),
            "auth".to_string(),
            merge_dispatch(forge.clone(), Vec::new()),
            "workctl-test".to_string(),
        ) {
            DispatchOutcome::NoProgress(reason) => assert!(reason.contains("docs-gate"), "{reason}"),
            other => panic!("the open item should hold the merge, got {other:?}"),
        }
        assert!(merge_calls(&calls).is_empty(), "no merge without the override");

        let outcome = dispatch_one_unit(
            db_path,
            "auth".to_string(),
            merge_dispatch(forge, vec!["auth".to_string()]),
            "workctl-test".to_string(),
        );
        assert_eq!(outcome, DispatchOutcome::Progressed);
        assert_eq!(merge_calls(&calls), vec!["auth".to_string()], "the named override merges once");
    }

    #[test]
    fn a_green_feature_with_a_done_report_and_no_open_items_still_merges() {
        let store = TempStore::new("merge-gate-done-report");
        let (forge, calls) = recording_forge(&store);
        let db_path = store.path();
        let mut db = Database::new();
        db.add_feature(green_feature());
        attach_report(&mut db, &db_path, r#"{"done": true, "unmet": []}"#);

        assert!(attempt_merge(&merge_dispatch(forge, Vec::new()), &db_path, "auth").is_ok());
        assert_eq!(merge_calls(&calls), vec!["auth".to_string()]);
    }

    /// Criteria set through `set-criteria` materialize a legacy group with every
    /// item pending. That group is judged by the agent's report, so it must not
    /// hold a green merge on its own.
    #[test]
    fn a_pending_legacy_criteria_group_does_not_hold_a_green_merge() {
        let store = TempStore::new("merge-gate-legacy-group");
        let (forge, calls) = recording_forge(&store);
        let db_path = store.path();
        let mut db = Database::new();
        let mut feature = green_feature();
        feature.checklist = vec![forge_core::legacy_checklist_group(&["login works".to_string()])];
        db.add_feature(feature);
        db.save(&db_path).unwrap();

        let outcome = dispatch_one_unit(
            db_path,
            "auth".to_string(),
            merge_dispatch(forge, Vec::new()),
            "workctl-test".to_string(),
        );
        assert_eq!(outcome, DispatchOutcome::Progressed);
        assert_eq!(merge_calls(&calls), vec!["auth".to_string()]);
    }

    /// A vendor that writes to `marker` until it is killed, run through the
    /// real `invoke` path on whatever worker thread calls it.
    fn writing_vendor(marker: &std::path::Path) -> forge_core::RegisteredVendor {
        let script = format!("while :; do echo x >> {}; sleep 0.02; done", marker.display());
        forge_core::RegisteredVendor {
            id: "writer".to_string(),
            binary: "sh".to_string(),
            args: vec!["-c".to_string(), script],
            prompt_delivery: forge_core::PromptDelivery::Stdin,
            output: forge_core::VendorOutput::Text,
            error_field: None,
            usage_tokens_field: None,
            usage_cost_field: None,
            harness: None,
            login: None,
            resume_flag: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    /// Asking a unit to stop must stop the vendor the worker started, and the
    /// confirmed stop must be reached before the caller moves on: the marker
    /// may not grow once the stop is confirmed.
    #[test]
    fn a_stopped_worker_has_its_vendor_stopped_and_confirmed() {
        let dir = std::env::temp_dir().join(format!("workctl-timeout-stop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("marker");
        let vendor = writing_vendor(&marker);
        let call = spawn_cancellable(
            move || {
                forge_agent::invoke(&vendor, "", &forge_agent::InvokeOptions::with_timeout(std::time::Duration::ZERO))
                    .map(|_| ())
            },
            |_| {},
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!call.finished(), "the worker should have outlived its timeout");
        assert!(call.await_stop(std::time::Duration::from_secs(20)).is_ok());
        let settled = std::fs::read(&marker).unwrap().len();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(std::fs::read(&marker).unwrap().len(), settled, "vendor kept writing after confirmation");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stop that was never confirmed is never reported as stopped, even
    /// once the worker thread has ended. This is what keeps the claim held.
    #[test]
    fn an_unconfirmed_stop_is_never_reported_as_stopped() {
        let cancel = std::sync::Arc::new(forge_agent::RuntimeCancel::default());
        cancel.mark_unconfirmed("docker rm failed".to_string());
        let call = AbandonedCall {
            running: std::sync::Arc::new(AtomicBool::new(false)),
            cancel,
        };
        assert!(call.stop_confirmed().is_err());
        assert!(call.unconfirmed_reason().contains("docker rm failed"));
        assert!(call.await_stop(std::time::Duration::from_millis(50)).is_err());
    }

    /// A vendor run that outlives the grace is not confirmed stopped, even
    /// though the stop was requested.
    #[test]
    fn a_live_vendor_run_past_the_grace_is_not_confirmed() {
        let cancel = std::sync::Arc::new(forge_agent::RuntimeCancel::default());
        let _run = cancel.track_run();
        let call = AbandonedCall {
            running: std::sync::Arc::new(AtomicBool::new(true)),
            cancel,
        };
        assert!(call.await_stop(std::time::Duration::from_millis(50)).is_err());
        assert!(call.cancel.is_requested());
    }

    /// A worker stuck in non-vendor work has no runtime to confirm, so the
    /// wait does not hold the run open for it.
    #[test]
    fn a_stuck_worker_without_a_vendor_run_is_not_waited_on() {
        let call = AbandonedCall {
            running: std::sync::Arc::new(AtomicBool::new(true)),
            cancel: std::sync::Arc::new(forge_agent::RuntimeCancel::default()),
        };
        let started = std::time::Instant::now();
        assert!(call.await_stop(std::time::Duration::from_secs(30)).is_ok());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(call.cancel.is_requested());
    }

    /// An unconfirmed runtime stop parks the feature durably with its claim
    /// held. The stop error is on the parking record, and the feature is not
    /// eligible to resume at once, so no retry or CI sync follows the refusal.
    #[test]
    fn an_unconfirmed_runtime_is_parked_durably_and_keeps_its_claim() {
        let store = TempStore::new("cont-unconfirmed-park");
        let db_path = store.path();
        let now = now_secs();
        let mut db = Database::new();
        db.add_feature(Feature {
            claimed_by: Some(TEST_CALLER.to_string()),
            claim_override: None,
            claimed_at: Some(now),
            ..ready_to_work_feature()
        });
        db.save(&db_path).unwrap();
        let execs = ExecutionStore::at(&db_path);
        let parking = ParkingStore::at(&db_path);
        let written = std::cell::RefCell::new(HashSet::new());
        let ctx = ParkCtx { db: &db, execs: &execs, parking: &parking, base_secs: 60, probe_secs: 60, written: &written };
        let mut events: Vec<ContinuousEvent> = Vec::new();
        park_unconfirmed(&ctx, "auth", "docker rm failed: injected", now, &mut |e| events.push(e.clone()));

        let parked = parking.get("auth").unwrap().expect("the refusal is durable");
        assert_eq!(parked.reason, ParkReason::Unknown);
        assert!(parked.evidence.as_deref().unwrap_or_default().contains("docker rm failed: injected"));
        assert!(events.iter().any(|e| matches!(e, ContinuousEvent::Parked { id, .. } if id == "auth")));
        let (_, trigger) = parking_trigger(&db, &parking, "auth", now).expect("parked");
        assert!(trigger.is_none(), "a parked refusal must not resume at once");
        assert_eq!(Database::load(&db_path).unwrap().features["auth"].claimed_by.as_deref(), Some(TEST_CALLER));
    }

    /// Restart against a stale runtime: the dead worker's container still
    /// answers to a live owner, so it cannot be stopped. The claim must stay
    /// held and the feature parked, with the container left in place.
    #[test]
    fn a_dead_worker_whose_container_cannot_be_stopped_keeps_its_claim_parked() {
        let image = "alpine:3";
        let available = std::process::Command::new("docker")
            .args(["image", "inspect", image])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !available {
            forge_test_skip::skipping!("Docker startup reconcile: {image} is not installed");
            return;
        }
        let (store, db_path) = bootstrapped_store("cont-restart-live-owner");
        let worktree = std::env::temp_dir().join(format!("workctl-restart-live-{}", std::process::id()));
        std::fs::create_dir_all(&worktree).unwrap();
        let name = agent_container_name(&worktree);
        let _ = std::process::Command::new("docker").args(["container", "rm", "--force", &name]).output();
        let pid = std::process::id();
        let started = process_start_time(pid).unwrap();
        let run = std::process::Command::new("docker")
            .args(["run", "-d", "--name", &name, "--label", &format!("workctl.owner_pid={pid}"),
                   "--label", &format!("workctl.owner_start={started}"), image, "sleep", "30"])
            .output()
            .unwrap();
        assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));

        let now = now_secs();
        let mut db = Database::load(&db_path).unwrap();
        db.sandbox.image = "agent:1".to_string();
        let exec_id = db.flow_start("test-flow").unwrap();
        db.add_feature(Feature {
            claimed_by: Some(TEST_CALLER.to_string()),
            claim_override: None,
            claimed_at: Some(now),
            ..ready_to_work_feature()
        });
        db.save(&db_path).unwrap();
        let execs = ExecutionStore::at(&db_path);
        let (dead_pid, dead_started) = dead_fake_worker();
        let mut rec = record_for_incarnation("auth", &exec_id, dead_pid, dead_started, now);
        rec.worktree = Some(worktree.display().to_string());
        execs.record_started(rec).unwrap();

        reconcile_executions_on_startup(&mut db, &db_path, TEST_CALLER, &execs, now, 300, &mut |_| {});

        let parked = ParkingStore::at(&db_path).get("auth").unwrap().expect("parked, not released");
        assert_eq!(parked.reason, ParkReason::Unknown);
        assert_eq!(Database::load(&db_path).unwrap().features["auth"].claimed_by.as_deref(), Some(TEST_CALLER));
        let still_there = std::process::Command::new("docker").args(["container", "inspect", &name]).output().unwrap();
        assert!(still_there.status.success(), "a live owner's container must not be removed");

        let _ = std::process::Command::new("docker").args(["container", "rm", "--force", &name]).output();
        let _ = std::fs::remove_dir_all(&worktree);
        drop(store);
    }

    /// Restart against a stale runtime with an orphaned container: cleanup
    /// runs before the dead worker's claim is released, so the container is
    /// gone by the time anything else could be dispatched.
    #[test]
    fn an_orphaned_container_is_stopped_before_a_dead_workers_claim_is_released() {
        let image = "alpine:3";
        let available = std::process::Command::new("docker")
            .args(["image", "inspect", image])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !available {
            forge_test_skip::skipping!("Docker startup reconcile: {image} is not installed");
            return;
        }
        let (store, db_path) = bootstrapped_store("cont-restart-orphan");
        let worktree = std::env::temp_dir().join(format!("workctl-restart-orphan-{}", std::process::id()));
        std::fs::create_dir_all(&worktree).unwrap();
        let name = agent_container_name(&worktree);
        let _ = std::process::Command::new("docker").args(["container", "rm", "--force", &name]).output();
        let run = std::process::Command::new("docker")
            .args(["run", "-d", "--name", &name, "--label", "workctl.owner_pid=4294967295",
                   "--label", "workctl.owner_start=dead", image, "sleep", "30"])
            .output()
            .unwrap();
        assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));

        let now = now_secs();
        let mut db = Database::load(&db_path).unwrap();
        db.sandbox.image = "agent:1".to_string();
        let exec_id = db.flow_start("test-flow").unwrap();
        db.add_feature(Feature {
            claimed_by: Some(TEST_CALLER.to_string()),
            claim_override: None,
            claimed_at: Some(now),
            ..ready_to_work_feature()
        });
        db.save(&db_path).unwrap();
        let execs = ExecutionStore::at(&db_path);
        let (dead_pid, dead_started) = dead_fake_worker();
        let mut rec = record_for_incarnation("auth", &exec_id, dead_pid, dead_started, now);
        rec.worktree = Some(worktree.display().to_string());
        execs.record_started(rec).unwrap();

        reconcile_executions_on_startup(&mut db, &db_path, TEST_CALLER, &execs, now, 300, &mut |_| {});

        let gone = std::process::Command::new("docker").args(["container", "inspect", &name]).output().unwrap();
        assert!(!gone.status.success(), "orphan {name} survived reconciliation");
        assert_eq!(Database::load(&db_path).unwrap().features["auth"].claimed_by, None);
        assert!(ParkingStore::at(&db_path).get("auth").unwrap().is_none());

        let _ = std::fs::remove_dir_all(&worktree);
        drop(store);
    }

    // --- `ctl-run-restarts-on-new-build`: one runner per plan ---

    /// A replaced runner exits for a supervisor to restart it, so the
    /// restart must not land beside a runner still draining its last unit.
    /// Two runners on one plan race for the same claims.
    #[test]
    fn a_second_runner_on_the_same_plan_is_refused() {
        let (_store, db_path) = bootstrapped_store("cont-second-runner");
        let pid_path = pid_file_path(&db_path);
        // This test process is unquestionably alive and is its own recorded
        // identity, so the sidecar names a live runner.
        let own = std::process::id();
        write_pid_file(
            &pid_path,
            &SupervisorPids {
                supervisor: own,
                supervisor_started: process_start_time(own),
                vendor: None,
                vendor_started: None,
                supervisor_build: Some("0.9.0 (deadbee)".to_string()),
            },
        );
        let before = std::fs::read_to_string(&pid_path).unwrap();

        let mut db = Database::load(&db_path).unwrap();
        let shutdown = AtomicBool::new(false);
        let mut events = Vec::new();
        let cfg = ContinuousConfig {
            max_idle: Some(1),
            ..base_continuous_config("v")
        };
        let outcome = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| {
            events.push(e.clone())
        });

        assert_eq!(outcome.exit_code(), forge_core::exit::EXIT_REFUSED);
        assert!(events.is_empty(), "the loop must never have started: {:?}", events);
        assert_eq!(
            std::fs::read_to_string(&pid_path).unwrap(),
            before,
            "the live runner's own record must be left exactly as it was"
        );
    }

    /// A record whose process is gone is stale, not a live runner —
    /// `supervisor status` already removes it on sight, and a fresh run
    /// starts over the top of it rather than refusing forever.
    #[test]
    fn a_stale_runner_record_does_not_block_a_new_runner() {
        let (_store, db_path) = bootstrapped_store("cont-stale-runner");
        let pid_path = pid_file_path(&db_path);
        let (dead_pid, dead_started) = dead_fake_worker();
        write_pid_file(
            &pid_path,
            &SupervisorPids {
                supervisor: dead_pid,
                supervisor_started: dead_started,
                vendor: None,
                vendor_started: None,
                supervisor_build: Some("0.9.0 (deadbee)".to_string()),
            },
        );

        let mut db = Database::load(&db_path).unwrap();
        let shutdown = AtomicBool::new(false);
        let mut events = Vec::new();
        let cfg = ContinuousConfig {
            max_idle: Some(1),
            ..base_continuous_config("v")
        };
        let outcome = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| {
            events.push(e.clone())
        });

        assert!(outcome.succeeded(), "exit {}", outcome.exit_code());
        assert!(
            events.iter().any(|e| matches!(e, ContinuousEvent::NoReadyWork)),
            "the loop must have run: {:?}",
            events
        );
        assert!(!pid_path.exists(), "a clean exit removes its own record");
    }

    /// The sidecar a live run writes names the build it is on, which is
    /// what `workctl status` reads back to flag a mismatch.
    #[test]
    fn a_live_runner_records_its_build_in_the_sidecar() {
        let (_store, db_path) = bootstrapped_store("cont-records-build");
        let pid_path = pid_file_path(&db_path);
        let shutdown = AtomicBool::new(false);
        let recorded: Mutex<Option<String>> = Mutex::new(None);

        std::thread::scope(|scope| {
            let shutdown_ref = &shutdown;
            let recorded_ref = &recorded;
            let db_path_ref = &db_path;
            let pid_path_ref = &pid_path;
            let mut db = Database::load(db_path_ref).unwrap();
            let cfg = base_continuous_config("v");
            let handle = scope.spawn(move || {
                run_continuous(&mut db, db_path_ref, cfg, TEST_CALLER, shutdown_ref, |_| {})
            });
            wait_until(Duration::from_secs(5), || {
                match read_pid_file(pid_path_ref).and_then(|p| p.supervisor_build) {
                    Some(build) => {
                        *recorded_ref.lock().unwrap() = Some(build);
                        true
                    }
                    None => false,
                }
            });
            shutdown_ref.store(true, Ordering::SeqCst);
            let outcome = handle.join().unwrap();
            assert!(outcome.succeeded(), "exit {}", outcome.exit_code());
        });

        assert_eq!(recorded.into_inner().unwrap(), Some(running_build()));
    }

    // --- `workctl run --workers N`: several units of work at once ---

    /// A ready-to-work feature that may run beside others, declaring
    /// `touchpoints`.
    fn parallel_feature(id: &str, touchpoints: &[&str]) -> Feature {
        let mut feature = ready_to_work_feature();
        feature.id = id.to_string();
        feature.branch_name = format!("feature/{id}");
        feature.parallel_safe = true;
        feature.expected_touchpoints = touchpoints.iter().map(|t| t.to_string()).collect();
        feature
    }

    /// A plan with `features` and a vendor `v` running `script` (prompt on
    /// stdin, stdout read as text) under the one-step-per-call test flow.
    fn plan_with_script_vendor(name: &str, script: &str, features: Vec<Feature>) -> (TempStore, std::path::PathBuf) {
        let store = TempStore::new(name);
        let db_path = store.path();
        let mut db = Database::new();
        register_test_flow(&mut db);
        db.vendor_register(
            "v",
            "sh",
            vec!["-c".to_string(), script.to_string()],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
        for feature in features {
            db.add_feature(feature);
        }
        db.save(&db_path).unwrap();
        (store, db_path)
    }

    fn events_of(events: &[ContinuousEvent], pick: impl Fn(&ContinuousEvent) -> bool) -> Vec<usize> {
        events.iter().enumerate().filter(|(_, e)| pick(e)).map(|(i, _)| i).collect()
    }

    fn dispatching(id: &str) -> impl Fn(&ContinuousEvent) -> bool + '_ {
        move |e| matches!(e, ContinuousEvent::Dispatching { id: dispatched } if dispatched == id)
    }

    /// Any event that says a unit on `id` has returned.
    fn returned(id: &str) -> impl Fn(&ContinuousEvent) -> bool + '_ {
        move |e| match e {
            ContinuousEvent::Progressed { id: i }
            | ContinuousEvent::NoProgress { id: i, .. }
            | ContinuousEvent::NeedsOperator { id: i, .. }
            | ContinuousEvent::TransientFailure { id: i, .. } => i == id,
            _ => false,
        }
    }

    fn run_collecting(db_path: &std::path::Path, cfg: ContinuousConfig) -> (CommandOutcome, Vec<ContinuousEvent>) {
        let mut db = Database::load(db_path).unwrap();
        let shutdown = AtomicBool::new(false);
        let mut events = Vec::new();
        let outcome = run_continuous(&mut db, db_path, cfg, TEST_CALLER, &shutdown, |e| events.push(e.clone()));
        (outcome, events)
    }

    /// The deepest overlap of vendor calls a `start`/`end` log shows.
    fn deepest_overlap(log: &std::path::Path) -> i32 {
        let (mut depth, mut deepest) = (0, 0);
        for line in std::fs::read_to_string(log).unwrap_or_default().lines() {
            depth += if line.starts_with("start") { 1 } else { -1 };
            deepest = deepest.max(depth);
        }
        deepest
    }

    /// Every vendor call logs `start`, holds for a moment, then logs `end`.
    fn logging_vendor_script(log: &std::path::Path) -> String {
        format!(
            "echo start >> '{log}'; sleep 0.3; echo end >> '{log}'; echo '{{\"novel\": true}}'",
            log = log.display()
        )
    }

    fn parallel_config(workers: usize) -> ContinuousConfig {
        ContinuousConfig {
            workers,
            // Two units, then the run ends on its own once both have returned.
            limit: Some(2),
            // One no-progress attempt parks a feature, so the second unit of
            // a two-feature plan is the other feature, never a retry.
            max_stalls: 1,
            idle_timeout: Duration::from_millis(50),
            max_idle: Some(40),
            work_timeout: Duration::from_secs(60),
            ..base_continuous_config("v")
        }
    }

    /// The first two vendor calls ever made each take a slot and wait, up to
    /// five seconds, for the other slot's process to be alive at the same
    /// time. A `met` file is left only by a call that saw the other running,
    /// so both exist only when two units really ran at once; any later call
    /// answers at once.
    fn rendezvous_script(dir: &std::path::Path) -> String {
        format!(
            "d='{d}'; \
             if mkdir \"$d/slot1\" 2>/dev/null; then mine=1; other=2; \
             elif mkdir \"$d/slot2\" 2>/dev/null; then mine=2; other=1; \
             else echo '{{\"novel\": true}}'; exit 0; fi; \
             echo $$ > \"$d/pid$mine\"; i=0; \
             while [ $i -lt 50 ]; do \
               p=$(cat \"$d/pid$other\" 2>/dev/null); \
               if [ -n \"$p\" ] && [ -e \"/proc/$p\" ]; then touch \"$d/met$mine\"; break; fi; \
               sleep 0.1; i=$((i+1)); \
             done; \
             if [ -e \"$d/met$mine\" ]; then sleep 0.5; fi; \
             echo '{{\"novel\": true}}'",
            d = dir.display()
        )
    }

    /// Sets `shutdown` when dropped, so a test that fails while the run is on
    /// another thread ends that run instead of waiting on it forever.
    struct StopOnDrop<'a>(&'a AtomicBool);

    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn two_workers_dispatch_two_disjoint_features_before_either_returns() {
        let store = TempStore::new("workers-two-disjoint");
        let rendezvous = store.dir().join("rendezvous");
        std::fs::create_dir_all(&rendezvous).unwrap();
        let (_plan, db_path) = plan_with_script_vendor(
            "workers-two-disjoint-plan",
            &rendezvous_script(&rendezvous),
            vec![
                parallel_feature("alpha", &["src/alpha.rs"]),
                parallel_feature("beta", &["src/beta.rs"]),
            ],
        );

        let (_outcome, events) = run_collecting(&db_path, parallel_config(2));

        let first_return = events_of(&events, |e| {
            returned("alpha")(e) || returned("beta")(e)
        })
        .into_iter()
        .min()
        .expect("a unit returned");
        let alpha = events_of(&events, dispatching("alpha"));
        let beta = events_of(&events, dispatching("beta"));
        assert!(
            !alpha.is_empty() && !beta.is_empty() && alpha[0] < first_return && beta[0] < first_return,
            "both features must be dispatched before either returns: {:?}",
            events
        );
        assert!(
            rendezvous.join("met1").exists() && rendezvous.join("met2").exists(),
            "both vendor runs must have been alive at once"
        );
    }

    #[test]
    fn two_workers_run_only_one_of_two_features_whose_touchpoints_overlap() {
        let store = TempStore::new("workers-two-overlapping");
        let log = store.dir().join("calls.log");
        let (_plan, db_path) = plan_with_script_vendor(
            "workers-two-overlapping-plan",
            &logging_vendor_script(&log),
            vec![
                parallel_feature("alpha", &["src/shared.rs"]),
                parallel_feature("beta", &["src/shared.rs"]),
            ],
        );

        let (_outcome, events) = run_collecting(&db_path, parallel_config(2));

        assert_eq!(deepest_overlap(&log), 1, "overlapping features must never run together: {:?}", events);
        let dispatched: Vec<usize> = events_of(&events, |e| matches!(e, ContinuousEvent::Dispatching { .. }));
        assert_eq!(dispatched.len(), 2, "the second feature still gets its turn: {:?}", events);
        let first = match &events[dispatched[0]] {
            ContinuousEvent::Dispatching { id } => id.clone(),
            _ => unreachable!(),
        };
        let first_return = events_of(&events, returned(&first));
        assert!(
            !first_return.is_empty() && first_return[0] < dispatched[1],
            "the second unit may only start after the first has returned: {:?}",
            events
        );
    }

    #[test]
    fn one_worker_dispatches_disjoint_features_one_after_the_other() {
        let store = TempStore::new("workers-one-serial");
        let log = store.dir().join("calls.log");
        let (_plan, db_path) = plan_with_script_vendor(
            "workers-one-serial-plan",
            &logging_vendor_script(&log),
            vec![
                parallel_feature("alpha", &["src/alpha.rs"]),
                parallel_feature("beta", &["src/beta.rs"]),
            ],
        );

        let (_outcome, events) = run_collecting(&db_path, parallel_config(1));

        assert_eq!(deepest_overlap(&log), 1, "one worker is the serial loop: {:?}", events);
        let dispatched = events_of(&events, |e| matches!(e, ContinuousEvent::Dispatching { .. }));
        assert_eq!(dispatched.len(), 2, "{:?}", events);
        let first = match &events[dispatched[0]] {
            ContinuousEvent::Dispatching { id } => id.clone(),
            _ => unreachable!(),
        };
        assert!(
            events_of(&events, returned(&first))[0] < dispatched[1],
            "the second unit may only start after the first has returned: {:?}",
            events
        );
    }

    #[test]
    fn a_shutdown_with_two_units_running_stops_and_waits_for_both() {
        let store = TempStore::new("workers-shutdown-both");
        let markers = store.dir().join("markers");
        std::fs::create_dir_all(&markers).unwrap();
        let script = format!(
            "echo $$ > '{m}/pid.'$$; while :; do echo x >> '{m}/live.'$$; sleep 0.02; done",
            m = markers.display()
        );
        let (_plan, db_path) = plan_with_script_vendor(
            "workers-shutdown-both-plan",
            &script,
            vec![
                parallel_feature("alpha", &["src/alpha.rs"]),
                parallel_feature("beta", &["src/beta.rs"]),
            ],
        );
        let mut cfg = parallel_config(2);
        cfg.limit = None;
        cfg.max_idle = None;
        let shutdown = AtomicBool::new(false);
        let events: Mutex<Vec<ContinuousEvent>> = Mutex::new(Vec::new());
        let mut db = Database::load(&db_path).unwrap();

        let outcome = std::thread::scope(|scope| {
            let _stop = StopOnDrop(&shutdown);
            let handle = scope.spawn(|| {
                run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| {
                    events.lock().unwrap().push(e.clone())
                })
            });
            // Two vendor processes alive at the same moment, not two over time.
            wait_until(Duration::from_secs(20), || {
                std::fs::read_dir(&markers)
                    .unwrap()
                    .flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with("pid."))
                    .filter_map(|e| std::fs::read_to_string(e.path()).ok()?.trim().parse::<u32>().ok())
                    .filter(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists())
                    .count()
                    == 2
            });
            shutdown.store(true, Ordering::SeqCst);
            handle.join().expect("run_continuous must not panic")
        });

        // The run has returned, so both vendors must already be stopped: a
        // run that waited for only one would leave the other writing.
        let live_sizes = || -> Vec<u64> {
            std::fs::read_dir(&markers)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("live."))
                .map(|e| e.metadata().unwrap().len())
                .collect()
        };
        let settled = live_sizes();
        assert!(settled.len() >= 2, "both vendors wrote while they ran: {settled:?}");
        std::thread::sleep(Duration::from_millis(400));
        let later = live_sizes();
        let mut settled_sorted = settled.clone();
        settled_sorted.sort();
        let mut later_sorted = later.clone();
        later_sorted.sort();
        assert_eq!(settled_sorted, later_sorted, "a vendor kept writing after the run returned");

        let events = events.into_inner().unwrap();
        assert!(events.iter().any(|e| matches!(e, ContinuousEvent::ShuttingDown)), "{:?}", events);
        assert!(outcome.succeeded(), "both stops were confirmed, so nothing is unconfirmed: exit {}", outcome.exit_code());
        let after = Database::load(&db_path).unwrap();
        for id in ["alpha", "beta"] {
            assert!(
                after.features[id].claimed_by.is_none(),
                "{id} was drained, so its claim must have been given back"
            );
        }
    }

    /// A forge whose `merge-feature` refuses `refuse` outright and merges
    /// anything else, recording every merge's entry and exit in `log`.
    fn merging_forge(store: &TempStore, refuse: &str, log: &std::path::Path, hold: &str) -> String {
        let body = format!(
            "case \"$1\" in\n\
             merge-feature)\n\
             if [ \"$2\" = '{refuse}' ]; then echo 'refused by the gate' >&2; exit 1; fi\n\
             echo \"enter $2\" >> '{log}'\n\
             {hold}\n\
             echo \"exit $2\" >> '{log}'\n\
             echo \"Merged $2 (feature/$2) into main. Branch deleted.\" ;;\n\
             *) exit 0 ;;\n\
             esac",
            refuse = refuse,
            log = log.display(),
            hold = hold,
        );
        fake_forge(store, "merging-forge", &body).display().to_string()
    }

    #[test]
    fn one_unit_refused_does_not_stop_or_park_the_unit_beside_it() {
        let store = TempStore::new("workers-refusal-isolated");
        let release = store.dir().join("release");
        let script = format!(
            "i=0; while [ ! -e '{r}' ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done; echo '{{\"novel\": true}}'",
            r = release.display()
        );
        let mut bad = green_feature();
        bad.id = "bad".to_string();
        bad.branch_name = "feature/bad".to_string();
        bad.parallel_safe = true;
        bad.expected_touchpoints = vec!["src/bad.rs".into()];
        let (_plan, db_path) = plan_with_script_vendor(
            "workers-refusal-isolated-plan",
            &script,
            vec![bad, parallel_feature("good", &["src/good.rs"])],
        );
        let mut cfg = parallel_config(2);
        cfg.merge = true;
        cfg.max_stalls = 3;
        cfg.forge = merging_forge(&store, "bad", &store.dir().join("merges.log"), "");
        let shutdown = AtomicBool::new(false);
        let events: Mutex<Vec<ContinuousEvent>> = Mutex::new(Vec::new());
        let mut db = Database::load(&db_path).unwrap();

        std::thread::scope(|scope| {
            let _stop = StopOnDrop(&shutdown);
            let handle = scope.spawn(|| {
                run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| {
                    events.lock().unwrap().push(e.clone())
                })
            });
            wait_until(Duration::from_secs(20), || {
                events.lock().unwrap().iter().any(|e| matches!(e, ContinuousEvent::NeedsOperator { id, .. } if id == "bad"))
            });

            // `bad` has been refused and parked. `good` is still in its
            // agent round: running, claimed, not parked, not returned.
            assert!(!handle.is_finished(), "one refusal must not end the run");
            {
                let seen = events.lock().unwrap();
                assert!(events_of(&seen, returned("good")).is_empty(), "good returned early: {:?}", seen);
            }
            let mid = Database::load(&db_path).unwrap();
            assert_eq!(mid.features["good"].claimed_by.as_deref(), Some(TEST_CALLER), "good lost its claim");
            let parking = ParkingStore::at(&db_path);
            assert!(parking.get("bad").unwrap().is_some(), "the refused feature is parked");
            assert!(parking.get("good").unwrap().is_none(), "the other worker's feature must not be parked");

            std::fs::write(&release, "").unwrap();
            let _ = handle.join().expect("run_continuous must not panic");
        });

        let events = events.into_inner().unwrap();
        assert!(
            !events_of(&events, returned("good")).is_empty(),
            "good must run to the end once released: {:?}",
            events
        );
        assert!(
            !events.iter().any(|e| matches!(e, ContinuousEvent::NeedsOperator { id, .. } if id == "good")),
            "{:?}",
            events
        );
    }

    #[test]
    fn one_unit_timing_out_does_not_stop_or_park_the_unit_beside_it() {
        let store = TempStore::new("workers-timeout-isolated");
        let mut stuck = green_feature();
        stuck.id = "stuck".to_string();
        stuck.branch_name = "feature/stuck".to_string();
        stuck.parallel_safe = true;
        stuck.expected_touchpoints = vec!["src/stuck.rs".into()];
        let (_plan, db_path) = plan_with_script_vendor(
            "workers-timeout-isolated-plan",
            "echo '{\"novel\": true}'",
            vec![stuck, parallel_feature("healthy", &["src/healthy.rs"])],
        );
        let mut cfg = parallel_config(2);
        cfg.merge = true;
        cfg.max_stalls = 3;
        cfg.work_timeout = Duration::from_secs(1);
        cfg.forge = forge_that_hangs_merging_one_feature(&store, "stuck").to_str().unwrap().to_string();
        let shutdown = AtomicBool::new(false);
        let events: Mutex<Vec<ContinuousEvent>> = Mutex::new(Vec::new());
        let mut db = Database::load(&db_path).unwrap();

        std::thread::scope(|scope| {
            let _stop = StopOnDrop(&shutdown);
            let handle = scope.spawn(|| {
                run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| {
                    events.lock().unwrap().push(e.clone())
                })
            });
            wait_until(Duration::from_secs(20), || {
                events.lock().unwrap().iter().any(|e| matches!(e, ContinuousEvent::Stalled { id, .. } if id == "stuck"))
            });
            // Let the hung merge go so the drain at the end is quick.
            std::fs::write(hang_release_path(&store), "").unwrap();
            let _ = handle.join().expect("run_continuous must not panic");
        });

        let events = events.into_inner().unwrap();
        let stalled = events_of(&events, |e| matches!(e, ContinuousEvent::Stalled { id, .. } if id == "stuck"));
        let healthy = events_of(&events, dispatching("healthy"));
        assert!(
            !healthy.is_empty() && healthy[0] < stalled[0],
            "healthy runs beside the stuck unit, not after its timeout: {:?}",
            events
        );
        assert!(
            !events.iter().any(|e| matches!(e, ContinuousEvent::Stalled { id, .. } if id == "healthy")),
            "{:?}",
            events
        );
        let parking = ParkingStore::at(&db_path);
        assert!(parking.get("healthy").unwrap().is_none(), "the timeout must not park the other worker's feature");
        assert!(!events_of(&events, returned("healthy")).is_empty(), "{:?}", events);
    }

    #[test]
    fn merges_stay_one_at_a_time_however_many_workers_run() {
        let store = TempStore::new("workers-merges-serial");
        let log = store.dir().join("merges.log");
        let mut first = green_feature();
        first.id = "first".to_string();
        first.branch_name = "feature/first".to_string();
        first.parallel_safe = true;
        first.expected_touchpoints = vec!["src/first.rs".into()];
        let mut second = green_feature();
        second.id = "second".to_string();
        second.branch_name = "feature/second".to_string();
        second.parallel_safe = true;
        second.expected_touchpoints = vec!["src/second.rs".into()];
        let (_plan, db_path) =
            plan_with_script_vendor("workers-merges-serial-plan", "echo '{\"novel\": true}'", vec![first, second]);
        let mut cfg = parallel_config(2);
        cfg.merge = true;
        cfg.forge = merging_forge(&store, "none", &log, "sleep 0.4");

        let (_outcome, events) = run_collecting(&db_path, cfg);

        let lines: Vec<String> =
            std::fs::read_to_string(&log).unwrap().lines().map(str::to_string).collect();
        assert_eq!(lines.len(), 4, "both merges happened: {:?} {:?}", lines, events);
        for pair in lines.chunks(2) {
            let id = pair[0].strip_prefix("enter ").expect("an entry first");
            assert_eq!(pair[1], format!("exit {id}"), "a merge began before the last one ended: {:?}", lines);
        }
        let dispatched = events_of(&events, |e| matches!(e, ContinuousEvent::Dispatching { .. }));
        let first_return = events_of(&events, |e| returned("first")(e) || returned("second")(e))[0];
        assert!(
            dispatched.len() == 2 && dispatched[1] < first_return,
            "both units were in flight together, queued on the merge, not run one by one: {:?}",
            events
        );
    }

    #[test]
    fn a_merge_that_cannot_take_its_turn_is_queued_and_never_run_beside_another() {
        let store = TempStore::new("workers-merge-turn");
        let db_path = store.path();
        let (forge, calls) = recording_forge(&store);
        let cfg = merge_dispatch(forge, Vec::new());
        let mut db = Database::new();
        db.add_feature(green_feature());
        db.save(&db_path).unwrap();
        let busy = take_merge_turn(&db_path).expect("the turn is free");

        let stopped = std::sync::Arc::new(forge_agent::RuntimeCancel::default());
        stopped.request();
        let queued = forge_agent::with_runtime_cancel(stopped, || attempt_merge(&cfg, &db_path, "auth"));
        assert_eq!(queued, Err(DispatchOutcome::MergeQueued));
        assert!(merge_calls(&calls).is_empty(), "no merge may run while another holds the turn");

        let other_plan = store.dir().join("other-plan");
        assert!(take_merge_turn(&other_plan).is_some(), "another plan's merges are not queued behind this one");
        drop(busy);
        assert!(take_merge_turn(&db_path).is_some(), "the turn comes back when its holder lets go");
    }

    // --- Selecting a wave: `pick_wave` ---

    fn wave_of(db_path: &std::path::Path, db: &Database, free: usize, running: &[&str], held: &[&str]) -> Vec<String> {
        let execs = ExecutionStore::at(db_path);
        let parking = ParkingStore::at(db_path);
        let running: Vec<String> = running.iter().map(|s| s.to_string()).collect();
        let held: HashSet<String> = held.iter().map(|s| s.to_string()).collect();
        let none = HashMap::new();
        let no_retries = HashMap::new();
        let mut picked = pick_wave(
            db,
            &PickCtx {
                caller: TEST_CALLER,
                now: now_secs(),
                needs_operator: &none,
                retry_state: &no_retries,
                execs: &execs,
                parking: &parking,
                held: &held,
                running: &running,
            },
            free,
        );
        picked.sort();
        picked
    }

    fn wave_plan(name: &str, features: Vec<Feature>) -> (TempStore, std::path::PathBuf, Database) {
        let store = TempStore::new(name);
        let db_path = store.path();
        let mut db = Database::new();
        for feature in features {
            db.add_feature(feature);
        }
        db.save(&db_path).unwrap();
        (store, db_path, db)
    }

    #[test]
    fn a_wave_holds_every_disjoint_feature_up_to_the_free_slots() {
        let (_s, p, db) = wave_plan(
            "wave-disjoint",
            vec![
                parallel_feature("a", &["src/a.rs"]),
                parallel_feature("b", &["src/b.rs"]),
                parallel_feature("c", &["src/c.rs"]),
            ],
        );
        assert_eq!(wave_of(&p, &db, 2, &[], &[]).len(), 2);
        assert_eq!(wave_of(&p, &db, 3, &[], &[]), vec!["a", "b", "c"]);
        assert_eq!(wave_of(&p, &db, 1, &[], &[]).len(), 1);
        assert!(wave_of(&p, &db, 0, &[], &[]).is_empty());
    }

    #[test]
    fn a_wave_never_holds_two_features_whose_touchpoints_overlap() {
        let (_s, p, db) = wave_plan(
            "wave-overlap",
            vec![
                parallel_feature("a", &["src/shared.rs"]),
                parallel_feature("b", &["src/shared.rs"]),
                parallel_feature("c", &["src/"]),
            ],
        );
        assert_eq!(wave_of(&p, &db, 3, &[], &[]).len(), 1, "a directory covers the files under it");
    }

    #[test]
    fn beside_a_running_unit_only_a_declared_parallel_safe_disjoint_feature_starts() {
        let mut blind = parallel_feature("blind", &[]);
        blind.parallel_safe = true;
        let mut solo = parallel_feature("solo", &["src/solo.rs"]);
        solo.parallel_safe = false;
        let (_s, p, db) = wave_plan("wave-alone", vec![blind, solo, parallel_feature("c", &["src/c.rs"])]);
        assert!(
            wave_of(&p, &db, 3, &["c"], &[]).is_empty(),
            "an undeclared feature and a feature that is not parallel-safe wait for the running unit"
        );
    }

    #[test]
    fn a_wave_is_held_against_the_units_already_running() {
        let (_s, p, mut db) = wave_plan(
            "wave-running",
            vec![
                parallel_feature("running", &["src/running.rs"]),
                parallel_feature("clash", &["src/running.rs"]),
                parallel_feature("free", &["src/free.rs"]),
            ],
        );
        claim_feature(&mut db, "running", TEST_CALLER, now_secs());
        assert_eq!(
            wave_of(&p, &db, 1, &["running"], &[]),
            vec!["free"],
            "a feature clashing with a running one is passed over for one that does not"
        );
        assert_eq!(wave_of(&p, &db, 2, &["running"], &["free"]), Vec::<String>::new());
    }

    #[test]
    fn a_feature_this_run_holds_or_another_agent_claims_is_never_picked() {
        let mut theirs = parallel_feature("theirs", &["src/theirs.rs"]);
        theirs.claimed_by = Some("someone-else".to_string());
        theirs.claimed_at = Some(now_secs());
        let (_s, p, db) = wave_plan(
            "wave-held",
            vec![parallel_feature("mine", &["src/mine.rs"]), theirs, parallel_feature("other", &["src/other.rs"])],
        );
        assert_eq!(wave_of(&p, &db, 3, &[], &[]), vec!["mine", "other"]);
        assert_eq!(wave_of(&p, &db, 3, &[], &["mine"]), vec!["other"]);
    }

    #[test]
    fn a_feature_this_run_parked_is_not_picked() {
        let (_s, p, db) = wave_plan(
            "wave-parked",
            vec![parallel_feature("a", &["src/a.rs"]), parallel_feature("b", &["src/b.rs"])],
        );
        let execs = ExecutionStore::at(&p);
        let parking = ParkingStore::at(&p);
        let mut needs_operator = HashMap::new();
        needs_operator.insert("a".to_string(), "no progress".to_string());
        let held = HashSet::new();
        let no_retries = HashMap::new();
        let picked = pick_wave(
            &db,
            &PickCtx {
                caller: TEST_CALLER,
                now: now_secs(),
                needs_operator: &needs_operator,
                retry_state: &no_retries,
                execs: &execs,
                parking: &parking,
                held: &held,
                running: &[],
            },
            2,
        );
        assert_eq!(picked, vec!["b".to_string()]);
    }

    #[test]
    fn workers_above_one_refuse_a_shared_cargo_target_dir_and_a_shared_checkout() {
        let dir = std::ffi::OsStr::new("/tmp/shared-target");
        assert!(workers_refusal(2, true, Some(dir)).unwrap().contains("CARGO_TARGET_DIR"));
        assert!(workers_refusal(1, true, Some(dir)).is_none(), "one worker never shares it");
        assert!(workers_refusal(3, true, None).is_none());
        assert!(workers_refusal(3, true, Some(std::ffi::OsStr::new(""))).is_none());
        assert!(workers_refusal(2, false, None).unwrap().contains("--no-worktree"));
        assert!(workers_refusal(1, false, None).is_none(), "one worker may work in place");
    }
