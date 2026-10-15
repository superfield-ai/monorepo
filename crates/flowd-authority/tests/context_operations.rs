//! `ctx-operation-runtime`: the bounded, namespaced context-operation
//! facility of `docs/contextctl/architecture.md` §7 — normalized sequential
//! plans, durable admission under declared limits, leases with fences,
//! separate capacity pools, the §7.2 state machine, and recovery that never
//! invents an output.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use flowd_authority::context_ops::*;
use flowd_authority::durable::{arm_fault, disarm_faults, Boundary, FaultKind};
use forge_flow_model::types::StepConclusion;
use std::path::{Path, PathBuf};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-ctx-ops-{name}-{}-{}",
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

fn budget() -> StepBudget {
    StepBudget {
        wall_time_secs: 60,
        input_bytes: 1 << 20,
        output_bytes: 1 << 20,
        tokens: 10_000,
        model_calls: 2,
        cost_units: 5,
    }
}

fn step(id: &str, kind: &str, needs: &[&str]) -> StepDefinition {
    StepDefinition {
        id: id.into(),
        kind: kind.into(),
        inputs: vec!["snapshot".into()],
        outputs: vec![format!("{id}-out")],
        needs: needs.iter().map(|s| s.to_string()).collect(),
        executor_capability: "context-executor/1".into(),
        budget: budget(),
    }
}

fn definition(steps: Vec<StepDefinition>, max_attempts: u32) -> OperationDefinition {
    OperationDefinition {
        definition_id: "refresh-projection".into(),
        definition_revision: "rev-1".into(),
        steps,
        concurrency: 1,
        retry: RetryPolicy {
            max_attempts,
            backoff_secs: 30,
        },
        deadline_at: 10_000,
        cancellation: CancellationBehavior::Terminate,
    }
}

fn two_step() -> OperationDefinition {
    definition(
        vec![
            step("gather", "retrieval", &[]),
            step("write", "update", &["gather"]),
        ],
        3,
    )
}

fn limits() -> NamespaceLimits {
    NamespaceLimits {
        max_operations: 4,
        per_domain_concurrency: 1,
        per_domain_operations: 2,
        max_retry_attempts: 3,
        max_deadline_secs: 100_000,
        pool_concurrency: PoolReservations {
            capture: 1,
            reads: 1,
            maintenance: 1,
        },
    }
}

fn admission(
    key: &str,
    domain: &str,
    pool: CapacityPool,
    def: OperationDefinition,
) -> AdmissionRequest {
    AdmissionRequest {
        namespace: "ctl".into(),
        domain: domain.into(),
        pool,
        causation_id: format!("cause-{key}"),
        idempotency_key: key.into(),
        request_digest: format!("digest-{key}-{}", def.definition_revision),
        definition: def,
        input_snapshot: InputSnapshotRef {
            namespace: "ctl".into(),
            commit_seq: 7,
            digest: "a".repeat(64),
        },
    }
}

fn open(dir: &Path, now: u64) -> ContextOperationRuntime {
    let rt = ContextOperationRuntime::open(dir, now).unwrap();
    if rt.limits("ctl").is_none() {
        rt.declare_limits("ctl", limits()).unwrap();
    }
    rt
}

const NOW: u64 = 1_000;

