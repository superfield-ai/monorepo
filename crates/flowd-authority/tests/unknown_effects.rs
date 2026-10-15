//! `ctx-operation-publication`: an external effect whose outcome was lost is
//! unknown, never a failure to retry. The operation is parked with the owning
//! system named and does not run again until that system reconciles it.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use flowd_authority::context_ops::*;
use forge_flow_model::types::StepConclusion;
use std::path::PathBuf;

const NOW: u64 = 1_000;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-unknown-effects-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn runtime(dir: &std::path::Path) -> ContextOperationRuntime {
    let rt = ContextOperationRuntime::open(&dir.join("ops"), NOW).unwrap();
    rt.declare_limits(
        "ctl",
        NamespaceLimits {
            max_operations: 4,
            per_domain_concurrency: 2,
            per_domain_operations: 4,
            max_retry_attempts: 3,
            max_deadline_secs: 100_000,
            pool_concurrency: PoolReservations {
                capture: 2,
                reads: 2,
                maintenance: 2,
            },
        },
    )
    .unwrap();
    rt
}

fn admit(rt: &ContextOperationRuntime, key: &str) -> forge_flowd_protocol::OperationId {
    rt.admit(
        AdmissionRequest {
            namespace: "ctl".into(),
            domain: "d".into(),
            pool: CapacityPool::Maintenance,
            causation_id: "c".into(),
            idempotency_key: key.into(),
            request_digest: format!("d-{key}"),
            definition: OperationDefinition {
                definition_id: "notify".into(),
                definition_revision: "r1".into(),
                steps: vec![StepDefinition {
                    id: "send".into(),
                    kind: "update".into(),
                    inputs: vec!["snapshot".into()],
                    outputs: vec!["receipt".into()],
                    needs: vec![],
                    executor_capability: "mail-gateway/1".into(),
                    budget: StepBudget {
                        wall_time_secs: 30,
                        input_bytes: 10,
                        output_bytes: 10,
                        tokens: 1,
                        model_calls: 1,
                        cost_units: 1,
                    },
                }],
                concurrency: 1,
                retry: RetryPolicy {
                    max_attempts: 3,
                    backoff_secs: 1,
                },
                deadline_at: 10_000,
                cancellation: CancellationBehavior::Terminate,
            },
            input_snapshot: InputSnapshotRef {
                namespace: "ctl".into(),
                commit_seq: 1,
                digest: "a".repeat(64),
            },
        },
        NOW,
    )
    .unwrap()
    .operation_id
}

#[test]
fn an_interrupted_step_is_parked_with_its_owner_and_never_retried_automatically() {
    let dir = scratch("interrupted");
    let rt = runtime(&dir);
    let op = admit(&rt, "one");
    let lease = rt.lease(op, "exec", 600, NOW).unwrap();
    let state = rt
        .report_step(
            op,
            lease.fence,
            StepConclusion::Interrupted,
            None,
            Usage::default(),
            NOW + 1,
        )
        .unwrap();
    assert!(matches!(state, OperationState::Blocked { .. }), "{state:?}");
    let visible = rt.visible(op).unwrap();
    assert_eq!(visible.state, "blocked");
    assert_eq!(
        visible.park_owner.as_deref(),
        Some("mail-gateway/1"),
        "the owning system is named"
    );
    assert!(visible.blocked_reason.unwrap().contains("unknown"));
    // Time passing does not make it eligible; nothing can lease it.
    assert!(rt.lease(op, "exec-2", 600, NOW + 5_000).is_err());
    assert!(rt.make_eligible(op, NOW + 5_000).is_err());
    // It survives a restart exactly as it was.
    let reopened = runtime(&dir);
    assert_eq!(reopened.visible(op).unwrap().state, "blocked");
    assert!(reopened.lease(op, "exec-3", 600, NOW + 2).is_err());
    // An ordinary failure, by contrast, is retried within its policy.
    let op2 = admit(&reopened, "two");
    let lease2 = reopened.lease(op2, "exec", 600, NOW).unwrap();
    let state = reopened
        .report_step(
            op2,
            lease2.fence,
            StepConclusion::Failure,
            None,
            Usage::default(),
            NOW + 1,
        )
        .unwrap();
    assert!(matches!(state, OperationState::Waiting { .. }), "{state:?}");
}

