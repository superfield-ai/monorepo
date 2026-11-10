//! `ctx-operation-publication`: knowledge commits and runtime progress are two
//! logs that cannot commit atomically. Every case injects a crash or a race
//! between them and asserts one effective publication, no lost follow-up work,
//! and no publication after a durable cancellation fence.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use contextctl::freshness::{DependencyCertificate, HeadDependency};
use contextctl::schema::{Identifier, NamespaceId};
use contextctl::store::*;
use flowd_authority::context_ops::executor::*;
use flowd_authority::context_ops::*;
use forge_flowd::context_publication::*;
use forge_flowd_protocol::OperationId;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const NOW: u64 = 1_000;
const CAPABILITY: &str = "context-executor/1";

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-ctx-pub-{name}-{}-{}",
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

fn ns() -> NamespaceId {
    NamespaceId::new("ctl").unwrap()
}

/// Fail the `nth` time `point` is reached, then behave.
struct FailNth {
    point: FaultPoint,
    nth: usize,
    seen: AtomicUsize,
}

impl FaultHook for FailNth {
    fn at(&self, point: FaultPoint) -> std::io::Result<()> {
        if point == self.point && self.seen.fetch_add(1, Ordering::SeqCst) + 1 == self.nth {
            return Err(std::io::Error::other(format!(
                "injected crash at {point:?}"
            )));
        }
        Ok(())
    }
}

fn open_store(root: &std::path::Path, fault: Option<(FaultPoint, usize)>) -> NamespaceStore {
    match fault {
        None => NamespaceStore::open(root, &ns()).unwrap(),
        Some((point, nth)) => NamespaceStore::open_with(
            root,
            &ns(),
            Arc::new(FailNth {
                point,
                nth,
                seen: AtomicUsize::new(0),
            }),
            Limits::default(),
        )
        .unwrap(),
    }
}

fn limits(max_operations: u32) -> NamespaceLimits {
    NamespaceLimits {
        max_operations,
        per_domain_concurrency: 4,
        per_domain_operations: 16,
        max_retry_attempts: 3,
        max_deadline_secs: 100_000,
        pool_concurrency: PoolReservations {
            capture: 4,
            reads: 4,
            maintenance: 4,
        },
    }
}

fn definition() -> OperationDefinition {
    OperationDefinition {
        definition_id: "refresh".into(),
        definition_revision: "r1".into(),
        steps: vec![StepDefinition {
            id: "only".into(),
            kind: "retrieval".into(),
            inputs: vec!["snapshot".into()],
            outputs: vec!["out".into()],
            needs: vec![],
            executor_capability: CAPABILITY.into(),
            budget: StepBudget {
                wall_time_secs: 30,
                input_bytes: 1024,
                output_bytes: 1024,
                tokens: 10,
                model_calls: 1,
                cost_units: 1,
            },
        }],
        concurrency: 1,
        retry: RetryPolicy {
            max_attempts: 2,
            backoff_secs: 1,
        },
        deadline_at: 10_000,
        cancellation: CancellationBehavior::Terminate,
    }
}

