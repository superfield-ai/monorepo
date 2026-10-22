//! Session revocation and admission share one mutation lock and one policy
//! generation. These tests race 32 submitters against a revoker and check
//! that no admission ever commits against a stale view, then show that a
//! restart does not resurrect an admission a later revocation superseded.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use flowd_authority::durable::{AdmissionRecord, POLICY_GENERATION_FILE};
use flowd_authority::{DurableConfig, DurableStore};
use forge_flowd_protocol::{OperationId, OperationStatus, SessionConstraints};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

const THREADS: usize = 32;
/// Admissions each thread attempts before the revoker is released.
const WARMUP_PER_THREAD: usize = 3;
/// Admissions each thread attempts after it observes the revoke returned.
const TAIL_PER_THREAD: usize = 3;

fn store_with_operator() -> (DurableStore, String) {
    let store = DurableStore::new_in_memory("revocation-lock", DurableConfig::default()).unwrap();
    let (_, _, token) = store.bootstrap_operator("op-root").unwrap();
    (store, token.as_str().to_string())
}

fn enroll(store: &DurableStore, admin: &str, id: &str) -> (String, String) {
    let (info, _, token) = store
        .enroll_controller(
            admin,
            id,
            vec!["operation.read".to_string(), "session.delegate".to_string()],
            None,
            SessionConstraints::default(),
            true,
            3600,
            3600,
        )
        .unwrap();
    (info.session_id, token.as_str().to_string())
}

fn delegate(store: &DurableStore, parent: &str) -> (String, String) {
    let (info, _, token) = store
        .create_child_session(
            parent,
            vec!["operation.read".to_string()],
            None,
            SessionConstraints::default(),
            false,
            3600,
            None,
        )
        .unwrap();
    (info.session_id, token.as_str().to_string())
}

fn admit(
    store: &DurableStore,
    token: &str,
    key: &str,
) -> Result<OperationId, flowd_authority::Code> {
    store
        .admit_operation(
            token,
            "operation.read",
            None,
            key,
            "digest-read",
            "read",
            "{}",
            false,
        )
        .map(|(id, _, _)| id)
        .map_err(|s| s.code())
}

struct Committed {
    op_id: OperationId,
    /// True when the admission started after the revoke call had returned.
    started_after_revoke: bool,
}

/// Run 32 submitters with `submit_token` while one thread revokes
/// `revoke_target` using `revoker_token`. Returns every committed admission
/// and the generation the revocation landed at.
fn race_revocation(
    store: &DurableStore,
    submit_token: String,
    revoker_token: String,
    revoke_target: &str,
) -> (Vec<Committed>, u64) {
    let store = Arc::new(store.clone());
    let start = Arc::new(Barrier::new(THREADS + 1));
    let revoke_done = Arc::new(AtomicBool::new(false));
    let warmed = Arc::new(AtomicUsize::new(0));

    let submitters: Vec<_> = (0..THREADS)
        .map(|i| {
            let store = store.clone();
            let token = submit_token.clone();
            let start = start.clone();
            let revoke_done = revoke_done.clone();
            let warmed = warmed.clone();
            std::thread::spawn(move || {
                let mut committed = Vec::new();
                start.wait();
                let mut n = 0usize;
                let mut tail_left = TAIL_PER_THREAD;
                loop {
                    let started_after_revoke = revoke_done.load(Ordering::SeqCst);
                    let key = format!("t{i}-k{n}");
                    if let Ok(op_id) = admit(&store, &token, &key) {
                        committed.push(Committed {
                            op_id,
                            started_after_revoke,
                        });
                    }
                    n += 1;
                    if n == WARMUP_PER_THREAD {
                        warmed.fetch_add(1, Ordering::SeqCst);
                    }
                    if started_after_revoke {
                        tail_left -= 1;
                        if tail_left == 0 {
                            break;
                        }
                    }
                }
                committed
            })
        })
        .collect();

    let revoker = {
        let store = store.clone();
        let start = start.clone();
        let revoke_done = revoke_done.clone();
        let warmed = warmed.clone();
        let target = revoke_target.to_string();
        std::thread::spawn(move || {
            start.wait();
            // Let the submitters get into the lock contention first.
            while warmed.load(Ordering::SeqCst) < THREADS / 2 {
                std::thread::yield_now();
            }
            store
                .revoke_session(&revoker_token, &target, false)
                .unwrap();
            revoke_done.store(true, Ordering::SeqCst);
        })
    };

    revoker.join().unwrap();
    let committed: Vec<Committed> = submitters
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();

    let revocation = store
        .session_revocation(revoke_target)
        .unwrap()
        .expect("target must report its revocation");
    (committed, revocation.policy_generation)
}

fn assert_no_stale_admission(store: &DurableStore, committed: &[Committed], revoked_gen: u64) {
    assert!(
        !committed.is_empty(),
        "the race must commit at least one admission before the revoke"
    );
    for c in committed {
        assert!(
            !c.started_after_revoke,
            "operation {} was admitted by a call that started after revoke returned",
            c.op_id
        );
        let record: AdmissionRecord = store
            .get_admission_record(&c.op_id)
            .unwrap()
            .expect("committed admission must have a canonical record");
        assert!(
            record.policy_generation < revoked_gen,
            "operation {} carries generation {} but the revocation landed at {}",
            c.op_id,
            record.policy_generation,
            revoked_gen
        );
    }
}