#[test]
fn the_owning_system_resolves_it_not_applied_runs_again_applied_does_not() {
    let dir = scratch("reconcile");
    let rt = runtime(&dir);
    let op = admit(&rt, "one");
    let lease = rt.lease(op, "exec", 600, NOW).unwrap();
    rt.report_unknown_effect(
        op,
        lease.fence,
        "mail-gateway/1",
        "the send may have happened",
        Some("smtp 451 after DATA"),
        NOW + 1,
    )
    .unwrap();
    let visible = rt.visible(op).unwrap();
    assert_eq!(
        visible.blocked_reason.as_deref(),
        Some("the send may have happened")
    );
    // The private label is for the owner and never in the visible view.
    assert!(!format!("{visible:?}").contains("smtp 451"));
    assert!(rt
        .get(op)
        .unwrap()
        .park
        .unwrap()
        .private
        .unwrap()
        .contains("smtp 451"));
    // Not applied: it may run again, with its attempt count kept.
    let state = rt
        .reconcile_effect(op, EffectResolution::NotApplied, NOW + 2)
        .unwrap();
    assert_eq!(state, OperationState::Queued);
    let again = rt.lease(op, "exec", 600, NOW + 3).unwrap();
    assert!(again.fence > lease.fence);
    assert_eq!(rt.get(op).unwrap().attempt, 2);

    // Applied: running again would repeat the effect, so the operation ends.
    let op2 = admit(&rt, "two");
    let lease2 = rt.lease(op2, "exec", 600, NOW).unwrap();
    rt.report_unknown_effect(
        op2,
        lease2.fence,
        "mail-gateway/1",
        "unknown",
        None,
        NOW + 1,
    )
    .unwrap();
    let state = rt
        .reconcile_effect(op2, EffectResolution::Applied, NOW + 2)
        .unwrap();
    assert!(
        matches!(state, OperationState::Failed { ref error } if error.contains("will not be run again")),
        "{state:?}"
    );
    assert!(rt.lease(op2, "exec", 600, NOW + 3).is_err());
    // There is nothing to reconcile on an operation that is not parked.
    let op3 = admit(&rt, "three");
    assert!(rt
        .reconcile_effect(op3, EffectResolution::NotApplied, NOW)
        .is_err());
}

#[test]
fn a_superseded_fence_cannot_report_an_unknown_effect() {
    let dir = scratch("fence");
    let rt = runtime(&dir);
    let op = admit(&rt, "one");
    let old = rt.lease(op, "exec", 10, NOW).unwrap();
    let newer = rt.lease(op, "exec-b", 600, NOW + 100).unwrap();
    assert!(newer.fence > old.fence);
    let err = rt
        .report_unknown_effect(op, old.fence, "mail-gateway/1", "stale", None, NOW + 101)
        .unwrap_err();
    assert!(matches!(err, RuntimeError::FenceSuperseded { .. }), "{err}");
    assert_eq!(rt.visible(op).unwrap().state, "running");
}

#[test]
fn the_guard_serializes_lease_replacement_cancellation_and_revocation_with_a_publication() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = scratch("gate");
    let rt = runtime(&dir);
    // An operation with a retained candidate, by hand.
    let op = admit(&rt, "one");
    let lease = rt.lease(op, "exec", 600, NOW).unwrap();
    rt.report_step(
        op,
        lease.fence,
        StepConclusion::Success,
        Some("d".repeat(64)),
        Usage::default(),
        NOW + 1,
    )
    .unwrap();
    let guard = rt
        .begin_publication(
            op,
            lease.fence,
            &"d".repeat(64),
            &|_: &OperationRecord| true,
            NOW + 2,
        )
        .unwrap();
    assert_eq!(rt.visible(op).unwrap().state, "validating");
    let cancelled = AtomicBool::new(false);
    let revoked = AtomicBool::new(false);
    std::thread::scope(|s| {
        let c = s.spawn(|| {
            let r = rt.request_cancel(op, NOW + 3);
            cancelled.store(true, Ordering::SeqCst);
            r
        });
        let v = s.spawn(|| {
            rt.serialize(|| revoked.store(true, Ordering::SeqCst));
        });
        std::thread::sleep(std::time::Duration::from_millis(150));
        // While the publication holds the guard, neither has run.
        assert!(
            !cancelled.load(Ordering::SeqCst),
            "cancellation ran inside a publication"
        );
        assert!(
            !revoked.load(Ordering::SeqCst),
            "revocation ran inside a publication"
        );
        guard.complete("commit-9:receipt", NOW + 4).unwrap();
        drop(guard);
        v.join().unwrap();
        // The cancellation arrives after the completion and finds it terminal.
        assert!(c.join().unwrap().is_err());
    });
    assert!(revoked.load(Ordering::SeqCst));
    assert_eq!(rt.visible(op).unwrap().state, "completed");
    assert_eq!(rt.get(op).unwrap().cancellation_fence, None);
}