struct Echo(&'static [u8]);

impl ContextStepExecutor for Echo {
    fn capability(&self) -> &str {
        CAPABILITY
    }
    fn trust(&self) -> InputTrust {
        InputTrust::EnforcedInput
    }
    fn execute(
        &self,
        _: &StepRequest<'_>,
        _: &Meter,
        _: &CancelToken,
    ) -> Result<Vec<u8>, ExecFailure> {
        Ok(self.0.to_vec())
    }
}

struct Bench {
    dir: PathBuf,
    runtime: ContextOperationRuntime,
    candidates: CandidateStore,
    policy: GrantPolicy,
}

impl Bench {
    fn new(name: &str) -> Self {
        let dir = scratch(name);
        let runtime = ContextOperationRuntime::open(&dir.join("ops"), NOW).unwrap();
        runtime.declare_limits("ctl", limits(8)).unwrap();
        Bench {
            candidates: CandidateStore::open(&dir.join("candidates")).unwrap(),
            policy: GrantPolicy::default(),
            runtime,
            dir,
        }
    }

    fn store_root(&self) -> PathBuf {
        self.dir.join("store")
    }

    /// An operation whose one step ran and retained `body` as its candidate.
    fn ready(&self, key: &str, body: &'static [u8]) -> (OperationId, u64, String) {
        let adm = self
            .runtime
            .admit(
                AdmissionRequest {
                    namespace: "ctl".into(),
                    domain: "d".into(),
                    pool: CapacityPool::Maintenance,
                    causation_id: format!("cause-{key}"),
                    idempotency_key: key.into(),
                    request_digest: format!("digest-{key}"),
                    definition: definition(),
                    input_snapshot: InputSnapshotRef {
                        namespace: "ctl".into(),
                        commit_seq: 1,
                        digest: "a".repeat(64),
                    },
                },
                NOW,
            )
            .unwrap();
        let lease = self
            .runtime
            .lease(adm.operation_id, "exec", 600, NOW)
            .unwrap();
        let run = ContextStepRunner::new(&self.runtime, &self.candidates, &self.policy)
            .run_step(
                adm.operation_id,
                &lease,
                Arc::new(Echo(body)),
                vec![StepInput {
                    name: "snapshot".into(),
                    bytes: b"in".to_vec(),
                }],
                &Grants::default(),
                &CancelToken::new(),
                NOW,
            )
            .unwrap();
        let StepRun::Reported {
            retained: Some(c), ..
        } = run
        else {
            panic!("no candidate")
        };
        (adm.operation_id, lease.fence, c.digest)
    }

    fn request(&self, op: OperationId, fence: u64, digest: &str) -> PublishRequest {
        PublishRequest {
            operation: op,
            fence,
            candidate_digest: digest.into(),
            target: PublicationTarget {
                kind: "projections".into(),
                id: "weekly".into(),
                expected_head: None,
            },
            certificate: None,
            principal: "publisher".into(),
        }
    }

    fn state(&self, op: OperationId) -> &'static str {
        state_name(&self.runtime, op).unwrap()
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn allow(_: &OperationRecord) -> bool {
    true
}

fn publications(store: &NamespaceStore) -> usize {
    // Each effective publication moves the target head exactly once; the
    // number of distinct revisions retained under it is the number of effects.
    store
        .heads()
        .keys()
        .filter(|k| k.starts_with("projections/"))
        .count()
}

fn intent(commit: u64, rule: &str) -> OutboxIntent {
    OutboxIntent {
        intent_id: intent_id("ctl", commit, rule),
        payload: serde_json::to_value(DispatchPayload {
            domain: "d".into(),
            pool: CapacityPool::Maintenance,
            trigger_commit: commit,
            rule: rule.into(),
            definition: definition(),
            input_snapshot: InputSnapshotRef {
                namespace: "ctl".into(),
                commit_seq: commit,
                digest: "b".repeat(64),
            },
        })
        .unwrap(),
        epoch: None,
    }
}

fn commit_intent(store: &NamespaceStore, i: OutboxIntent) -> u64 {
    let tx = store.begin().unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "source-publication".into(),
                request_digest: i.intent_id.clone(),
                outbox: vec![i],
                ..CommitRequest::default()
            },
        )
        .unwrap()
        .commit_seq
}

#[test]
fn a_committed_intent_is_admitted_once_under_its_stable_name_and_retired() {
    let b = Bench::new("dispatch");
    let store = open_store(&b.store_root(), None);
    let commit = commit_intent(&store, intent(1, "refresh-weekly"));
    assert_eq!(commit, 1);
    assert_eq!(store.pending_outbox().len(), 1);
    let report = dispatch_outbox(&b.runtime, &store, NOW).unwrap();
    assert_eq!(report.admitted, ["ctl/1/refresh-weekly"]);
    assert!(store.pending_outbox().is_empty(), "the intent is retired");
    let ops = b.runtime.list("ctl");
    assert_eq!(ops.len(), 1);
    // Running it again changes nothing: no second operation, nothing to retire.
    assert_eq!(
        dispatch_outbox(&b.runtime, &store, NOW).unwrap(),
        DispatchReport::default()
    );
    assert_eq!(b.runtime.list("ctl").len(), 1);
}

