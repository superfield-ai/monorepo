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
