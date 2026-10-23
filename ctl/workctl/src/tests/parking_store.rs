    use super::*;

    fn scratch_db_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("workctl-parking-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("plan")
    }

    fn park(store: &ParkingStore, reason: ParkReason, fp: &str, now: u64) -> ParkedRecord {
        store
            .park(
                "auth",
                Some("exec-1".to_string()),
                reason,
                fp.to_string(),
                now,
                reason.default_policy(30, 900),
                Some("log:/tmp/auth.log".to_string()),
            )
            .unwrap()
    }

    // --- Record contents, per refusal kind ---

    #[test]
    fn a_parked_record_carries_every_field_the_criterion_names() {
        let db_path = scratch_db_path("fields");
        let store = ParkingStore::at(&db_path);
        let fp = fingerprint(&["auth", "policy-denied", "exit : flowd denied gate"]);
        let written = park(&store, ParkReason::PolicyDenied, &fp, 1_000);

        // Read back through a brand new handle, as a restarted process would.
        let read = ParkingStore::at(&db_path).get("auth").unwrap().expect("persisted");
        assert_eq!(read, written);
        assert_eq!(read.feature_id, "auth");
        assert_eq!(read.exec_id.as_deref(), Some("exec-1"));
        assert_eq!(read.reason, ParkReason::PolicyDenied);
        assert_eq!(read.fingerprint, fp);
        assert_eq!(read.last_attempt_at, 1_000);
        assert_eq!(read.first_parked_at, 1_000);
        assert_eq!(read.attempts, 1);
        assert_eq!(read.retry_policy, RetryPolicy::AwaitPolicyRevision { probe_secs: 900 });
        assert_eq!(read.evidence.as_deref(), Some("log:/tmp/auth.log"));
    }

    #[test]
    fn busy_gets_a_bounded_jittered_backoff_that_grows_with_attempts() {
        let db_path = scratch_db_path("busy");
        let store = ParkingStore::at(&db_path);
        let fp = fingerprint(&["auth", "busy"]);
        let first = park(&store, ParkReason::Busy, &fp, 1_000);
        assert_eq!(first.retry_policy, RetryPolicy::Backoff { base_secs: 30, cap_secs: 480 });
        // Attempt 1: full delay 30s, jitter in [0, 15] -> retry in [15, 30].
        let wait1 = first.retry_after() - 1_000;
        assert!((15..=30).contains(&wait1), "wait1 = {wait1}");
        assert_eq!(first.resume_trigger(1_000, &fp), None, "parked at once");
        assert_eq!(first.resume_trigger(1_000 + wait1, &fp), Some(ResumeTrigger::BackoffElapsed));

        // Same fingerprint again: attempt 2 doubles the base, keeps first_parked_at.
        let second = park(&store, ParkReason::Busy, &fp, 2_000);
        assert_eq!(second.attempts, 2);
        assert_eq!(second.first_parked_at, 1_000);
        assert_eq!(second.last_attempt_at, 2_000);
        let wait2 = second.retry_after() - 2_000;
        assert!((30..=60).contains(&wait2), "wait2 = {wait2}");

        // Bounded: many attempts never exceed the cap.
        let mut last = second;
        for n in 3..=12 {
            last = park(&store, ParkReason::Busy, &fp, 10_000 + n);
        }
        let wait_capped = last.retry_after() - last.last_attempt_at;
        assert!(wait_capped <= 480, "capped: {wait_capped}");
        assert!(wait_capped >= 240, "jitter stays within half the delay: {wait_capped}");
    }

    #[test]
    fn policy_denied_resumes_on_a_policy_revision_or_the_periodic_probe() {
        let db_path = scratch_db_path("policy");
        let store = ParkingStore::at(&db_path);
        let fp = fingerprint(&["auth", "policy-denied", "rev-1"]);
        let r = park(&store, ParkReason::PolicyDenied, &fp, 1_000);
        assert_eq!(r.retry_policy, RetryPolicy::AwaitPolicyRevision { probe_secs: 900 });
        assert_eq!(r.resume_trigger(1_899, &fp), None, "unchanged policy: still parked");
        assert_eq!(r.resume_trigger(1_900, &fp), Some(ResumeTrigger::ProbeDue), "bounded probe");
        let revised = fingerprint(&["auth", "policy-denied", "rev-2"]);
        assert_eq!(
            r.resume_trigger(1_001, &revised),
            Some(ResumeTrigger::InputsChanged),
            "a revision resumes at once"
        );
    }

    #[test]
    fn invalid_spec_resumes_on_a_spec_revision_or_the_periodic_probe() {
        let db_path = scratch_db_path("spec");
        let store = ParkingStore::at(&db_path);
        let fp = fingerprint(&["auth", "invalid-spec", "spec-v1"]);
        let r = park(&store, ParkReason::InvalidSpec, &fp, 1_000);
        assert_eq!(r.retry_policy, RetryPolicy::AwaitSpecRevision { probe_secs: 900 });
        assert_eq!(r.resume_trigger(1_500, &fp), None);
        assert_eq!(r.resume_trigger(1_900, &fp), Some(ResumeTrigger::ProbeDue));
        let revised = fingerprint(&["auth", "invalid-spec", "spec-v2"]);
        assert_eq!(r.resume_trigger(1_001, &revised), Some(ResumeTrigger::InputsChanged));
    }

    #[test]
    fn spin_resumes_on_changed_inputs_or_operator_release() {
        let db_path = scratch_db_path("spin");
        let store = ParkingStore::at(&db_path);
        let fp = fingerprint(&["auth", "spin", "inputs-v1"]);
        let r = park(&store, ParkReason::Spin, &fp, 1_000);
        assert_eq!(r.retry_policy, RetryPolicy::AwaitInputsOrOperator { probe_secs: 900 });
        assert_eq!(r.resume_trigger(1_100, &fp), None);
        let changed = fingerprint(&["auth", "spin", "inputs-v2"]);
        assert_eq!(r.resume_trigger(1_100, &changed), Some(ResumeTrigger::InputsChanged));
        // Operator action: releasing the record makes it plainly unparked.
        assert!(store.release("auth").unwrap());
        assert_eq!(store.get("auth").unwrap(), None);
        assert!(!store.release("auth").unwrap(), "already gone");
    }

    #[test]
    fn vendor_exhausted_and_unknown_are_bounded_too() {
        let db_path = scratch_db_path("others");
        let store = ParkingStore::at(&db_path);
        let fp = fingerprint(&["auth", "vendor-exhausted"]);
        let v = park(&store, ParkReason::VendorExhausted, &fp, 1_000);
        assert_eq!(v.retry_policy, RetryPolicy::Backoff { base_secs: 120, cap_secs: 900 });
        assert!(v.retry_after() - 1_000 <= 120);
        let u = park(&store, ParkReason::Unknown, "x", 1_000);
        assert_eq!(u.retry_policy, RetryPolicy::AwaitInputsOrOperator { probe_secs: 900 });
        assert_eq!(u.resume_trigger(1_900, "x"), Some(ResumeTrigger::ProbeDue));
    }

    // --- The anti-tight-loop guarantee ---

    #[test]
    fn an_identical_fingerprint_is_not_retried_before_its_backoff() {
        let db_path = scratch_db_path("tight-loop");
        let store = ParkingStore::at(&db_path);
        let fp = fingerprint(&["auth", "busy"]);
        let r = park(&store, ParkReason::Busy, &fp, 1_000);
        let due = r.retry_after();
        assert!(due > 1_000, "a park always buys at least some wait");
        // Every second until the backoff is due, the same fingerprint stays parked.
        for t in 1_000..due {
            assert_eq!(r.resume_trigger(t, &fp), None, "retried early at t={t}");
        }
        assert_eq!(r.resume_trigger(due, &fp), Some(ResumeTrigger::BackoffElapsed));
    }

    #[test]
    fn a_different_fingerprint_or_reason_starts_a_fresh_record() {
        let db_path = scratch_db_path("fresh");
        let store = ParkingStore::at(&db_path);
        let a = park(&store, ParkReason::Busy, "fp-a", 1_000);
        let b = park(&store, ParkReason::Busy, "fp-b", 2_000);
        assert_eq!((a.attempts, b.attempts), (1, 1));
        assert_eq!(b.first_parked_at, 2_000);
        let c = park(&store, ParkReason::Spin, "fp-b", 3_000);
        assert_eq!(c.attempts, 1, "same fingerprint under a different reason is a new park");
        assert_eq!(store.all().unwrap().len(), 1, "one record per feature");
    }

    // --- `ctl-vendor-breaker-operator-controls`: `workctl unpark` ---

    /// Park `feature_id` for `reason`, the way the loop would.
    fn park_as(store: &ParkingStore, feature_id: &str, reason: ParkReason, now: u64) -> ParkedRecord {
        store
            .park(
                feature_id,
                Some(format!("exec-{feature_id}")),
                reason,
                fingerprint(&[feature_id, reason.as_str()]),
                now,
                reason.default_policy(30, 900),
                Some(format!("{} refused: injected", feature_id)),
            )
            .unwrap()
    }

    #[test]
    fn every_reason_an_operator_can_name_round_trips_and_a_miss_lists_them_all() {
        for reason in ParkReason::ALL {
            assert_eq!(ParkReason::parse(reason.as_str()), Ok(reason));
        }
        assert_eq!(ParkReason::ALL.len(), 7, "every variant is nameable on the command line");
        let err = ParkReason::parse("vendor_exhausted").unwrap_err();
        assert!(err.contains("vendor-exhausted"), "a near miss is told the spelling: {err}");
        for reason in ParkReason::ALL {
            assert!(err.contains(reason.as_str()), "{err} must list {}", reason.as_str());
        }
    }

    /// The 22 October shape: one vendor outage, a whole wave parked for the
    /// same reason, and everything else parked for its own reasons left
    /// exactly where it was.
    #[test]
    fn releasing_by_reason_releases_that_whole_wave_and_nothing_else() {
        let db_path = scratch_db_path("release-reason");
        let store = ParkingStore::at(&db_path);
        for id in ["auth", "billing", "ledger"] {
            park_as(&store, id, ParkReason::VendorExhausted, 1_000);
        }
        park_as(&store, "flaky", ParkReason::Spin, 1_000);

        let released = store.release_reason(ParkReason::VendorExhausted).unwrap();
        let mut ids: Vec<&str> = released.iter().map(|r| r.feature_id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, vec!["auth", "billing", "ledger"]);
        assert!(released.iter().all(|r| r.evidence.is_some()), "the record is returned so the command can name it");
        assert_eq!(
            store.all().unwrap().iter().map(|r| r.feature_id.clone()).collect::<Vec<_>>(),
            vec!["flaky".to_string()],
            "a spin is not a vendor outage and stays parked"
        );
        assert!(store.release_reason(ParkReason::VendorExhausted).unwrap().is_empty());
    }

    /// Reading this store must never be what writes it: the loop asks once
    /// per cycle per candidate, and an operator asks whenever something
    /// looks stuck.
    #[test]
    fn reading_the_store_does_not_create_or_rewrite_the_file() {
        let db_path = scratch_db_path("read-only");
        let store = ParkingStore::at(&db_path);
        assert!(store.all().unwrap().is_empty());
        assert_eq!(store.get("auth").unwrap(), None);
        assert!(
            !store.data_path().exists(),
            "a question about an empty store must not bring the file into being"
        );

        park_as(&store, "auth", ParkReason::Spin, 1_000);
        let before = std::fs::read_to_string(store.data_path()).unwrap();
        let _ = store.all().unwrap();
        let _ = store.get("auth").unwrap();
        assert_eq!(std::fs::read_to_string(store.data_path()).unwrap(), before);
    }

    /// `workctl unpark` through the CLI layer: by reason, by id, the bare
    /// form that refuses rather than guessing, and the exit codes a caller
    /// branches on.
    #[test]
    fn the_unpark_command_releases_by_reason_by_id_and_refuses_an_empty_ask() {
        let db_path = scratch_db_path("unpark-cli");
        let store = ParkingStore::at(&db_path);
        park_as(&store, "auth", ParkReason::VendorExhausted, crate::now_secs());
        park_as(&store, "billing", ParkReason::VendorExhausted, crate::now_secs());
        park_as(&store, "flaky", ParkReason::Spin, crate::now_secs());

        let unpark = |reason: Option<ParkReason>, features: &[&str]| {
            crate::execute_unpark(
                &db_path,
                reason,
                &features.iter().map(|f| f.to_string()).collect::<Vec<String>>(),
            )
        };

        // Nothing named: a recovery command must not guess "everything".
        let bare = unpark(None, &[]);
        assert_eq!(bare.exit_code(), forge_core::exit::EXIT_REFUSED);
        assert!(!bare.is_dirty(), "parking is a sidecar, never the plan");
        assert_eq!(store.all().unwrap().len(), 3, "a refused ask releases nothing");

        assert_eq!(unpark(Some(ParkReason::VendorExhausted), &[]).exit_code(), 0);
        assert_eq!(
            store.all().unwrap().iter().map(|r| r.feature_id.clone()).collect::<Vec<_>>(),
            vec!["flaky".to_string()]
        );

        assert_eq!(unpark(None, &["flaky"]).exit_code(), 0);
        assert!(store.all().unwrap().is_empty());

        // An id that is not parked is reported and refused: nothing happened.
        assert_eq!(unpark(None, &["flaky"]).exit_code(), forge_core::exit::EXIT_REFUSED);
        assert_eq!(
            unpark(Some(ParkReason::Spin), &["ghost"]).exit_code(),
            forge_core::exit::EXIT_REFUSED
        );
    }

    /// Criterion 4 at the command layer: an unreadable parking file is an
    /// engineering error naming the file, and releases nothing.
    #[test]
    fn an_unreadable_parking_file_fails_the_unpark_command_and_releases_nothing() {
        let db_path = scratch_db_path("unpark-corrupt");
        let store = ParkingStore::at(&db_path);
        park_as(&store, "auth", ParkReason::Spin, 1_000);
        std::fs::write(store.data_path(), "{ not the store schema").unwrap();

        let err = store.all().unwrap_err();
        assert!(err.contains(&store.data_path().display().to_string()), "names the file: {err}");
        assert_eq!(
            crate::execute_unpark(&db_path, None, &["auth".to_string()]).exit_code(),
            forge_core::exit::EXIT_FAILED,
        );
        assert_eq!(
            std::fs::read_to_string(store.data_path()).unwrap(),
            "{ not the store schema",
            "a file this command could not read is a file it must not have written"
        );
    }

    // --- The fingerprint itself ---

    #[test]
    fn fingerprint_is_stable_and_boundary_sensitive() {
        assert_eq!(fingerprint(&["a", "b"]), fingerprint(&["a", "b"]));
        assert_ne!(fingerprint(&["ab", "c"]), fingerprint(&["a", "bc"]));
        assert_ne!(fingerprint(&["a"]), fingerprint(&["a", ""]));
        assert_eq!(fingerprint(&[]).len(), 16);
        // Pinned: a durable record from an older build must still match.
        assert_eq!(fingerprint(&["auth", "busy"]), "a9bb6507a4cb1942");
    }