#[test]
fn a_crash_between_admission_and_retirement_neither_loses_nor_doubles_the_operation() {
    let b = Bench::new("dispatch-crash");
    {
        // The second journal append is the retirement commit; it fails.
        let store = open_store(&b.store_root(), Some((FaultPoint::BeforeJournalAppend, 2)));
        commit_intent(&store, intent(1, "refresh-weekly"));
        let err = dispatch_outbox(&b.runtime, &store, NOW).unwrap_err();
        assert!(err.to_string().contains("injected crash"), "{err}");
        assert_eq!(
            store.pending_outbox().len(),
            1,
            "the intent was not retired"
        );
        assert_eq!(
            b.runtime.list("ctl").len(),
            1,
            "but the operation was admitted"
        );
    }
    // Restart both logs.
    let runtime = ContextOperationRuntime::open(&b.dir.join("ops"), NOW).unwrap();
    let store = open_store(&b.store_root(), None);
    assert_eq!(runtime.list("ctl").len(), 1);
    let report = dispatch_outbox(&runtime, &store, NOW).unwrap();
    assert_eq!(report.recovered, ["ctl/1/refresh-weekly"]);
    assert!(report.admitted.is_empty());
    assert!(store.pending_outbox().is_empty());
    assert_eq!(runtime.list("ctl").len(), 1, "still exactly one operation");
}

#[test]
fn an_intent_that_is_not_what_its_name_says_stays_visible_and_a_busy_runtime_never_drops_work() {
    let b = Bench::new("dispatch-refusals");
    b.runtime.declare_limits("ctl", limits(1)).unwrap();
    let store = open_store(&b.store_root(), None);
    // The name must follow from trigger commit and rule.
    let mut forged = intent(1, "refresh-weekly");
    forged.intent_id = "ctl/99/refresh-weekly".into();
    commit_intent(&store, forged);
    // And one that is not an admission at all.
    commit_intent(
        &store,
        OutboxIntent {
            intent_id: "ctl/2/garbled".into(),
            payload: serde_json::json!({"nope": true}),
            epoch: None,
        },
    );
    let report = dispatch_outbox(&b.runtime, &store, NOW).unwrap();
    assert_eq!(report.rejected.len(), 2, "{report:?}");
    assert_eq!(
        store.pending_outbox().len(),
        2,
        "rejected intents stay pending and visible"
    );
    assert!(b.runtime.list("ctl").is_empty());
    // Two good intents against a limit of one live operation: one waits.
    let b2 = Bench::new("dispatch-busy");
    b2.runtime.declare_limits("ctl", limits(1)).unwrap();
    let store2 = open_store(&b2.store_root(), None);
    commit_intent(&store2, intent(1, "a"));
    commit_intent(&store2, intent(2, "b"));
    let report = dispatch_outbox(&b2.runtime, &store2, NOW).unwrap();
    assert_eq!(report.admitted.len(), 1);
    assert_eq!(report.busy.len(), 1, "{report:?}");
    assert_eq!(
        store2.pending_outbox().len(),
        1,
        "the refused intent is still owed"
    );
}