#[test]
fn unsupported_fan_out_kinds_budgets_and_concurrency_are_rejected_before_admission() {
    let fan_out = definition(
        vec![
            step("a", "retrieval", &[]),
            step("b", "update", &["a"]),
            step("c", "update", &["a"]),
        ],
        1,
    );
    assert!(matches!(
        normalize(&fan_out),
        Err(PlanRejection::UnsupportedFanOut { .. })
    ));
    let fan_in = definition(
        vec![
            step("a", "retrieval", &[]),
            step("b", "retrieval", &[]),
            step("c", "update", &["a", "b"]),
        ],
        1,
    );
    assert!(matches!(
        normalize(&fan_in),
        Err(PlanRejection::UnsupportedFanOut { .. })
    ));
    let unknown_kind = definition(vec![step("a", "teleport", &[])], 1);
    assert!(matches!(
        normalize(&unknown_kind),
        Err(PlanRejection::UnsupportedStepKind { .. })
    ));
    let mut no_budget = definition(vec![step("a", "retrieval", &[])], 1);
    no_budget.steps[0].budget.model_calls = 0;
    assert!(matches!(
        normalize(&no_budget),
        Err(PlanRejection::ZeroBudget {
            field: "model_calls",
            ..
        })
    ));
    let mut parallel = two_step();
    parallel.concurrency = 2;
    assert!(matches!(
        normalize(&parallel),
        Err(PlanRejection::ConcurrencyUnsupported(2))
    ));
    let dangling = definition(vec![step("a", "retrieval", &["zzz"])], 1);
    assert!(matches!(
        normalize(&dangling),
        Err(PlanRejection::UnknownDependency { .. })
    ));
    // The runtime refuses the same plan before writing anything.
    let dir = scratch("reject");
    let rt = open(&dir, NOW);
    let err = rt
        .admit(admission("k", "d", CapacityPool::Reads, fan_out), NOW)
        .unwrap_err();
    assert!(matches!(err, RuntimeError::Plan(_)), "{err}");
    assert!(rt.list("ctl").is_empty());
    // A valid chain normalizes with the shared readiness rule.
    let plan = normalize(&two_step()).unwrap();
    assert_eq!(plan.steps[1].needs, vec!["gather"]);
    assert_eq!(plan.next_step(&Default::default()).unwrap().id, "gather");
    let done: std::collections::HashSet<String> = ["gather".to_string()].into_iter().collect();
    assert_eq!(plan.next_step(&done).unwrap().id, "write");
    assert!(!plan.plan_digest.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn admission_is_durable_before_dispatch_idempotent_and_refused_by_name_at_the_limits() {
    let dir = scratch("admit");
    let rt = open(&dir, NOW);
    let first = rt
        .admit(
            admission("k1", "docs", CapacityPool::Reads, two_step()),
            NOW,
        )
        .unwrap();
    assert!(!first.recovered);
    let path = dir
        .join("context-operations/ctl/operations")
        .join(format!("{}.json", first.operation_id));
    assert!(path.exists(), "recorded before anything is dispatched");
    let record = rt.get(first.operation_id).unwrap();
    assert_eq!(record.state, OperationState::Queued);
    assert_eq!(record.input_snapshot.commit_seq, 7);
    assert_eq!(
        record.plan.plan_digest,
        normalize(&two_step()).unwrap().plan_digest
    );
    assert!(record.lease.is_none() && record.attempt == 0 && record.output_digests.is_empty());

    let again = rt
        .admit(
            admission("k1", "docs", CapacityPool::Reads, two_step()),
            NOW,
        )
        .unwrap();
    assert!(again.recovered);
    assert_eq!(again.operation_id, first.operation_id);
    let mut other = two_step();
    other.definition_revision = "rev-2".into();
    let err = rt
        .admit(admission("k1", "docs", CapacityPool::Reads, other), NOW)
        .unwrap_err();
    assert!(
        matches!(err, RuntimeError::IdempotencyConflict { .. }),
        "{err}"
    );

    // Per-domain operations: 2 allowed in "docs".
    rt.admit(
        admission("k2", "docs", CapacityPool::Reads, two_step()),
        NOW,
    )
    .unwrap();
    let err = rt
        .admit(
            admission("k3", "docs", CapacityPool::Reads, two_step()),
            NOW,
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            RuntimeError::Busy {
                limit: "per_domain_operations",
                ..
            }
        ),
        "{err}"
    );
    // Namespace-wide operations: 4.
    rt.admit(
        admission("k4", "code", CapacityPool::Reads, two_step()),
        NOW,
    )
    .unwrap();
    rt.admit(
        admission("k5", "ops", CapacityPool::Maintenance, two_step()),
        NOW,
    )
    .unwrap();
    let err = rt
        .admit(
            admission("k6", "misc", CapacityPool::Reads, two_step()),
            NOW,
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            RuntimeError::Busy {
                limit: "max_operations",
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(
        rt.list("ctl").len(),
        4,
        "a refused admission queued nothing"
    );
    // Retry and deadline limits.
    let err = rt
        .admit(
            admission(
                "k7",
                "misc",
                CapacityPool::Reads,
                definition(vec![step("a", "retrieval", &[])], 9),
            ),
            NOW,
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            RuntimeError::Busy {
                limit: "retry.max_attempts",
                ..
            }
        ),
        "{err}"
    );
    let mut far = definition(vec![step("a", "retrieval", &[])], 1);
    far.deadline_at = NOW + 1_000_000;
    let err = rt
        .admit(admission("k8", "misc", CapacityPool::Reads, far), NOW)
        .unwrap_err();
    assert!(
        matches!(
            err,
            RuntimeError::Busy {
                limit: "deadline_secs",
                ..
            }
        ),
        "{err}"
    );
    let mut past = definition(vec![step("a", "retrieval", &[])], 1);
    past.deadline_at = NOW - 1;
    let err = rt
        .admit(admission("k9", "misc", CapacityPool::Reads, past), NOW)
        .unwrap_err();
    assert!(matches!(err, RuntimeError::DeadlineExpired { .. }), "{err}");
    // No limits declared: nothing is admitted.
    let bare = ContextOperationRuntime::open(&scratch("bare"), NOW).unwrap();
    let err = bare
        .admit(admission("k", "d", CapacityPool::Reads, two_step()), NOW)
        .unwrap_err();
    assert!(matches!(err, RuntimeError::NoNamespaceLimits(_)), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_crash_at_the_admission_boundary_leaves_the_operation_either_absent_or_whole() {
    for boundary_before in [true, false] {
        let dir = scratch("admit-crash");
        {
            let rt = open(&dir, NOW);
            let point = if boundary_before {
                Boundary::AdmissionOperation.before()
            } else {
                Boundary::AdmissionOperation.after()
            };
            arm_fault(point, FaultKind::Crash);
            let out = rt.admit(admission("k", "docs", CapacityPool::Reads, two_step()), NOW);
            let tripped = disarm_faults();
            assert!(out.is_err(), "the crash surfaces");
            assert_eq!(tripped.len(), 1, "the point was reached");
        }
        let rt = open(&dir, NOW + 1);
        let listed = rt.list("ctl");
        if boundary_before {
            assert!(listed.is_empty(), "nothing recorded before the record");
        } else {
            assert_eq!(listed.len(), 1, "the record is whole after the write");
            assert_eq!(listed[0].state, "queued");
            // A retry of the same admission recovers it rather than queueing twice.
            let again = rt
                .admit(
                    admission("k", "docs", CapacityPool::Reads, two_step()),
                    NOW + 1,
                )
                .unwrap();
            assert!(again.recovered);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_lease_runs_the_sequential_plan_under_a_fence_and_a_superseded_fence_cannot_report() {
    let dir = scratch("lease");
    let rt = open(&dir, NOW);
    let id = rt
        .admit(admission("k", "docs", CapacityPool::Reads, two_step()), NOW)
        .unwrap()
        .operation_id;
    let lease = rt.lease(id, "executor-a", 60, NOW).unwrap();
    assert_eq!(lease.fence, 1);
    assert_eq!(
        rt.get(id).unwrap().state,
        OperationState::Running {
            step: "gather".into()
        }
    );
    assert_eq!(rt.get(id).unwrap().attempt, 1);
    // A live lease is not re-granted.
    let err = rt.lease(id, "executor-b", 60, NOW + 1).unwrap_err();
    assert!(matches!(err, RuntimeError::LeaseHeld { .. }), "{err}");
    // The first step succeeds: the operation stays running, on the next step.
    let state = rt
        .report_step(
            id,
            lease.fence,
            StepConclusion::Success,
            Some("d1".repeat(32)),
            Usage {
                tokens: 100,
                ..Default::default()
            },
            NOW + 5,
        )
        .unwrap();
    assert_eq!(
        state,
        OperationState::Running {
            step: "write".into()
        }
    );
    // A stale executor with an old fence is refused once the lease lapses
    // and a new one is granted.
    let late = rt.lease(id, "executor-b", 60, NOW + 61).unwrap();
    assert_eq!(
        late.fence, 2,
        "a lapsed lease is replaced under a new fence"
    );
    let err = rt
        .report_step(
            id,
            lease.fence,
            StepConclusion::Success,
            None,
            Usage::default(),
            NOW + 62,
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            RuntimeError::FenceSuperseded {
                presented: 1,
                current: 2
            }
        ),
        "{err}"
    );
    // The final step retains its output: candidate ready, then validation.
    let state = rt
        .report_step(
            id,
            late.fence,
            StepConclusion::Success,
            Some("e2".repeat(32)),
            Usage {
                cost_units: 3,
                ..Default::default()
            },
            NOW + 70,
        )
        .unwrap();
    assert_eq!(
        state,
        OperationState::CandidateReady {
            candidate_digest: "e2".repeat(32)
        }
    );
    assert_eq!(
        rt.start_validation(id, NOW + 71).unwrap(),
        OperationState::Validating {
            candidate_digest: "e2".repeat(32)
        }
    );
    assert_eq!(
        rt.accept(id, Some("receipt-1".into()), NOW + 72).unwrap(),
        OperationState::Completed {
            publication_receipt: Some("receipt-1".into())
        }
    );
    let record = rt.get(id).unwrap();
    assert_eq!(record.usage.tokens, 100);
    assert_eq!(record.usage.cost_units, 3);
    assert_eq!(record.output_digests.len(), 2);
    assert!(record.state.is_terminal());
    let usage = rt.domain_usage("ctl");
    assert_eq!(usage["docs"].operations, 1);
    assert_eq!(usage["docs"].usage.tokens, 100);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_step_waits_and_retries_within_its_policy_then_fails_by_name() {
    let dir = scratch("retry");
    let rt = open(&dir, NOW);
    let def = definition(vec![step("a", "distillation", &[])], 2);
    let id = rt
        .admit(admission("k", "docs", CapacityPool::Maintenance, def), NOW)
        .unwrap()
        .operation_id;
    let l1 = rt.lease(id, "x", 60, NOW).unwrap();
    let state = rt
        .report_step(
            id,
            l1.fence,
            StepConclusion::Failure,
            None,
            Usage::default(),
            NOW + 1,
        )
        .unwrap();
    assert!(
        matches!(state, OperationState::Waiting { until, .. } if until == NOW + 1 + 30),
        "{state:?}"
    );
    assert!(
        matches!(
            rt.make_eligible(id, NOW + 2),
            Err(RuntimeError::InvalidTransition(_))
        ),
        "not eligible before the backoff"
    );
    assert_eq!(
        rt.make_eligible(id, NOW + 40).unwrap(),
        OperationState::Queued
    );
    let l2 = rt.lease(id, "x", 60, NOW + 40).unwrap();
    assert_eq!(rt.get(id).unwrap().attempt, 2);
    let state = rt
        .report_step(
            id,
            l2.fence,
            StepConclusion::TimedOut,
            None,
            Usage::default(),
            NOW + 41,
        )
        .unwrap();
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    assert!(rt
        .get(id)
        .unwrap()
        .last_error
        .unwrap()
        .contains("retries exhausted"));
    // A deadline passing before a lease fails the operation by name.
    let mut short = definition(vec![step("a", "retrieval", &[])], 1);
    short.deadline_at = NOW + 10;
    let id2 = rt
        .admit(admission("k2", "docs", CapacityPool::Reads, short), NOW)
        .unwrap()
        .operation_id;
    let err = rt.lease(id2, "x", 60, NOW + 11).unwrap_err();
    assert!(matches!(err, RuntimeError::DeadlineExpired { .. }), "{err}");
    assert!(matches!(
        rt.get(id2).unwrap().state,
        OperationState::Failed { .. }
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn restart_at_every_transition_boundary_requeues_interrupted_work_without_inventing_outputs() {
    let dir = scratch("recover");
    let id = {
        let rt = open(&dir, NOW);
        let id = rt
            .admit(admission("k", "docs", CapacityPool::Reads, two_step()), NOW)
            .unwrap()
            .operation_id;
        let lease = rt.lease(id, "executor-a", 60, NOW).unwrap();
        rt.report_step(
            id,
            lease.fence,
            StepConclusion::Success,
            Some("d1".repeat(32)),
            Usage::default(),
            NOW + 5,
        )
        .unwrap();
        // Crash while persisting the next transition: the record is whole
        // either way.
        arm_fault(Boundary::OperationLifecycle.before(), FaultKind::Crash);
        let out = rt.report_step(
            id,
            lease.fence,
            StepConclusion::Success,
            Some("e2".repeat(32)),
            Usage::default(),
            NOW + 6,
        );
        let tripped = disarm_faults();
        assert!(out.is_err() && tripped.len() == 1);
        id
    };
    // "flowd" restarts after the lease lapsed: the running step is requeued,
    // the first step's output stays, the second's was never recorded.
    let rt = open(&dir, NOW + 100);
    let record = rt.get(id).unwrap();
    assert_eq!(
        record.state,
        OperationState::Queued,
        "requeued, not completed"
    );
    assert_eq!(record.attempt, 1, "the attempt count is kept");
    assert_eq!(
        record.output_digests,
        vec!["d1".repeat(32)],
        "no output was invented"
    );
    assert!(record.lease.is_none());
    assert!(record
        .last_error
        .as_deref()
        .unwrap_or_default()
        .contains("interrupted"));
    assert_eq!(record.steps[0].conclusion, Some(StepConclusion::Success));
    assert_eq!(record.steps[1].conclusion, None);
    // The next lease resumes at the step that did not finish.
    let lease = rt.lease(id, "executor-b", 60, NOW + 100).unwrap();
    assert_eq!(lease.fence, 2);
    assert_eq!(
        rt.get(id).unwrap().state,
        OperationState::Running {
            step: "write".into()
        }
    );
    // A restart while a lease is still live leaves the running state alone.
    drop(rt);
    let rt = open(&dir, NOW + 110);
    assert_eq!(
        rt.get(id).unwrap().state,
        OperationState::Running {
            step: "write".into()
        }
    );
    assert!(rt.get(id).unwrap().lease.is_some());
    // Queued stays queued; a candidate stays a candidate (never completed by a restart).
    // The reads pool is held by the live lease above; the candidate uses another.
    let id3 = rt
        .admit(
            admission(
                "k3",
                "code",
                CapacityPool::Maintenance,
                definition(vec![step("a", "retrieval", &[])], 1),
            ),
            NOW + 110,
        )
        .unwrap()
        .operation_id;
    let l3 = rt.lease(id3, "x", 60, NOW + 110).unwrap();
    rt.report_step(
        id3,
        l3.fence,
        StepConclusion::Success,
        Some("f3".repeat(32)),
        Usage::default(),
        NOW + 111,
    )
    .unwrap();
    drop(rt);
    let rt = open(&dir, NOW + 500);
    assert!(matches!(
        rt.get(id3).unwrap().state,
        OperationState::CandidateReady { .. }
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn capacity_pools_are_separate_so_saturated_maintenance_never_starves_capture_or_reads() {
    let dir = scratch("pools");
    let rt = open(&dir, NOW);
    let one = |id: &str, _d: &str| definition(vec![step(id, "compaction", &[])], 1);
    let m1 = rt
        .admit(
            admission("m1", "garden-1", CapacityPool::Maintenance, one("a", "x")),
            NOW,
        )
        .unwrap()
        .operation_id;
    let m2 = rt
        .admit(
            admission("m2", "garden-2", CapacityPool::Maintenance, one("a", "x")),
            NOW,
        )
        .unwrap()
        .operation_id;
    let c1 = rt
        .admit(
            admission("c1", "capture-1", CapacityPool::Capture, one("a", "x")),
            NOW,
        )
        .unwrap()
        .operation_id;
    let r1 = rt
        .admit(
            admission("r1", "reads-1", CapacityPool::Reads, one("a", "x")),
            NOW,
        )
        .unwrap()
        .operation_id;
    rt.lease(m1, "gardener", 60, NOW).unwrap();
    let err = rt.lease(m2, "gardener", 60, NOW).unwrap_err();
    assert!(
        matches!(
            err,
            RuntimeError::Busy {
                limit: "pool_concurrency.maintenance",
                observed: 1,
                declared: 1
            }
        ),
        "{err}"
    );
    // The other pools still admit and lease: explicit backpressure, not starvation.
    rt.lease(c1, "capturer", 60, NOW).unwrap();
    rt.lease(r1, "reader", 60, NOW).unwrap();
    assert_eq!(
        rt.get(m2).unwrap().state,
        OperationState::Queued,
        "refused work stays queued, never dropped"
    );
    // Per-domain concurrency is enforced too.
    let dir2 = scratch("domain-conc");
    let rt2 = open(&dir2, NOW);
    let a = rt2
        .admit(
            admission("a", "docs", CapacityPool::Reads, one("a", "x")),
            NOW,
        )
        .unwrap()
        .operation_id;
    let b = rt2
        .admit(
            admission("b", "docs", CapacityPool::Reads, one("a", "x")),
            NOW,
        )
        .unwrap()
        .operation_id;
    rt2.lease(a, "x", 60, NOW).unwrap();
    let err = rt2.lease(b, "y", 60, NOW).unwrap_err();
    assert!(
        matches!(
            err,
            RuntimeError::Busy {
                limit: "per_domain_concurrency",
                ..
            }
        ),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

#[test]
fn blocked_work_is_visible_with_an_owner_and_a_public_reason_but_never_the_private_label() {
    let dir = scratch("blocked");
    let rt = open(&dir, NOW);
    let id = rt
        .admit(
            admission(
                "k",
                "docs",
                CapacityPool::Reads,
                definition(vec![step("a", "challenge", &[])], 1),
            ),
            NOW,
        )
        .unwrap()
        .operation_id;
    let l = rt.lease(id, "x", 60, NOW).unwrap();
    rt.report_step(
        id,
        l.fence,
        StepConclusion::Success,
        Some("c".repeat(64)),
        Usage::default(),
        NOW + 1,
    )
    .unwrap();
    rt.start_validation(id, NOW + 2).unwrap();
    rt.block(
        id,
        ParkReason {
            owner: "reviewer@team".into(),
            public: "approval required: conflicting evidence on section 3".into(),
            private: Some("customer ACME flagged; legal hold 4471".into()),
        },
        NOW + 3,
    )
    .unwrap();
    let visible = rt.visible(id).unwrap();
    assert_eq!(visible.state, "blocked");
    assert_eq!(visible.park_owner.as_deref(), Some("reviewer@team"));
    assert_eq!(
        visible.blocked_reason.as_deref(),
        Some("approval required: conflicting evidence on section 3")
    );
    let rendered = serde_json::to_string(&visible).unwrap();
    assert!(
        !rendered.contains("ACME") && !rendered.contains("4471"),
        "{rendered}"
    );
    // The record on disk keeps the private label for the owner; a restart keeps the block.
    drop(rt);
    let rt = open(&dir, NOW + 10);
    assert!(matches!(
        rt.get(id).unwrap().state,
        OperationState::Blocked { .. }
    ));
    assert_eq!(
        rt.get(id).unwrap().park.unwrap().private.as_deref(),
        Some("customer ACME flagged; legal hold 4471")
    );
    assert_eq!(rt.resume(id, NOW + 11).unwrap(), OperationState::Queued);
    assert!(rt.visible(id).unwrap().blocked_reason.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cancellation_records_its_fence_before_acknowledging_and_cannot_undo_an_earlier_publication() {
    let dir = scratch("cancel");
    let rt = open(&dir, NOW);
    let id = rt
        .admit(admission("k", "docs", CapacityPool::Reads, two_step()), NOW)
        .unwrap()
        .operation_id;
    let lease = rt.lease(id, "x", 60, NOW).unwrap();
    let state = rt.request_cancel(id, NOW + 1).unwrap();
    assert!(
        matches!(state, OperationState::CancelRequested { fence: 2, .. }),
        "{state:?}"
    );
    let on_disk: OperationRecord = serde_json::from_slice(
        &std::fs::read(
            dir.join("context-operations/ctl/operations")
                .join(format!("{id}.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        on_disk.cancellation_fence,
        Some(2),
        "the fence is durable before the reply"
    );
    // The fenced executor cannot publish a result any more.
    let err = rt
        .report_step(
            id,
            lease.fence,
            StepConclusion::Success,
            Some("z".repeat(64)),
            Usage::default(),
            NOW + 2,
        )
        .unwrap_err();
    assert!(matches!(err, RuntimeError::FenceSuperseded { .. }), "{err}");
    assert_eq!(
        rt.finish_cancel(
            id,
            "container removed; no partial outputs retained",
            NOW + 3
        )
        .unwrap(),
        OperationState::Cancelled {
            disposition: "container removed; no partial outputs retained".into()
        }
    );
    // A queued operation cancels outright.
    let q = rt
        .admit(admission("q", "code", CapacityPool::Reads, two_step()), NOW)
        .unwrap()
        .operation_id;
    assert!(matches!(
        rt.request_cancel(q, NOW + 4).unwrap(),
        OperationState::Cancelled { .. }
    ));
    // A publication receipt found after the fence completes the operation:
    // cancellation reports what was already committed.
    let p = rt
        .admit(
            admission(
                "p",
                "ops",
                CapacityPool::Maintenance,
                definition(vec![step("a", "update", &[])], 1),
            ),
            NOW,
        )
        .unwrap()
        .operation_id;
    let lp = rt.lease(p, "x", 60, NOW).unwrap();
    rt.report_step(
        p,
        lp.fence,
        StepConclusion::Success,
        Some("y".repeat(64)),
        Usage::default(),
        NOW + 5,
    )
    .unwrap();
    rt.start_validation(p, NOW + 6).unwrap();
    assert!(matches!(
        rt.request_cancel(p, NOW + 7).unwrap(),
        OperationState::CancelRequested { .. }
    ));
    assert_eq!(
        rt.cancel_found_publication(p, "receipt-77", NOW + 8)
            .unwrap(),
        OperationState::Completed {
            publication_receipt: Some("receipt-77".into())
        }
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_transition_table_is_exactly_the_section_7_2_diagram() {
    use OperationState as S;
    let running = S::Running { step: "a".into() };
    let ok = |from: &S, ev: Event| transition(from, &ev).is_ok();
    assert!(ok(&S::Queued, Event::LeaseGranted { step: "a".into() }));
    assert!(ok(&S::Queued, Event::CancelFenced { fence: 1 }));
    assert!(ok(
        &running,
        Event::Wait {
            reason: "r".into(),
            until: 1
        }
    ));
    assert!(ok(
        &running,
        Event::OutputRetained {
            candidate_digest: "d".into()
        }
    ));
    assert!(ok(&running, Event::Failed { error: "e".into() }));
    assert!(ok(&running, Event::CancelFenced { fence: 1 }));
    assert!(ok(
        &S::Waiting {
            reason: "r".into(),
            until: 1
        },
        Event::Eligible
    ));
    assert!(ok(
        &S::CandidateReady {
            candidate_digest: "d".into()
        },
        Event::ValidationStarted
    ));
    let validating = S::Validating {
        candidate_digest: "d".into(),
    };
    assert!(ok(
        &validating,
        Event::Accepted {
            publication_receipt: None
        }
    ));
    assert!(ok(
        &validating,
        Event::Superseded {
            reason: "stale".into()
        }
    ));
    assert!(ok(
        &validating,
        Event::Blocked {
            reason: ParkReason {
                owner: "o".into(),
                public: "p".into(),
                private: None
            }
        }
    ));
    assert!(ok(&S::Blocked { reason: "p".into() }, Event::Resumed));
    let cancel_requested = S::CancelRequested {
        fence: 1,
        from: Box::new(running.clone()),
    };
    assert!(ok(
        &cancel_requested,
        Event::CancelCleanup {
            disposition: "d".into()
        }
    ));
    assert!(ok(
        &cancel_requested,
        Event::CancelFoundPublication {
            publication_receipt: "r".into()
        }
    ));
    // Arrows the diagram does not draw are refused.
    assert!(!ok(
        &S::Queued,
        Event::OutputRetained {
            candidate_digest: "d".into()
        }
    ));
    assert!(!ok(
        &S::Queued,
        Event::Accepted {
            publication_receipt: None
        }
    ));
    assert!(!ok(
        &running,
        Event::Accepted {
            publication_receipt: None
        }
    ));
    assert!(!ok(&running, Event::Eligible));
    assert!(!ok(
        &S::Completed {
            publication_receipt: None
        },
        Event::CancelFenced { fence: 9 }
    ));
    assert!(!ok(
        &S::Failed { error: "e".into() },
        Event::LeaseGranted { step: "a".into() }
    ));
    assert!(!ok(
        &S::Cancelled {
            disposition: "d".into()
        },
        Event::Resumed
    ));
    assert!(!ok(
        &S::Blocked { reason: "p".into() },
        Event::Accepted {
            publication_receipt: None
        }
    ));
    assert!(
        !ok(
            &S::CandidateReady {
                candidate_digest: "d".into()
            },
            Event::Accepted {
                publication_receipt: None
            }
        ),
        "acceptance only from validating"
    );
}
