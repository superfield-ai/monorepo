    // --- `workctl run --workers N`: several units of work at once ---

    /// A ready-to-work feature that may run beside others, declaring
    /// `touchpoints`.
    fn parallel_feature(id: &str, touchpoints: &[&str]) -> Feature {
        let mut feature = ready_to_work_feature();
        feature.id = id.to_string();
        feature.branch_name = format!("feature/{id}");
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
        merging_forge_refusing_after(store, refuse, ":", log, hold)
    }

    /// [`merging_forge`], running the shell `before_refusal` just before it
    /// refuses `refuse`.
    fn merging_forge_refusing_after(
        store: &TempStore,
        refuse: &str,
        before_refusal: &str,
        log: &std::path::Path,
        hold: &str,
    ) -> String {
        let body = format!(
            "case \"$1\" in\n\
             merge-feature)\n\
             if [ \"$2\" = '{refuse}' ]; then {before_refusal}; echo 'refused by the gate' >&2; exit 1; fi\n\
             echo \"enter $2\" >> '{log}'\n\
             {hold}\n\
             echo \"exit $2\" >> '{log}'\n\
             echo \"Merged $2 (feature/$2) into main. Branch deleted.\" ;;\n\
             *) exit 0 ;;\n\
             esac",
            refuse = refuse,
            before_refusal = before_refusal,
            log = log.display(),
            hold = hold,
        );
        fake_forge(store, "merging-forge", &body).display().to_string()
    }

    #[test]
    fn one_unit_refused_does_not_stop_or_park_the_unit_beside_it() {
        let store = TempStore::new("workers-refusal-isolated");
        let release = store.dir().join("release");
        // `good`'s vendor marks its start, which comes after its claim is
        // saved. `bad`'s refusal waits for that mark, so the refusal always
        // lands beside a claimed, running `good`. Without the wait a loaded
        // host (a slow `ps` in the execution-store claim, a slow plan save)
        // let the refusal land before `good` was claimed at all.
        let started = store.dir().join("good-started");
        let script = format!(
            "touch '{s}'; i=0; while [ ! -e '{r}' ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done; echo '{{\"novel\": true}}'",
            s = started.display(),
            r = release.display()
        );
        let mut bad = green_feature();
        bad.id = "bad".to_string();
        bad.branch_name = "feature/bad".to_string();
        bad.expected_touchpoints = vec!["src/bad.rs".into()];
        let (_plan, db_path) = plan_with_script_vendor(
            "workers-refusal-isolated-plan",
            &script,
            vec![bad, parallel_feature("good", &["src/good.rs"])],
        );
        let mut cfg = parallel_config(2);
        cfg.merge = true;
        cfg.max_stalls = 3;
        let wait_for_good = format!(
            "i=0; while [ ! -e '{s}' ] && [ $i -lt 200 ]; do sleep 0.1; i=$((i+1)); done",
            s = started.display()
        );
        cfg.forge = merging_forge_refusing_after(&store, "bad", &wait_for_good, &store.dir().join("merges.log"), "");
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
            // `NeedsOperator` is reported before the park is written, so
            // the wait is for both.
            wait_until(Duration::from_secs(30), || {
                events.lock().unwrap().iter().any(|e| matches!(e, ContinuousEvent::NeedsOperator { id, .. } if id == "bad"))
                    && ParkingStore::at(&db_path).get("bad").ok().flatten().is_some()
            });

            // `bad` has been refused and parked. `good` is still in its
            // agent round: running, claimed, not parked, not returned. The
            // refusal's claim release runs just after the park, with no event
            // to wait on, so the claim is watched for a while rather than
            // read once.
            let watch = std::time::Instant::now();
            while watch.elapsed() < Duration::from_secs(2) {
                let mid = Database::load(&db_path).unwrap();
                assert_eq!(mid.features["good"].claimed_by.as_deref(), Some(TEST_CALLER), "good lost its claim");
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(!handle.is_finished(), "one refusal must not end the run");
            {
                let seen = events.lock().unwrap();
                assert!(events_of(&seen, returned("good")).is_empty(), "good returned early: {:?}", seen);
            }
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
        first.expected_touchpoints = vec!["src/first.rs".into()];
        let mut second = green_feature();
        second.id = "second".to_string();
        second.branch_name = "feature/second".to_string();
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
        wave_stacking(db_path, db, free, running, held, 0)
    }

    fn wave_stacking(
        db_path: &std::path::Path,
        db: &Database,
        free: usize,
        running: &[&str],
        held: &[&str],
        stack_depth: usize,
    ) -> Vec<String> {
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
                db_path,
                stack_depth,
            },
            free,
        )
        .chosen;
        picked.sort();
        picked
    }

    /// [`wave_plan`] for a database built by hand, groups and all.
    fn wave_plan_from(name: &str, db: Database) -> (TempStore, std::path::PathBuf, Database) {
        let store = TempStore::new(name);
        let db_path = store.path();
        db.save(&db_path).unwrap();
        (store, db_path, db)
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

    /// The pick a forgectl wave no longer refuses, held back by workctl's own
    /// policy: two features in one group that overlap at a path. forgectl
    /// offers both; `pick_wave` starts only the first and records a SKIP for
    /// the second naming the shared path. Defeat target: compare against a
    /// snapshot taken before the wave instead of `occupied` and both start.
    #[test]
    fn pick_wave_starts_only_the_first_of_an_overlapping_same_group_pair() {
        let mut db = Database::new();
        db.add_feature(parallel_feature("a", &["src/lib.rs"]));
        db.add_feature(parallel_feature("b", &["src/lib.rs"]));
        db.add_group_simple("g", "one group");
        let g = db.groups.get_mut("g").unwrap();
        g.children.push(forge_core::GroupChild::Feature("a".to_string()));
        g.children.push(forge_core::GroupChild::Feature("b".to_string()));
        let (_s, p, db) = wave_plan_from("wave-same-group-overlap", db);
        assert_eq!(
            forge_core::select_batch(&db.features, &db.gated(), &[], Some(TEST_CALLER), now_secs(), 1),
            vec!["a".to_string(), "b".to_string()],
            "forgectl offers both: it reports overlaps, it does not refuse them"
        );
        let execs = ExecutionStore::at(&p);
        let parking = ParkingStore::at(&p);
        let none = HashMap::new();
        let no_retries = HashMap::new();
        let held = HashSet::new();
        let wave = pick_wave(
            &db,
            &PickCtx {
                caller: TEST_CALLER,
                now: now_secs(),
                needs_operator: &none,
                retry_state: &no_retries,
                execs: &execs,
                parking: &parking,
                held: &held,
                running: &[],
                db_path: &p,
                stack_depth: 0,
            },
            2,
        );
        assert_eq!(wave.chosen, vec!["a".to_string()]);
        assert_eq!(wave.held_back.len(), 1, "{:?}", wave.held_back);
        assert_eq!(wave.held_back[0].0, "b");
        assert!(
            wave.held_back[0].1.contains("a") && wave.held_back[0].1.contains("src/lib.rs"),
            "the SKIP names the overlap and the shared path: {}",
            wave.held_back[0].1
        );
    }

    /// `fits_beside_running` under the owner decisions of 12 November 2026:
    /// a same-group feature with disjoint touchpoints may start beside a
    /// running one; an overlapping one and an undeclared one still may not.
    #[test]
    fn fits_beside_running_accepts_a_disjoint_same_group_feature_and_refuses_overlap_and_blind() {
        let mut db = Database::new();
        db.add_feature(parallel_feature("running", &["src/running.rs"]));
        db.add_feature(parallel_feature("sibling", &["src/sibling.rs"]));
        db.add_feature(parallel_feature("clash", &["src/running.rs"]));
        db.add_feature(parallel_feature("blind", &[]));
        db.add_group_simple("g", "one group");
        let g = db.groups.get_mut("g").unwrap();
        for id in ["running", "sibling", "clash", "blind"] {
            g.children.push(forge_core::GroupChild::Feature(id.to_string()));
        }
        let running = vec!["running".to_string()];
        assert!(fits_beside_running(&db, "sibling", &running), "a shared group orders nothing");
        assert!(!fits_beside_running(&db, "clash", &running));
        assert!(beside_running_refusal(&db, "clash", &running).unwrap().contains("src/running.rs"));
        assert!(!fits_beside_running(&db, "blind", &running));
        assert!(beside_running_refusal(&db, "blind", &running)
            .unwrap()
            .contains("no expected_touchpoints"));
    }

    /// The `workctl loop --parallel` top-up applies the same policy to its
    /// `select_batch` picks: an overlapping pair in one group, both offered
    /// by forgectl, tops the batch up with neither the second nor anything
    /// that overlaps the batch, and names what it held back.
    #[test]
    fn the_loop_top_up_refuses_an_overlapping_pair() {
        let mut db = Database::new();
        db.add_feature(parallel_feature("a", &["src/lib.rs"]));
        db.add_feature(parallel_feature("b", &["src/lib.rs"]));
        db.add_feature(parallel_feature("c", &["src/c.rs"]));
        db.add_group_simple("g", "one group");
        let g = db.groups.get_mut("g").unwrap();
        for id in ["a", "b", "c"] {
            g.children.push(forge_core::GroupChild::Feature(id.to_string()));
        }
        let wave = db.select_batch_with_skips(Some(TEST_CALLER), now_secs(), 2);
        assert_eq!(wave.picks, vec!["a".to_string(), "b".to_string(), "c".to_string()]);
        let mut batch = vec!["a".to_string()];
        let mut finished = Vec::new();
        let held = loop_top_up(&db, wave, 3, &mut batch, &mut finished, &|_| false, &|_, _| false);
        assert_eq!(batch, vec!["a".to_string(), "c".to_string()]);
        assert!(finished.is_empty());
        assert_eq!(held.len(), 1, "{held:?}");
        assert_eq!(held[0].0, "b");
        assert!(held[0].1.contains("src/lib.rs"), "{}", held[0].1);

        // A pick whose files meet another caller's live claim is held back
        // too, though forgectl now offers it: the loop behaves as it did.
        let theirs = db.features.get_mut("c").unwrap();
        theirs.claimed_by = Some("someone-else".to_string());
        theirs.claimed_at = Some(now_secs());
        db.add_feature(parallel_feature("d", &["src/c.rs"]));
        db.groups.get_mut("g").unwrap().children.push(forge_core::GroupChild::Feature("d".to_string()));
        let wave = db.select_batch_with_skips(Some(TEST_CALLER), now_secs(), 2);
        assert!(wave.picks.contains(&"d".to_string()), "forgectl offers it: {:?}", wave.picks);
        let mut batch = vec!["a".to_string()];
        let mut finished = Vec::new();
        let held = loop_top_up(&db, wave, 3, &mut batch, &mut finished, &|_| false, &|_, _| false);
        assert!(!batch.contains(&"d".to_string()), "{batch:?}");
        assert!(
            held.iter().any(|(id, why)| id == "d" && why.contains("claimed") && why.contains("src/c.rs")),
            "{held:?}"
        );
    }

    /// `pick_wave` keeps a pick off another caller's claimed files, off
    /// forgectl's report, as forgectl's selector used to.
    #[test]
    fn pick_wave_holds_back_a_pick_overlapping_another_callers_claim() {
        let mut theirs = parallel_feature("theirs", &["src/shared.rs"]);
        theirs.claimed_by = Some("someone-else".to_string());
        theirs.claimed_at = Some(now_secs());
        let (_s, p, db) = wave_plan(
            "wave-claimed-overlap",
            vec![theirs, parallel_feature("clash", &["src/shared.rs"]), parallel_feature("free", &["src/free.rs"])],
        );
        assert_eq!(wave_of(&p, &db, 3, &[], &[]), vec!["free".to_string()]);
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
    fn beside_a_running_unit_only_a_declared_disjoint_feature_starts() {
        let blind = parallel_feature("blind", &[]);
        let clash = parallel_feature("clash", &["src/c.rs"]);
        let solo = parallel_feature("solo", &["src/solo.rs"]);
        let (_s, p, db) = wave_plan(
            "wave-alone",
            vec![blind, clash, solo, parallel_feature("c", &["src/c.rs"])],
        );
        assert_eq!(
            wave_of(&p, &db, 3, &["c"], &[]),
            vec!["solo".to_string()],
            "an undeclared feature and an overlapping one wait for the running unit"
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
                db_path: &p,
                stack_depth: 0,
            },
            2,
        )
        .chosen;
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
