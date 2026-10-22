    // Split out of tests/continuous.rs to keep it under ctl's 2000-line
    // navigation ceiling (ctl/tests/source_layout.rs). Same `mod tests`.

    // --- `ctl-vendor-breaker-operator-controls`: every vendor out, and the
    // two stores the loop stands on ---

    /// A vendor that always fails the way a reachable-but-refusing provider
    /// does, plus the policy spec that opens its breaker on the first
    /// failure and keeps it open past any test's lifetime.
    const ALL_OUT_SPEC: &str = "!failover-after=1;open=600;open-cap=600;backoff=0,down";

    fn failing_vendor(db: &mut Database, id: &str) {
        db.vendor_register(
            id,
            "sh",
            vec!["-c".to_string(), "echo 'connection reset by peer' >&2; exit 1".to_string()],
            PromptDelivery::Stdin,
            VendorOutput::Text,
            None,
        )
        .unwrap();
    }

    /// Open `vendor_id`'s breaker for an hour, as a real outage leaves it.
    fn open_the_breaker(db_path: &std::path::Path, vendor_id: &str) -> u64 {
        let policy = forge_agent::breaker::BreakerPolicy {
            failover_after: 1,
            open_secs: 3_600,
            open_cap_secs: 3_600,
            ..Default::default()
        };
        let mut breaker = forge_agent::breaker::CircuitBreaker::default();
        breaker.record_failure(vendor_id, forge_agent::breaker::FailureClass::Transport, now_secs(), &policy);
        vendor_policy::BreakerStore::at(db_path).save(&breaker).unwrap();
        breaker.state(vendor_id).open_until
    }

    /// Criterion 3, from the top of the cycle: with the only vendor's
    /// breaker already open, a ready feature is never selected, never
    /// claimed and never parked — the loop waits for the breaker instead.
    #[test]
    fn every_vendor_open_pauses_dispatch_and_parks_no_feature() {
        let (_store, db_path) = bootstrapped_store("cont-vendors-out-pause");
        let mut db = Database::load(&db_path).unwrap();
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();
        let open_until = open_the_breaker(&db_path, "v");

        let shutdown = AtomicBool::new(false);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let mut cfg = base_continuous_config("v");
        cfg.max_idle = Some(2);
        let mut db = Database::load(&db_path).unwrap();
        let outcome = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| events.push(e.clone()));

        assert!(outcome.succeeded(), "a waiting loop is not a failing one: exit {}", outcome.exit_code());
        let paused: Vec<&ContinuousEvent> = events
            .iter()
            .filter(|e| matches!(e, ContinuousEvent::VendorsExhausted { .. }))
            .collect();
        assert!(!paused.is_empty(), "the loop must say why it is not dispatching: {events:?}");
        assert!(
            matches!(paused[0], ContinuousEvent::VendorsExhausted { next_eligible_at, .. } if *next_eligible_at == open_until),
            "the wait is the breaker's own next-eligible time: {:?} vs {}",
            paused[0],
            open_until
        );
        assert!(
            !events.iter().any(|e| matches!(e, ContinuousEvent::Dispatching { .. })),
            "no feature may be dispatched while every vendor is out: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, ContinuousEvent::Parked { .. } | ContinuousEvent::NeedsOperator { .. })),
            "the vendors are out; the feature is fine: {events:?}"
        );
        assert!(ParkingStore::at(&db_path).all().unwrap().is_empty(), "nothing parked");
        assert_eq!(
            Database::load(&db_path).unwrap().features["auth"].claimed_by, None,
            "a feature that was never dispatched was never claimed"
        );
    }

    /// Criterion 3 and the defeat run, from the other direction: the round
    /// itself is what empties the policy. The vendor fails, its breaker
    /// opens mid-round, and the dispatch comes back `VendorExhausted` — the
    /// path that used to park the feature as `vendor-exhausted`. Restoring
    /// that park fails this test.
    #[test]
    fn a_round_that_empties_the_policy_parks_nothing_and_blames_no_feature() {
        let (_store, db_path) = bootstrapped_store("cont-vendors-out-midround");
        let mut db = Database::load(&db_path).unwrap();
        failing_vendor(&mut db, "down");
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();

        let shutdown = AtomicBool::new(false);
        let mut events: Vec<ContinuousEvent> = Vec::new();
        let mut cfg = base_continuous_config(ALL_OUT_SPEC);
        // One unit of work: the round that opens the breaker. The cycle
        // after it stops on the limit, so what this test reads is exactly
        // what the dispatch's own outcome did.
        cfg.limit = Some(1);
        cfg.max_stalls = 1;
        let mut db = Database::load(&db_path).unwrap();
        let outcome = run_continuous(&mut db, &db_path, cfg, TEST_CALLER, &shutdown, |e| events.push(e.clone()));

        assert!(
            events.iter().any(|e| matches!(e, ContinuousEvent::Dispatching { id } if id == "auth")),
            "the round must actually have run for this test to mean anything: {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, ContinuousEvent::VendorsExhausted { .. })),
            "an emptied policy is reported as the vendors' problem: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, ContinuousEvent::Parked { .. })),
            "no park: a park is a statement about a feature, and the feature is fine: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, ContinuousEvent::NeedsOperator { .. } | ContinuousEvent::NoProgress { .. })),
            "an outage is not a stall and needs no operator: {events:?}"
        );
        assert_eq!(
            ParkingStore::at(&db_path).all().unwrap(),
            Vec::new(),
            "the parking store is where the 22 October recovery went wrong; it must stay empty"
        );
        assert!(outcome.succeeded(), "exit {}", outcome.exit_code());
        assert!(
            vendor_policy::policy_exhausted_until(&db_path, ALL_OUT_SPEC, now_secs()).is_some(),
            "the breaker did open — otherwise this test proves nothing"
        );
    }

    /// Criterion 1's second half: a running loop picks up `workctl vendor
    /// breaker reset` on its next recheck, with no restart.
    #[test]
    fn a_breaker_reset_under_a_running_loop_is_honoured_on_the_next_recheck() {
        let (_store, db_path) = bootstrapped_store("cont-breaker-reset-live");
        let mut db = Database::load(&db_path).unwrap();
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();
        open_the_breaker(&db_path, "v");

        let shutdown = AtomicBool::new(false);
        let events: Mutex<Vec<ContinuousEvent>> = Mutex::new(Vec::new());
        let mut cfg = base_continuous_config("v");
        cfg.limit = Some(1);
        let mut db = Database::load(&db_path).unwrap();

        std::thread::scope(|scope| {
            let shutdown_ref = &shutdown;
            let events_ref = &events;
            let db_path_ref = &db_path;
            let handle = scope.spawn(move || {
                run_continuous(&mut db, db_path_ref, cfg, TEST_CALLER, shutdown_ref, |e| {
                    events_ref.lock().unwrap().push(e.clone())
                })
            });

            wait_until(Duration::from_secs(5), || {
                events_ref
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, ContinuousEvent::VendorsExhausted { .. }))
            });
            assert!(
                !events_ref
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, ContinuousEvent::Dispatching { .. })),
                "nothing may dispatch before the reset"
            );

            // What `workctl vendor breaker reset v` does, from another
            // process, while this loop sleeps between rechecks.
            assert!(vendor_policy::BreakerStore::at(db_path_ref).reset("v").unwrap().is_some());

            wait_until(Duration::from_secs(5), || {
                events_ref
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, ContinuousEvent::Dispatching { id } if id == "auth"))
            });
            shutdown_ref.store(true, Ordering::SeqCst);
            let _ = handle.join().expect("run_continuous must not panic");
        });

        let events = events.into_inner().unwrap();
        let dispatched = events
            .iter()
            .position(|e| matches!(e, ContinuousEvent::Dispatching { .. }))
            .expect("dispatched after the reset");
        let paused = events
            .iter()
            .position(|e| matches!(e, ContinuousEvent::VendorsExhausted { .. }))
            .expect("paused before the reset");
        assert!(paused < dispatched, "the pause came first, the reset released it: {events:?}");
    }

    /// Criterion 4, under a running loop: the breaker file is corrupted
    /// while the loop is idling, and the loop stops with an engineering
    /// error naming that file. Nothing is parked and nothing is marked
    /// needs-operator — on 22 October a file like this made every unit fail
    /// and twelve features were marked needs-operator as spins for it.
    #[test]
    fn a_breaker_file_that_cannot_be_read_stops_the_runner_and_names_it() {
        let (_store, db_path) = bootstrapped_store("cont-breaker-corrupt-live");
        let breaker_path = vendor_policy::BreakerStore::at(&db_path).data_path().to_path_buf();
        let stop = stop_on_corrupt_sidecar(&db_path, &breaker_path);
        assert!(stop.contains(&breaker_path.display().to_string()), "the file is named: {stop}");
        assert!(stop.contains("vendor breaker"), "and said which store it is: {stop}");
    }

    /// The same for the parking store: the file that says why features wait
    /// is not a file to guess at.
    #[test]
    fn a_parking_file_that_cannot_be_read_stops_the_runner_and_names_it() {
        let (_store, db_path) = bootstrapped_store("cont-parking-corrupt-live");
        let parking_path = ParkingStore::at(&db_path).data_path().to_path_buf();
        let stop = stop_on_corrupt_sidecar(&db_path, &parking_path);
        assert!(stop.contains(&parking_path.display().to_string()), "the file is named: {stop}");
        assert!(stop.contains("parking"), "and said which store it is: {stop}");
    }

    /// Start a loop on a store with one ready feature, corrupt `sidecar`
    /// under it, and return the engineering reason it stopped with. Fails
    /// the test if the loop keeps running, parks anything, or exits 0.
    ///
    /// The loop is held in its vendors-are-out pause for the duration: a
    /// feature is ready, so there is something it could park, and no round
    /// runs, so nothing of the loop's own rewrites the file this corrupts
    /// before the next cycle reads it.
    fn stop_on_corrupt_sidecar(db_path: &std::path::Path, sidecar: &std::path::Path) -> String {
        let mut db = Database::load(db_path).unwrap();
        db.add_feature(ready_to_work_feature());
        db.save(db_path).unwrap();
        open_the_breaker(db_path, "v");

        let shutdown = AtomicBool::new(false);
        let events: Mutex<Vec<ContinuousEvent>> = Mutex::new(Vec::new());
        let cfg = base_continuous_config("v");
        let mut db = Database::load(db_path).unwrap();

        let (reason, outcome) = std::thread::scope(|scope| {
            let shutdown_ref = &shutdown;
            let events_ref = &events;
            let handle = scope.spawn(move || {
                run_continuous(&mut db, db_path, cfg, TEST_CALLER, shutdown_ref, |e| {
                    events_ref.lock().unwrap().push(e.clone())
                })
            });
            // Let the loop get going first, so this is a corruption *under a
            // running loop* and not a store that was never readable.
            wait_until(Duration::from_secs(5), || {
                !events_ref.lock().unwrap().is_empty()
            });
            std::fs::write(sidecar, "{ not the store schema at all").unwrap();

            // The loop ends on its own: no shutdown flag is ever set here.
            let outcome = handle.join().expect("run_continuous must not panic");
            let reason = events_ref
                .lock()
                .unwrap()
                .iter()
                .find_map(|e| match e {
                    ContinuousEvent::EngineeringStop { reason } => Some(reason.clone()),
                    _ => None,
                })
                .expect("the loop must stop with an engineering error");
            (reason, outcome)
        });

        assert_eq!(
            outcome.exit_code(),
            forge_core::exit::EXIT_FAILED,
            "a store this harness wrote and cannot read is a failure, not a refusal"
        );
        let events = events.into_inner().unwrap();
        assert!(
            !events.iter().any(|e| matches!(e, ContinuousEvent::Parked { .. } | ContinuousEvent::NeedsOperator { .. })),
            "nothing is parked for a fault in a file: {events:?}"
        );
        assert!(reason.contains("Nothing was parked"), "{reason}");
        reason
    }

    /// Criterion 2 under a running loop: the loop marks a feature
    /// needs-operator and parks it, an operator runs `workctl unpark`, and
    /// the same process admits the feature again on its next cycle rather
    /// than only after a restart.
    #[test]
    fn an_operator_unpark_is_honoured_by_a_running_loop() {
        let (_store, db_path) = bootstrapped_store("cont-unpark-live");
        let mut db = Database::load(&db_path).unwrap();
        db.add_feature(ready_to_work_feature());
        db.save(&db_path).unwrap();

        let shutdown = AtomicBool::new(false);
        let events: Mutex<Vec<ContinuousEvent>> = Mutex::new(Vec::new());
        let mut cfg = base_continuous_config("v");
        // The echo vendor answers, the round completes, and nothing the
        // forge can observe moves: one no-progress attempt is enough to
        // park it as a spin and mark it needs-operator.
        cfg.max_stalls = 1;
        // The abandoned attempt's own durable cooldown is a separate
        // exclusion from the park (`workctl-resumable-workers` criterion 5)
        // and this test is not about it: zero, so what is left holding the
        // feature back is exactly the parked record and this process's
        // memory of it.
        cfg.cooldown = Duration::ZERO;
        let mut db = Database::load(&db_path).unwrap();

        std::thread::scope(|scope| {
            let shutdown_ref = &shutdown;
            let events_ref = &events;
            let db_path_ref = &db_path;
            let handle = scope.spawn(move || {
                run_continuous(&mut db, db_path_ref, cfg, TEST_CALLER, shutdown_ref, |e| {
                    events_ref.lock().unwrap().push(e.clone())
                })
            });

            wait_until(Duration::from_secs(10), || {
                events_ref
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e, ContinuousEvent::Parked { id, .. } if id == "auth"))
            });
            let dispatches_before = events_ref
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, ContinuousEvent::Dispatching { .. }))
                .count();

            // The operator's command, against the same store, from outside
            // the loop — exactly as a second process runs it.
            assert_eq!(crate::execute_unpark(db_path_ref, None, &["auth".to_string()]).exit_code(), 0);

            // The loop notices the record is gone...
            let start = std::time::Instant::now();
            while !events_ref
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, ContinuousEvent::Unparked { id } if id == "auth"))
            {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "the released record was never noticed: {:?}",
                    events_ref.lock().unwrap()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            // ...and the feature is back in its own selection, without this
            // process having been restarted.
            let start = std::time::Instant::now();
            while events_ref
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, ContinuousEvent::Dispatching { .. }))
                .count()
                <= dispatches_before
            {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "the unparked feature was never dispatched again: {:?}",
                    events_ref.lock().unwrap()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            shutdown_ref.store(true, Ordering::SeqCst);
            let _ = handle.join().expect("run_continuous must not panic");
        });
    }