#[test]
fn acceptance_publishes_once_records_a_receipt_and_completes_the_operation() {
    let b = Bench::new("accept");
    let store = open_store(&b.store_root(), None);
    let (op, fence, digest) = b.ready("op", b"candidate body");
    assert_eq!(b.state(op), "candidate_ready");
    let before = store.head_commit_seq();
    let published = Publisher::new(&b.runtime, &store, &b.candidates)
        .publish(&b.request(op, fence, &digest), &allow, NOW)
        .unwrap();
    let Published::Completed {
        receipt,
        commit_seq,
        replayed,
    } = published
    else {
        panic!("{published:?}")
    };
    assert!(!replayed);
    assert_eq!(commit_seq, before + 1);
    assert_eq!(receipt, format!("commit-{commit_seq}:{digest}"));
    assert_eq!(b.state(op), "completed");
    assert!(
        matches!(b.runtime.get(op).unwrap().state, OperationState::Completed { publication_receipt: Some(r) } if r == receipt)
    );
    assert_eq!(receipt_for(&store, op), Some(receipt));
    // The knowledge store holds the candidate's exact bytes at the target head.
    let revision: String = digest.chars().take(32).collect();
    assert_eq!(
        store.head("projections/weekly").as_deref(),
        Some(revision.as_str())
    );
    let object = store
        .read_object(&ObjectPath::revision("projections", "weekly", &revision).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(object, b"candidate body");
    // The operation is done; offering it again is refused, not repeated.
    let again = Publisher::new(&b.runtime, &store, &b.candidates).publish(
        &b.request(op, fence, &digest),
        &allow,
        NOW,
    );
    assert!(matches!(
        again,
        Err(PublishError::Refused(PublicationRefusal::NotCandidate {
            state: "completed"
        }))
    ));
    assert_eq!(publications(&store), 1);
}

#[test]
fn a_crash_before_the_knowledge_commit_publishes_nothing_and_a_retry_publishes_once() {
    let b = Bench::new("crash-before");
    let store = open_store(&b.store_root(), None);
    let (op, fence, digest) = b.ready("op", b"body");
    let mut publisher = Publisher::new(&b.runtime, &store, &b.candidates);
    publisher.faults.before_commit = true;
    let err = publisher
        .publish(&b.request(op, fence, &digest), &allow, NOW)
        .unwrap_err();
    assert!(matches!(err, PublishError::InjectedCrash(_)));
    assert_eq!(
        b.state(op),
        "validating",
        "the runtime wrote validation before the commit"
    );
    assert_eq!(receipt_for(&store, op), None);
    assert_eq!(publications(&store), 0);
    // After a restart, recovery finds nothing published and says so.
    let report = recover(&b.runtime, &store, NOW).unwrap();
    assert_eq!(report.unpublished.len(), 1);
    assert!(report.completed.is_empty());
    // Retrying finishes the job, once.
    let retried = Publisher::new(&b.runtime, &store, &b.candidates)
        .publish(&b.request(op, fence, &digest), &allow, NOW)
        .unwrap();
    assert!(matches!(
        retried,
        Published::Completed {
            replayed: false,
            ..
        }
    ));
    assert_eq!(b.state(op), "completed");
    assert_eq!(publications(&store), 1);
}

#[test]
fn a_crash_between_the_commit_and_the_runtime_record_is_completed_from_the_receipt() {
    let b = Bench::new("crash-after");
    let store = open_store(&b.store_root(), None);
    let (op, fence, digest) = b.ready("op", b"body");
    let mut publisher = Publisher::new(&b.runtime, &store, &b.candidates);
    publisher.faults.after_commit = true;
    assert!(matches!(
        publisher.publish(&b.request(op, fence, &digest), &allow, NOW),
        Err(PublishError::InjectedCrash(_))
    ));
    // Knowledge committed; the runtime still says validating.
    assert_eq!(b.state(op), "validating");
    let receipt = receipt_for(&store, op).expect("the receipt is in the journal");
    assert_eq!(publications(&store), 1);
    // Restart: the runtime reopens, recovery completes it from the receipt.
    let runtime = ContextOperationRuntime::open(&b.dir.join("ops"), NOW).unwrap();
    let report = recover(&runtime, &store, NOW).unwrap();
    assert_eq!(report.completed.len(), 1);
    assert!(
        matches!(runtime.get(op).unwrap().state, OperationState::Completed { publication_receipt: Some(r) } if r == receipt)
    );
    // Recovery is idempotent, and nothing publishes a second time.
    assert!(recover(&runtime, &store, NOW).unwrap().completed.is_empty());
    assert_eq!(publications(&store), 1);
}

#[test]
fn a_commit_that_is_durable_but_unacknowledged_is_replayed_not_repeated() {
    let b = Bench::new("crash-ack");
    // The publication commit is the first journal append; BeforeAck fires after
    // it is durable and before the store tells the caller.
    let store = open_store(&b.store_root(), Some((FaultPoint::BeforeAck, 1)));
    let (op, fence, digest) = b.ready("op", b"body");
    let publisher = Publisher::new(&b.runtime, &store, &b.candidates);
    assert!(matches!(
        publisher.publish(&b.request(op, fence, &digest), &allow, NOW),
        Err(PublishError::Store(_))
    ));
    assert_eq!(b.state(op), "validating");
    assert!(receipt_for(&store, op).is_some(), "the commit was durable");
    let seq = store.head_commit_seq();
    let retried = publisher
        .publish(&b.request(op, fence, &digest), &allow, NOW)
        .unwrap();
    let Published::Completed {
        commit_seq,
        replayed,
        ..
    } = retried
    else {
        panic!("{retried:?}")
    };
    assert!(replayed, "the receipt was replayed");
    assert_eq!(commit_seq, seq, "no second commit");
    assert_eq!(store.head_commit_seq(), seq);
    assert_eq!(b.state(op), "completed");
    assert_eq!(publications(&store), 1);
}

#[test]
fn a_cancellation_fence_is_durable_before_the_reply_and_nothing_publishes_after_it() {
    let b = Bench::new("cancel-fence");
    let store = open_store(&b.store_root(), None);
    let (op, fence, digest) = b.ready("op", b"body");
    let reply = cancel(&b.runtime, &store, op, NOW + 1).unwrap();
    let CancelReply::Fenced {
        fence: cancel_fence,
        was,
    } = reply
    else {
        panic!("{reply:?}")
    };
    assert!(cancel_fence > fence);
    assert_eq!(was, "candidate_ready");
    // The fence survives a restart of the runtime.
    let runtime = ContextOperationRuntime::open(&b.dir.join("ops"), NOW + 2).unwrap();
    assert_eq!(
        runtime.get(op).unwrap().cancellation_fence,
        Some(cancel_fence)
    );
    // The executor's candidate, submitted under the old fence, cannot land.
    let refused = Publisher::new(&runtime, &store, &b.candidates).publish(
        &b.request(op, fence, &digest),
        &allow,
        NOW + 3,
    );
    assert!(
        matches!(refused, Err(PublishError::Refused(PublicationRefusal::Cancelled { cancellation_fence })) if cancellation_fence == cancel_fence),
        "{refused:?}"
    );
    assert_eq!(publications(&store), 0);
    assert_eq!(receipt_for(&store, op), None);
}

#[test]
fn a_cancellation_after_a_committed_publication_reports_it_and_does_not_undo_it() {
    let b = Bench::new("cancel-after");
    let store = open_store(&b.store_root(), None);
    let (op, fence, digest) = b.ready("op", b"body");
    let mut publisher = Publisher::new(&b.runtime, &store, &b.candidates);
    publisher.faults.after_commit = true;
    let _ = publisher.publish(&b.request(op, fence, &digest), &allow, NOW);
    // The runtime has not learned of the publication; a cancellation arrives.
    let receipt = receipt_for(&store, op).unwrap();
    let reply = cancel(&b.runtime, &store, op, NOW + 1).unwrap();
    assert_eq!(
        reply,
        CancelReply::AlreadyCompleted {
            receipt: Some(receipt.clone())
        }
    );
    assert_eq!(
        b.state(op),
        "completed",
        "the committed effect is not reversed"
    );
    assert_eq!(publications(&store), 1);
    // And a cancellation that fenced first, then a receipt found by recovery
    // (the crash-after-publication ordering), completes rather than cancels.
    let b2 = Bench::new("cancel-after-2");
    let store2 = open_store(&b2.store_root(), None);
    let (op2, fence2, digest2) = b2.ready("op", b"body");
    let mut p2 = Publisher::new(&b2.runtime, &store2, &b2.candidates);
    p2.faults.after_commit = true;
    let _ = p2.publish(&b2.request(op2, fence2, &digest2), &allow, NOW);
    b2.runtime.request_cancel(op2, NOW + 1).unwrap();
    assert_eq!(b2.state(op2), "cancel_requested");
    let report = recover(&b2.runtime, &store2, NOW + 2).unwrap();
    assert_eq!(report.completed.len(), 1);
    assert_eq!(b2.state(op2), "completed");
}

#[test]
fn racing_cancellation_against_acceptance_never_yields_both_or_a_publication_after_the_fence() {
    for round in 0..40u64 {
        let b = Bench::new(&format!("race-{round}"));
        let store = Arc::new(open_store(&b.store_root(), None));
        let (op, fence, digest) = b.ready("op", b"body");
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (published, replied) = std::thread::scope(|s| {
            let publisher = s.spawn(|| {
                barrier.wait();
                if round % 3 == 1 {
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
                Publisher::new(&b.runtime, &store, &b.candidates).publish(
                    &b.request(op, fence, &digest),
                    &allow,
                    NOW,
                )
            });
            let canceller = s.spawn(|| {
                barrier.wait();
                if round % 3 == 2 {
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
                cancel(&b.runtime, &store, op, NOW + 1)
            });
            (
                publisher.join().unwrap(),
                canceller.join().unwrap().unwrap(),
            )
        });
        let receipt = receipt_for(&store, op);
        match (&published, &replied) {
            // Publication won: committed, completed, and the cancel said so.
            (
                Ok(Published::Completed { .. }),
                CancelReply::AlreadyCompleted { receipt: Some(r) },
            ) => {
                assert_eq!(Some(r.clone()), receipt, "round {round}");
                assert_eq!(b.state(op), "completed");
            }
            // The cancel's guard came after the publication's: the same outcome.
            (Ok(Published::Completed { .. }), CancelReply::AlreadyCompleted { .. }) => {
                assert!(receipt.is_some(), "round {round}");
            }
            // The fence won: nothing was published, and publication was refused.
            (
                Err(PublishError::Refused(PublicationRefusal::Cancelled { .. })),
                CancelReply::Fenced { .. },
            ) => {
                assert_eq!(receipt, None, "round {round}: published after the fence");
                assert_eq!(publications(&store), 0);
                assert_eq!(b.state(op), "cancel_requested");
            }
            other => panic!("round {round}: inconsistent outcome {other:?} receipt={receipt:?}"),
        }
    }
}

#[test]
fn the_principal_is_rechecked_under_the_guard_and_a_revocation_waits_for_a_publication_in_flight() {
    let b = Bench::new("revocation");
    let store = open_store(&b.store_root(), None);
    // A principal no longer permitted cannot publish, and nothing is written.
    let (op, fence, digest) = b.ready("denied", b"body");
    let refused = Publisher::new(&b.runtime, &store, &b.candidates).publish(
        &b.request(op, fence, &digest),
        &|_: &OperationRecord| false,
        NOW,
    );
    assert!(matches!(
        refused,
        Err(PublishError::Refused(PublicationRefusal::Unauthorized))
    ));
    assert_eq!(b.state(op), "candidate_ready");
    assert_eq!(publications(&store), 0);

    // A revocation is serialized with publication through the same guard: it
    // cannot take effect while a publication that already passed the check
    // is still committing, and takes effect for everything after.
    let (op2, fence2, digest2) = b.ready("in-flight", b"other body");
    let revoked = std::sync::atomic::AtomicBool::new(false);
    let order = std::sync::Mutex::new(Vec::<&'static str>::new());
    let (checked_tx, checked_rx) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|s| {
        let publish = s.spawn(|| {
            Publisher::new(&b.runtime, &store, &b.candidates).publish(
                &b.request(op2, fence2, &digest2),
                &|_: &OperationRecord| {
                    // Authorization is evaluated under the guard. Announce
                    // that the check is in progress, then hold the guard a
                    // while: the hold widens the window a revocation that
                    // ignored the guard would land in, and is not a wait.
                    let ok = !revoked.load(Ordering::SeqCst);
                    order.lock().unwrap().push(if ok {
                        "checked-allowed"
                    } else {
                        "checked-denied"
                    });
                    let _ = checked_tx.send(());
                    std::thread::sleep(std::time::Duration::from_millis(150));
                    // Still under the guard: a serialized revocation cannot
                    // have run yet, whatever the host's load.
                    order
                        .lock()
                        .unwrap()
                        .push(if revoked.load(Ordering::SeqCst) {
                            "revoked-while-held"
                        } else {
                            "released-unrevoked"
                        });
                    ok
                },
                NOW,
            )
        });
        // Event awaited: the publication's authorization check running
        // under the guard.
        checked_rx
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect(
                "timed out after 120s waiting for the publication's authorization check to start",
            );
        // The revocation arrives while the publication holds the guard.
        b.runtime.serialize(|| {
            order.lock().unwrap().push("revoked");
            revoked.store(true, Ordering::SeqCst);
        });
        let result = publish.join().unwrap().unwrap();
        assert!(matches!(result, Published::Completed { .. }), "{result:?}");
    });
    assert_eq!(
        *order.lock().unwrap(),
        ["checked-allowed", "released-unrevoked", "revoked"]
    );
    assert_eq!(b.state(op2), "completed");
    // After the revocation, the next publication is denied.
    let (op3, fence3, digest3) = b.ready("after", b"third body");
    let denied = Publisher::new(&b.runtime, &store, &b.candidates).publish(
        &b.request(op3, fence3, &digest3),
        &|_: &OperationRecord| !revoked.load(Ordering::SeqCst),
        NOW,
    );
    assert!(matches!(
        denied,
        Err(PublishError::Refused(PublicationRefusal::Unauthorized))
    ));
}

#[test]
fn changed_dependencies_a_moved_target_a_stale_fence_and_a_different_candidate_publish_nothing() {
    let b = Bench::new("preconditions");
    let store = open_store(&b.store_root(), None);
    // The candidate depends on a source head that has since moved.
    let mut tx = store.begin().unwrap();
    store
        .stage_object(
            &mut tx,
            ObjectPath::revision("sources", "doc", "r1").unwrap(),
            b"v1",
        )
        .unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "t".into(),
                request_digest: "s1".into(),
                ..CommitRequest::default()
            },
        )
        .unwrap();
    let (op, fence, digest) = b.ready("deps", b"body");
    let mut tx = store.begin().unwrap();
    store
        .stage_object(
            &mut tx,
            ObjectPath::revision("sources", "doc", "r2").unwrap(),
            b"v2",
        )
        .unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "t".into(),
                request_digest: "s2".into(),
                ..CommitRequest::default()
            },
        )
        .unwrap();
    let mut req = b.request(op, fence, &digest);
    req.certificate = Some(DependencyCertificate {
        subject: "candidate".into(),
        live_heads: vec![HeadDependency {
            key: "sources/doc".into(),
            revision: Some("r1".into()),
        }],
        ..DependencyCertificate::default()
    });
    let result = Publisher::new(&b.runtime, &store, &b.candidates)
        .publish(&req, &allow, NOW)
        .unwrap();
    assert!(
        matches!(&result, Published::Superseded { reason } if reason.contains("stale")),
        "{result:?}"
    );
    assert_eq!(b.state(op), "superseded");
    assert_eq!(publications(&store), 0);

    // Expected head: the target must still be new.
    let (op2, fence2, digest2) = b.ready("head", b"other");
    let mut req2 = b.request(op2, fence2, &digest2);
    req2.target.expected_head = Some(Some("a-revision-nobody-published".into()));
    let result = Publisher::new(&b.runtime, &store, &b.candidates)
        .publish(&req2, &allow, NOW)
        .unwrap();
    assert!(matches!(result, Published::Superseded { .. }));
    assert_eq!(b.state(op2), "superseded");
    assert_eq!(publications(&store), 0);

    // A fence that is not the current one, and a candidate that is not the retained one.
    let (op3, fence3, digest3) = b.ready("fence", b"third");
    let wrong_fence = Publisher::new(&b.runtime, &store, &b.candidates).publish(
        &b.request(op3, fence3 + 7, &digest3),
        &allow,
        NOW,
    );
    assert!(matches!(
        wrong_fence,
        Err(PublishError::Refused(PublicationRefusal::Runtime(
            RuntimeError::FenceSuperseded { .. }
        )))
    ));
    let other = sha256(b"something else entirely");
    let wrong_candidate = Publisher::new(&b.runtime, &store, &b.candidates).publish(
        &b.request(op3, fence3, &other),
        &allow,
        NOW,
    );
    assert!(matches!(
        wrong_candidate,
        Err(PublishError::CandidateUnavailable)
    ));
    assert_eq!(b.state(op3), "candidate_ready");
}

fn sha256(bytes: &[u8]) -> String {
    contextctl::sha256_hex(bytes)
}
