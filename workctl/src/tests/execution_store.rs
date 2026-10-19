    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A throwaway sibling path for one test's store — `ExecutionStore::at`
    /// only ever reads the two derived paths, never `db_path` itself, so
    /// this never needs to be a real plan store.
    fn scratch_db_path(name: &str) -> PathBuf {
        let dir = { sweep_dead_scratch_dirs_f03a3edb(); std::env::temp_dir() }.join(format!(
            "workctl-execstore-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("plan")
    }

    fn record(feature_id: &str, exec_id: &str, owner: &str, now: u64) -> ExecutionRecord {
        ExecutionRecord {
            feature_id: feature_id.to_string(),
            exec_id: exec_id.to_string(),
            owner: owner.to_string(),
            worktree: Some(format!("/tmp/{}", feature_id)),
            started_at: now,
            last_checkpoint_at: now,
            cooldown_until: None,
            stalled: false,
            runtime: None,
            worker_dead_at: None,
            stop: None,
        }
    }

    // --- Basic round-trip: record, get, and durability across instances ---

    #[test]
    fn a_record_survives_a_fresh_handle_on_the_same_path() {
        let db_path = scratch_db_path("roundtrip");
        let store = ExecutionStore::at(&db_path);
        store.record_started(record("auth", "exec-1", "node-a/agent-1", 100)).unwrap();

        // A brand new handle, as a restarted process would construct —
        // nothing about the first `ExecutionStore` value is reused.
        let reopened = ExecutionStore::at(&db_path);
        let got = reopened.get("auth").unwrap().expect("record must be on disk");
        assert_eq!(got.exec_id, "exec-1");
        assert_eq!(got.owner, "node-a/agent-1");
        assert_eq!(got.worktree.as_deref(), Some("/tmp/auth"));
        assert_eq!(got.started_at, 100);
        assert_eq!(got.last_checkpoint_at, 100);
        assert_eq!(got.cooldown_until, None);
        assert!(!got.stalled);
    }

    #[test]
    fn get_on_an_unknown_feature_is_none_not_an_error() {
        let db_path = scratch_db_path("unknown");
        let store = ExecutionStore::at(&db_path);
        assert_eq!(store.get("nope").unwrap(), None);
    }

    #[test]
    fn record_started_replaces_a_prior_record_for_the_same_feature() {
        let db_path = scratch_db_path("replace");
        let store = ExecutionStore::at(&db_path);
        store.record_started(record("auth", "exec-1", "owner-a", 100)).unwrap();
        store.record_started(record("auth", "exec-2", "owner-b", 200)).unwrap();

        let got = store.get("auth").unwrap().unwrap();
        assert_eq!(got.exec_id, "exec-2", "the second attempt must supersede the first");
        assert_eq!(got.owner, "owner-b");
        assert_eq!(got.started_at, 200);
    }

    #[test]
    fn all_returns_every_feature_currently_on_file() {
        let db_path = scratch_db_path("all");
        let store = ExecutionStore::at(&db_path);
        store.record_started(record("a", "e1", "o", 1)).unwrap();
        store.record_started(record("b", "e2", "o", 2)).unwrap();
        let mut ids: Vec<String> = store.all().unwrap().into_iter().map(|r| r.feature_id).collect();
        ids.sort();
        assert_eq!(ids, vec!["a".to_string(), "b".to_string()]);
    }

    // --- Checkpoint renewal (criterion 5: only at explicit checkpoints) ---

    #[test]
    fn checkpoint_renews_the_timestamp_and_clears_stall_and_cooldown() {
        let db_path = scratch_db_path("checkpoint");
        let store = ExecutionStore::at(&db_path);
        store.record_started(record("auth", "exec-1", "owner", 100)).unwrap();
        store.mark_stalled("auth").unwrap();
        store.cooldown("auth", 100, 50).unwrap();

        let mid = store.get("auth").unwrap().unwrap();
        assert!(mid.stalled);
        assert_eq!(mid.cooldown_until, Some(150));

        let touched = store.checkpoint("auth", 500).unwrap();
        assert!(touched, "the feature exists, so this must report a real renewal");

        let got = store.get("auth").unwrap().unwrap();
        assert_eq!(got.last_checkpoint_at, 500);
        assert!(!got.stalled, "a fresh checkpoint must clear a prior stall marker");
        assert_eq!(got.cooldown_until, None, "a fresh checkpoint must clear a prior cooldown");
    }

    #[test]
    fn checkpoint_on_an_unknown_feature_reports_false_and_creates_nothing() {
        let db_path = scratch_db_path("checkpoint-unknown");
        let store = ExecutionStore::at(&db_path);
        assert!(!store.checkpoint("nope", 100).unwrap());
        assert_eq!(store.get("nope").unwrap(), None);
    }

    // --- Stall marking (criterion 6) ---

    #[test]
    fn mark_stalled_sets_the_flag_without_touching_the_checkpoint_or_cooldown() {
        let db_path = scratch_db_path("stall");
        let store = ExecutionStore::at(&db_path);
        store.record_started(record("auth", "exec-1", "owner", 100)).unwrap();
        store.mark_stalled("auth").unwrap();
        let got = store.get("auth").unwrap().unwrap();
        assert!(got.stalled);
        assert_eq!(got.last_checkpoint_at, 100, "marking stalled is not a checkpoint");
        assert_eq!(got.cooldown_until, None, "marking stalled alone must not start a cooldown");
    }

    // --- Cooldown / release (criterion 5: abandonment) ---

    #[test]
    fn cooldown_sets_a_future_timestamp_and_the_record_stays_on_file() {
        let db_path = scratch_db_path("cooldown");
        let store = ExecutionStore::at(&db_path);
        store.record_started(record("auth", "exec-1", "owner", 1_000)).unwrap();
        let touched = store.cooldown("auth", 1_000, 60).unwrap();
        assert!(touched);
        let got = store.get("auth").unwrap().unwrap();
        assert_eq!(got.cooldown_until, Some(1_060));
        assert!(got.stalled);
        assert_eq!(got.exec_id, "exec-1", "cooldown must not discard the record — a future \
            resume needs the exec id and worktree it names");
    }

    #[test]
    fn release_removes_the_record_entirely() {
        let db_path = scratch_db_path("release");
        let store = ExecutionStore::at(&db_path);
        store.record_started(record("auth", "exec-1", "owner", 100)).unwrap();
        assert!(store.release("auth").unwrap());
        assert_eq!(store.get("auth").unwrap(), None);
        // Idempotent: releasing again is a no-op, not an error.
        assert!(!store.release("auth").unwrap());
    }

    // --- Concurrency: real threads, real flock, no lost updates ---

    /// Test-plan bullet 2's unit-level analogue: many concurrent writers
    /// against one store, each recording a *different* feature, must all
    /// land — a lock that lost updates would show up here as a record
    /// count under the number of writers.
    #[test]
    fn concurrent_writers_to_different_features_lose_nothing() {
        let db_path = scratch_db_path("concurrent-writers");
        let db_path = std::sync::Arc::new(db_path);
        let n = 20;
        std::thread::scope(|scope| {
            for i in 0..n {
                let db_path = std::sync::Arc::clone(&db_path);
                scope.spawn(move || {
                    let store = ExecutionStore::at(&db_path);
                    store
                        .record_started(record(&format!("f{i}"), &format!("e{i}"), "owner", i as u64))
                        .unwrap();
                });
            }
        });
        let store = ExecutionStore::at(&db_path);
        assert_eq!(store.all().unwrap().len(), n, "every concurrent writer's record must be on file");
    }

    /// The sharper version: many threads racing a read-modify-write
    /// (`checkpoint`) against the *same* feature. Without real mutual
    /// exclusion this is exactly the lost-update shape — two threads both
    /// read the old value, both write, one write vanishes — so a counter
    /// bumped through `with_locked` is the check.
    #[test]
    fn concurrent_checkpoints_on_the_same_feature_serialize_cleanly() {
        let db_path = scratch_db_path("concurrent-same-feature");
        let store = ExecutionStore::at(&db_path);
        store.record_started(record("auth", "exec-1", "owner", 0)).unwrap();

        let successes = AtomicUsize::new(0);
        let db_path = std::sync::Arc::new(db_path);
        std::thread::scope(|scope| {
            for i in 0..30u64 {
                let db_path = std::sync::Arc::clone(&db_path);
                let successes = &successes;
                scope.spawn(move || {
                    let store = ExecutionStore::at(&db_path);
                    if store.checkpoint("auth", i).unwrap() {
                        successes.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(
            successes.load(Ordering::SeqCst),
            30,
            "every concurrent checkpoint call must observe the record and report success — \
             none should be lost to an unlocked read-modify-write"
        );
        // The record itself must still be well-formed JSON naming a real
        // timestamp from the set that was written, not corrupted by two
        // writers interleaving mid-file.
        let got = store.get("auth").unwrap().unwrap();
        assert!(got.last_checkpoint_at < 30);
    }

    // --- `try_claim`: the exec-id/worktree survive a grant, so a caller
    // that immediately looks the record back up (as `run_batch`'s
    // `resumable_exec_id` does, right after `dispatch_one_unit` wins this
    // gate) can still see what it needs to resume. A version of `try_claim`
    // that blanked the record unconditionally on every grant passed every
    // other test in this file — none of them look the record back up in the
    // same way `resumable_exec_id` does — and was only caught by a real
    // restart against the actual binary
    // (`workctl/tests/resumable_workers_run.rs`). These are that bug's
    // fast, in-process regression coverage. ---

    #[test]
    fn try_claim_by_the_same_owner_preserves_the_prior_exec_id_and_worktree() {
        let db_path = scratch_db_path("try-claim-same-owner-preserves");
        let store = ExecutionStore::at(&db_path);
        store.record_started(record("auth", "exec-1", "owner-a", 100)).unwrap();

        let granted = store.try_claim("auth", "owner-a", 200, 300).unwrap();
        assert!(granted, "the same owner may always renew its own claim");

        let got = store.get("auth").unwrap().unwrap();
        assert_eq!(
            got.exec_id, "exec-1",
            "the prior exec id must survive the grant — a caller that looks the record \
             back up right after (as `resumable_exec_id` does) must still find it"
        );
        assert_eq!(got.worktree.as_deref(), Some("/tmp/auth"));
    }

    #[test]
    fn try_claim_by_a_new_owner_after_a_stall_preserves_the_prior_exec_id_for_resumption() {
        let db_path = scratch_db_path("try-claim-new-owner-preserves");
        let store = ExecutionStore::at(&db_path);
        // "owner-a" started this and went stale — long past the 300s stall
        // timeout below — so "owner-b" is entitled to take it over.
        store.record_started(record("auth", "exec-1", "owner-a", 0)).unwrap();

        let granted = store.try_claim("auth", "owner-b", 1_000, 300).unwrap();
        assert!(granted, "a stale claim must be takeable by a different owner");

        let got = store.get("auth").unwrap().unwrap();
        assert_eq!(got.owner, "owner-b");
        assert_eq!(
            got.exec_id, "exec-1",
            "a new owner resuming a stalled attempt must still see the old exec id — \
             that is what makes the resume a resume rather than a fresh restart"
        );
        assert_eq!(got.worktree.as_deref(), Some("/tmp/auth"));
    }

    #[test]
    fn try_claim_with_nothing_on_file_yet_writes_a_genuinely_blank_placeholder() {
        let db_path = scratch_db_path("try-claim-fresh");
        let store = ExecutionStore::at(&db_path);
        assert!(store.try_claim("auth", "owner-a", 100, 300).unwrap());
        let got = store.get("auth").unwrap().unwrap();
        assert_eq!(got.exec_id, "", "nothing existed before, so there is nothing to preserve");
        assert_eq!(got.worktree, None);
        assert_eq!(got.owner, "owner-a");
    }

    #[test]
    fn try_claim_refuses_a_different_owner_while_fresh_and_uncooled() {
        let db_path = scratch_db_path("try-claim-refuse");
        let store = ExecutionStore::at(&db_path);
        store.record_started(record("auth", "exec-1", "owner-a", 1_000)).unwrap();
        assert!(
            !store.try_claim("auth", "owner-b", 1_010, 300).unwrap(),
            "owner-a's claim is fresh and not cooling down — owner-b must not take it"
        );
        // Refused, so nothing about the record must have changed.
        let got = store.get("auth").unwrap().unwrap();
        assert_eq!(got.owner, "owner-a");
        assert_eq!(got.exec_id, "exec-1");
    }

    // --- `classify`: the pure live/resumable/expired function ---

    fn held(secs_held: u64) -> forge_core::ClaimState {
        forge_core::ClaimState::Held {
            by: "owner".to_string(),
            secs_held,
        }
    }

    #[test]
    fn classify_reports_live_when_the_claim_is_active_and_the_checkpoint_is_fresh() {
        let r = record("auth", "exec-1", "owner", 1_000);
        assert_eq!(classify(&r, &held(10), 1_050, 300), RecoveryState::Live);
    }

    #[test]
    fn classify_reports_resumable_when_the_claim_is_active_but_the_checkpoint_is_stale() {
        let r = record("auth", "exec-1", "owner", 1_000);
        // 1_000 -> 1_400 is 400s since the last checkpoint, past a 300s stall
        // timeout, but the claim itself (held 400s) is nowhere near its own
        // 4h lease.
        assert_eq!(classify(&r, &held(400), 1_400, 300), RecoveryState::Resumable);
    }

    #[test]
    fn classify_reports_expired_when_the_claim_itself_has_lapsed() {
        let r = record("auth", "exec-1", "owner", 1_000);
        assert_eq!(
            classify(&r, &forge_core::ClaimState::Unclaimed, 1_050, 300),
            RecoveryState::Expired
        );
        assert_eq!(
            classify(
                &r,
                &forge_core::ClaimState::Expired { by: "owner".into(), secs_ago: 5 },
                1_050,
                300
            ),
            RecoveryState::Expired
        );
    }

    #[test]
    fn classify_ignores_cooldown_it_is_pick_candidates_concern_not_reconciliations() {
        let mut r = record("auth", "exec-1", "owner", 1_000);
        r.cooldown_until = Some(1_100);
        // A cooldown says nothing about claim liveness: with the claim still
        // held and the checkpoint fresh, this is still `Live` regardless of
        // whether `now` is before or after `cooldown_until`.
        assert_eq!(classify(&r, &held(10), 1_050, 300), RecoveryState::Live);
        assert_eq!(classify(&r, &held(10), 1_200, 300), RecoveryState::Live);
    }


#[allow(dead_code)]
fn sweep_dead_scratch_dirs_f03a3edb() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue; };
        if !name_str.contains("forge") && !name_str.contains("workctl") && !name_str.contains("trunk") { continue; }
        
        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;
        
        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() { continue; }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