#[test]
fn revoking_a_session_under_concurrent_submits_admits_nothing_stale() {
    let (store, root) = store_with_operator();
    let (ctl_id, ctl_token) = enroll(&store, &root, "ctl-race");

    let (committed, revoked_gen) = race_revocation(&store, ctl_token.clone(), root, &ctl_id);
    assert_no_stale_admission(&store, &committed, revoked_gen);

    // The revoked session is refused from now on, and reports its generation.
    assert_eq!(
        admit(&store, &ctl_token, "after").unwrap_err(),
        flowd_authority::Code::PermissionDenied
    );
    assert_eq!(store.policy_generation(), revoked_gen);
    let revocation = store.session_revocation(&ctl_id).unwrap().unwrap();
    assert!(revocation.revoked_at > 0);
    assert_eq!(
        store
            .get_session(&ctl_id)
            .unwrap()
            .unwrap()
            .revoked_generation,
        Some(revoked_gen)
    );
}

#[test]
fn revoking_a_parent_under_concurrent_child_submits_admits_nothing_stale() {
    let (store, root) = store_with_operator();
    let (ctl_id, ctl_token) = enroll(&store, &root, "ctl-parent");
    let (child_id, child_token) = delegate(&store, &ctl_token);

    let (committed, revoked_gen) = race_revocation(&store, child_token.clone(), root, &ctl_id);
    assert_no_stale_admission(&store, &committed, revoked_gen);

    // The child is revoked by the chain invalidation at the same generation.
    let child = store.session_revocation(&child_id).unwrap().unwrap();
    assert_eq!(child.policy_generation, revoked_gen);
    assert_eq!(
        admit(&store, &child_token, "after").unwrap_err(),
        flowd_authority::Code::PermissionDenied
    );
}

#[test]
fn admission_records_the_generation_it_was_checked_against() {
    let (store, root) = store_with_operator();
    let (_, ctl_token) = enroll(&store, &root, "ctl-gen");
    let before = store.policy_generation();
    let op = admit(&store, &ctl_token, "k").unwrap();
    let record = store.get_admission_record(&op).unwrap().unwrap();
    assert_eq!(record.policy_generation, before);
    assert_eq!(
        store.policy_generation(),
        before,
        "admission does not advance the generation"
    );

    // Each revocation-class mutation advances it by exactly one.
    store.rotate_credential(&ctl_token, 0).unwrap();
    assert_eq!(store.policy_generation(), before + 1);
}

#[test]
fn generation_is_persisted_and_survives_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let gen = {
        let store =
            DurableStore::create_or_open(tmp.path(), "gen", DurableConfig::default()).unwrap();
        let (_, _, root) = store.bootstrap_operator("op").unwrap();
        let (ctl_id, _) = enroll(&store, root.as_str(), "ctl");
        store.revoke_session(root.as_str(), &ctl_id, false).unwrap();
        store.policy_generation()
    };
    assert!(tmp.path().join(POLICY_GENERATION_FILE).is_file());
    let reopened = DurableStore::open(tmp.path(), "gen", DurableConfig::default()).unwrap();
    assert_eq!(reopened.policy_generation(), gen);
    assert_eq!(
        reopened
            .session_revocation("ctl")
            .unwrap()
            .unwrap()
            .policy_generation,
        gen
    );
}

#[test]
fn restart_does_not_resurrect_an_admission_superseded_by_revocation() {
    let tmp = tempfile::tempdir().unwrap();
    let (live_op, stale_op, orphan_op) = {
        let store =
            DurableStore::create_or_open(tmp.path(), "restart", DurableConfig::default()).unwrap();
        let (_, _, root) = store.bootstrap_operator("op").unwrap();
        let root = root.as_str().to_string();
        let (_, keep_token) = enroll(&store, &root, "ctl-keep");
        let (ctl_id, ctl_token) = enroll(&store, &root, "ctl-gone");

        let live_op = admit(&store, &keep_token, "live").unwrap();
        let stale_op = admit(&store, &ctl_token, "stale").unwrap();
        // Simulate a crash after the commit point and before the derived
        // operation file landed: the record must be repaired as refused.
        let orphan_op = admit(&store, &ctl_token, "orphan").unwrap();
        std::fs::remove_file(
            tmp.path()
                .join("operations")
                .join(format!("{orphan_op}.json")),
        )
        .unwrap();

        store.revoke_session(&root, &ctl_id, false).unwrap();
        (live_op, stale_op, orphan_op)
    };

    let reopened = DurableStore::open(tmp.path(), "restart", DurableConfig::default()).unwrap();
    let revoked_gen = reopened
        .session_revocation("ctl-gone")
        .unwrap()
        .unwrap()
        .policy_generation;

    for op in [stale_op, orphan_op] {
        let record = reopened.get_admission_record(&op).unwrap().unwrap();
        assert!(record.policy_generation < revoked_gen);
        let state = reopened.get_operation(&op).unwrap().unwrap();
        assert_eq!(
            state.status,
            OperationStatus::Refused,
            "operation {op} admitted at generation {} must not be live after revocation at {}",
            record.policy_generation,
            revoked_gen
        );
    }
    assert_eq!(
        reopened.subtree_active_runs("ctl-gone"),
        0,
        "refused admissions hold no reservation"
    );

    // An admission whose chain is still live is reconciled normally.
    let live = reopened.get_operation(&live_op).unwrap().unwrap();
    assert_eq!(live.status, OperationStatus::Reconciling);
}
