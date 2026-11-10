//! `ctx-purge-withdrawal` across the knowledge store and the operation runtime:
//! the barrier first, then fencing of source-backed operations and staged
//! candidates, then an acknowledgement, then physical cleanup that can stop
//! anywhere and be resumed without readmitting anything.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use contextctl::purge::{Ledger, PurgeSubject};
use contextctl::schema::{Identifier, NamespaceId};
use contextctl::store::*;
use flowd_authority::context_ops::executor::*;
use flowd_authority::context_ops::*;
use forge_flowd::context_publication::*;
use forge_flowd::context_purge::*;
use forge_flowd_protocol::OperationId;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const NOW: u64 = 1_000;
const CAPABILITY: &str = "context-executor/1";
const ROADMAP: &[u8] = b"roadmap v1 SECRET";
const FAQ: &[u8] = b"the public faq";

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-ctx-purge-{name}-{}-{}",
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

fn definition(input: &str) -> OperationDefinition {
    OperationDefinition {
        definition_id: "refresh".into(),
        definition_revision: "r1".into(),
        steps: vec![StepDefinition {
            id: "only".into(),
            kind: "retrieval".into(),
            inputs: vec![input.into()],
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

struct Echo;

impl ContextStepExecutor for Echo {
    fn capability(&self) -> &str {
        CAPABILITY
    }
    fn trust(&self) -> InputTrust {
        InputTrust::EnforcedInput
    }
    fn execute(
        &self,
        r: &StepRequest<'_>,
        _: &Meter,
        _: &CancelToken,
    ) -> Result<Vec<u8>, ExecFailure> {
        // Distinct per input name and content, so each candidate is its own.
        let first = &r.inputs[0];
        Ok(format!(
            "derived from {} {}",
            first.name,
            &contextctl::sha256_hex(&first.bytes)[..8]
        )
        .into_bytes())
    }
}

fn publish_source(store: &NamespaceStore, id: &str, body: &[u8]) {
    let mut tx = store.begin().unwrap();
    store
        .stage_object(
            &mut tx,
            ObjectPath::revision("sources", id, "r1").unwrap(),
            body,
        )
        .unwrap();
    store
        .commit(
            tx,
            CommitRequest {
                principal: "t".into(),
                request_digest: format!("src-{id}"),
                ..CommitRequest::default()
            },
        )
        .unwrap();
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
        runtime
            .declare_limits(
                "ctl",
                NamespaceLimits {
                    max_operations: 16,
                    per_domain_concurrency: 8,
                    per_domain_operations: 16,
                    max_retry_attempts: 3,
                    max_deadline_secs: 100_000,
                    pool_concurrency: PoolReservations {
                        capture: 8,
                        reads: 8,
                        maintenance: 8,
                    },
                },
            )
            .unwrap();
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

    fn admit(&self, key: &str, input: &str) -> OperationId {
        self.runtime
            .admit(
                AdmissionRequest {
                    namespace: "ctl".into(),
                    domain: "d".into(),
                    pool: CapacityPool::Maintenance,
                    causation_id: format!("c-{key}"),
                    idempotency_key: key.into(),
                    request_digest: format!("d-{key}"),
                    definition: definition(input),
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

    /// An operation that ran its step on `bytes` and holds a retained candidate.
    fn ready(&self, key: &str, input_name: &str, bytes: &[u8]) -> (OperationId, u64, String) {
        let op = self.admit(key, input_name);
        let lease = self.runtime.lease(op, "exec", 600, NOW).unwrap();
        let run = ContextStepRunner::new(&self.runtime, &self.candidates, &self.policy)
            .run_step(
                op,
                &lease,
                Arc::new(Echo),
                vec![StepInput {
                    name: input_name.into(),
                    bytes: bytes.to_vec(),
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
        (op, lease.fence, c.digest)
    }

    fn state(&self, op: OperationId) -> &'static str {
        state_name(&self.runtime, op).unwrap()
    }

    fn parts<'a>(&'a self, store: &'a NamespaceStore) -> PurgeParts<'a> {
        PurgeParts {
            runtime: &self.runtime,
            store,
            candidates: &self.candidates,
        }
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn subject() -> PurgeSubject {
    PurgeSubject {
        source_id: "restricted-roadmap".into(),
        artifact_digests: vec![],
    }
}

fn allow(_: &OperationRecord) -> bool {
    true
}

fn request(op: OperationId, fence: u64, digest: &str) -> PublishRequest {
    PublishRequest {
        operation: op,
        fence,
        candidate_digest: digest.into(),
        target: PublicationTarget {
            kind: "projections".into(),
            id: format!("out-{}", &digest[..8]),
            expected_head: None,
        },
        certificate: None,
        principal: "publisher".into(),
    }
}

fn candidate_files(b: &Bench) -> usize {
    std::fs::read_dir(b.dir.join("candidates")).unwrap().count()
}

#[test]
fn a_purge_fences_source_backed_operations_and_discards_staged_candidates_before_it_acknowledges() {
    let b = Bench::new("purge");
    let store = NamespaceStore::open(&b.store_root(), &ns()).unwrap();
    publish_source(&store, "restricted-roadmap", ROADMAP);
    publish_source(&store, "public-faq", FAQ);

    let queued = b.admit("queued", "source:restricted-roadmap");
    let running = b.admit("running", "source:restricted-roadmap");
    b.runtime.lease(running, "exec", 600, NOW).unwrap();
    let (named, named_fence, named_digest) = b.ready("named", "source:restricted-roadmap", ROADMAP);
    // Declared against another name, but fed the source's exact bytes.
    let (tainted, tainted_fence, tainted_digest) = b.ready("tainted", "snapshot", ROADMAP);
    let (unrelated, unrelated_fence, unrelated_digest) =
        b.ready("unrelated", "source:public-faq", FAQ);
    // An operation that finished and published before the purge stays finished.
    let (done, done_fence, done_digest) =
        b.ready("done", "source:public-faq", b"already published");
    Publisher::new(&b.runtime, &store, &b.candidates)
        .publish(&request(done, done_fence, &done_digest), &allow, NOW)
        .unwrap();
    assert_eq!(
        candidate_files(&b),
        8,
        "four candidates, each with bytes and a record"
    );

    let parts = b.parts(&store);
    let ack = purge_source(
        &parts,
        &subject(),
        "b-1",
        "purger",
        PurgeFaults::default(),
        NOW + 1,
    )
    .unwrap();
    assert!(ack.barrier.commit_seq > 0 && !ack.barrier.replayed);
    // Fenced: the queued op is cancelled outright, the others carry a durable fence.
    assert_eq!(b.state(queued), "cancelled");
    assert_eq!(b.state(running), "cancel_requested");
    assert_eq!(b.state(named), "cancel_requested");
    assert_eq!(
        b.state(tainted),
        "cancel_requested",
        "found through the digest of what it read"
    );
    assert_eq!(
        b.state(unrelated),
        "candidate_ready",
        "an unrelated operation is not touched"
    );
    assert_eq!(b.state(done), "completed");
    assert_eq!(ack.operations.len(), 4);
    assert!(ack
        .operations
        .iter()
        .all(|(_, r)| matches!(r, CancelReply::Fenced { .. })));
    // Staged candidates built from withdrawn content are gone; the unrelated one stays.
    assert_eq!(ack.candidates_discarded, 2);
    assert!(
        b.candidates.read(&named_digest).is_none() && b.candidates.read(&tainted_digest).is_none()
    );
    assert!(b.candidates.read(&unrelated_digest).is_some());

    // Nothing the executor still holds can publish.
    for (op, fence, digest) in [
        (named, named_fence, &named_digest),
        (tainted, tainted_fence, &tainted_digest),
    ] {
        let r = Publisher::new(&b.runtime, &store, &b.candidates).publish(
            &request(op, fence, digest),
            &allow,
            NOW + 2,
        );
        assert!(
            matches!(
                r,
                Err(PublishError::Refused(PublicationRefusal::Cancelled { .. }))
                    | Err(PublishError::CandidateUnavailable)
            ),
            "{r:?}"
        );
    }
    // The unrelated one publishes normally.
    let ok = Publisher::new(&b.runtime, &store, &b.candidates)
        .publish(
            &request(unrelated, unrelated_fence, &unrelated_digest),
            &allow,
            NOW + 2,
        )
        .unwrap();
    assert!(matches!(ok, Published::Completed { .. }));

    // The purged source is unreadable, and the cleanup it owes is visible.
    assert_eq!(
        store
            .read_object(&ObjectPath::revision("sources", "restricted-roadmap", "r1").unwrap())
            .unwrap(),
        None
    );
    let owed = pending(&store).unwrap();
    assert_eq!(owed.len(), 1);
    assert_eq!(owed[0].operations_fenced, Some(4));
    assert_eq!(owed[0].candidates_discarded, Some(2));
    assert!(!owed[0].done && store.pending_erasures().objects >= 1);
    // Cleanup runs to the end and closes the ledger.
    let report = run_cleanup(&parts, "b-1").unwrap();
    assert!(report.objects >= 1);
    assert!(pending(&store).unwrap().is_empty());
    assert!(store.pending_erasures() == EraseReport::default());
}

#[test]
fn a_step_is_not_started_on_withdrawn_content() {
    let b = Bench::new("runner");
    let store = NamespaceStore::open(&b.store_root(), &ns()).unwrap();
    publish_source(&store, "restricted-roadmap", ROADMAP);
    let parts = b.parts(&store);
    purge_source(
        &parts,
        &subject(),
        "b-1",
        "purger",
        PurgeFaults::default(),
        NOW,
    )
    .unwrap();
    let op = b.admit("late", "source:public-faq");
    let lease = b.runtime.lease(op, "exec", 600, NOW + 1).unwrap();
    let snapshot = store.snapshot();
    let withdrawn = |digest: &str| snapshot.is_digest_withdrawn(digest);
    let mut runner = ContextStepRunner::new(&b.runtime, &b.candidates, &b.policy);
    runner.withdrawn = Some(&withdrawn);
    let refused = runner.run_step(
        op,
        &lease,
        Arc::new(Echo),
        vec![StepInput {
            name: "source:public-faq".into(),
            bytes: ROADMAP.to_vec(),
        }],
        &Grants::default(),
        &CancelToken::new(),
        NOW + 2,
    );
    assert!(
        matches!(refused, Err(RunError::InputWithdrawn)),
        "{refused:?}"
    );
    // Content that was not withdrawn runs.
    let ok = runner.run_step(
        op,
        &lease,
        Arc::new(Echo),
        vec![StepInput {
            name: "source:public-faq".into(),
            bytes: FAQ.to_vec(),
        }],
        &Grants::default(),
        &CancelToken::new(),
        NOW + 2,
    );
    assert!(ok.is_ok());
}

#[test]
fn a_crash_after_the_barrier_or_after_fencing_is_finished_from_the_ledger_and_the_store_alone() {
    for (name, faults) in [
        (
            "after-barrier",
            PurgeFaults {
                after_barrier: true,
                ..PurgeFaults::default()
            },
        ),
        (
            "after-fencing",
            PurgeFaults {
                after_fencing: true,
                ..PurgeFaults::default()
            },
        ),
    ] {
        let b = Bench::new(name);
        let store = NamespaceStore::open(&b.store_root(), &ns()).unwrap();
        publish_source(&store, "restricted-roadmap", ROADMAP);
        let (named, _, named_digest) = b.ready("named", "source:restricted-roadmap", ROADMAP);
        let parts = b.parts(&store);
        let err = purge_source(&parts, &subject(), "b-1", "purger", faults, NOW).unwrap_err();
        assert!(err.to_string().contains("injected crash"), "{err}");
        // Already unreadable, whatever was or was not finished.
        assert_eq!(
            store
                .read_object(&ObjectPath::revision("sources", "restricted-roadmap", "r1").unwrap())
                .unwrap(),
            None,
            "{name}"
        );
        let owed = pending(&store).unwrap();
        assert_eq!(owed.len(), 1, "{name}");
        assert!(owed[0].barrier_commit.is_some());
        assert_eq!(owed[0].operations_fenced.is_some(), name == "after-fencing");
        // A restart of everything, then resume.
        drop(store);
        let runtime = ContextOperationRuntime::open(&b.dir.join("ops"), NOW + 1).unwrap();
        let store = NamespaceStore::open(&b.store_root(), &ns()).unwrap();
        let parts = PurgeParts {
            runtime: &runtime,
            store: &store,
            candidates: &b.candidates,
        };
        let finished = resume(&parts, NOW + 2).unwrap();
        assert_eq!(finished, ["b-1"], "{name}");
        assert_eq!(
            state_name(&runtime, named).unwrap(),
            "cancel_requested",
            "{name}"
        );
        assert!(
            b.candidates.read(&named_digest).is_none(),
            "{name}: the staged candidate is gone"
        );
        assert!(pending(&store).unwrap().is_empty(), "{name}");
        assert_eq!(store.pending_erasures(), EraseReport::default());
        // Resuming again has nothing to do.
        assert!(resume(&parts, NOW + 3).unwrap().is_empty());
    }
}

#[test]
fn a_crash_before_the_barrier_withdraws_nothing_and_the_purge_can_be_requested_again() {
    let b = Bench::new("before-barrier");
    {
        let store = NamespaceStore::open(&b.store_root(), &ns()).unwrap();
        publish_source(&store, "restricted-roadmap", ROADMAP);
    }
    // The barrier is the next journal append; it fails.
    let store = NamespaceStore::open_with(
        &b.store_root(),
        &ns(),
        Arc::new(FailNth {
            point: FaultPoint::BeforeJournalAppend,
            nth: 1,
            seen: AtomicUsize::new(0),
        }),
        Limits::default(),
    )
    .unwrap();
    let parts = b.parts(&store);
    assert!(purge_source(
        &parts,
        &subject(),
        "b-1",
        "purger",
        PurgeFaults::default(),
        NOW
    )
    .is_err());
    let r1 = ObjectPath::revision("sources", "restricted-roadmap", "r1").unwrap();
    assert!(
        store.read_object(&r1).unwrap().is_some(),
        "an unacknowledged purge withdrew nothing"
    );
    // Resume leaves a purge that never became real alone.
    assert!(resume(&parts, NOW + 1).unwrap().is_empty());
    // The retry (the fault was one-shot) goes through, under a new barrier id.
    let ack = purge_source(
        &parts,
        &subject(),
        "b-2",
        "purger",
        PurgeFaults::default(),
        NOW + 2,
    )
    .unwrap();
    assert!(ack.barrier.commit_seq > 0);
    assert_eq!(store.read_object(&r1).unwrap(), None);
}

#[test]
fn racing_a_purge_against_candidate_acceptance_never_publishes_after_the_barrier() {
    for round in 0..30u64 {
        let b = Bench::new(&format!("race-{round}"));
        let store = Arc::new(NamespaceStore::open(&b.store_root(), &ns()).unwrap());
        publish_source(&store, "restricted-roadmap", ROADMAP);
        let (op, fence, digest) = b.ready("tainted", "snapshot", ROADMAP);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (published, purged) = std::thread::scope(|s| {
            let p = s.spawn(|| {
                barrier.wait();
                if round % 3 == 1 {
                    std::thread::sleep(std::time::Duration::from_micros(300));
                }
                Publisher::new(&b.runtime, &store, &b.candidates).publish(
                    &request(op, fence, &digest),
                    &allow,
                    NOW,
                )
            });
            let q = s.spawn(|| {
                barrier.wait();
                if round % 3 == 2 {
                    std::thread::sleep(std::time::Duration::from_micros(300));
                }
                purge_source(
                    &b.parts(&store),
                    &subject(),
                    "b-1",
                    "purger",
                    PurgeFaults::default(),
                    NOW + 1,
                )
            });
            (p.join().unwrap(), q.join().unwrap().unwrap())
        });
        let barrier_seq = purged.barrier.commit_seq;
        match published {
            Ok(Published::Completed { commit_seq, .. }) => {
                assert!(
                    commit_seq < barrier_seq,
                    "round {round}: published at {commit_seq}, after the barrier at {barrier_seq}"
                );
            }
            Ok(Published::Superseded { .. })
            | Err(PublishError::Refused(_))
            | Err(PublishError::CandidateUnavailable) => {
                assert_eq!(
                    receipt_for(&store, op),
                    None,
                    "round {round}: refused, yet a receipt exists"
                );
            }
            other => panic!("round {round}: {other:?}"),
        }
        // Whatever happened, no receipt sits after the barrier.
        if let Some(receipt) = receipt_for(&store, op) {
            let seq: u64 = receipt
                .trim_start_matches("commit-")
                .split(':')
                .next()
                .unwrap()
                .parse()
                .unwrap();
            assert!(seq < barrier_seq, "round {round}");
        }
    }
}

#[test]
fn the_ledger_and_the_cleanup_status_carry_counts_never_names() {
    let b = Bench::new("redaction");
    let store = NamespaceStore::open(&b.store_root(), &ns()).unwrap();
    publish_source(&store, "restricted-roadmap", ROADMAP);
    b.ready("named", "source:restricted-roadmap", ROADMAP);
    purge_source(
        &b.parts(&store),
        &subject(),
        "b-1",
        "purger",
        PurgeFaults::default(),
        NOW,
    )
    .unwrap();
    let ledger_text = std::fs::read_to_string(store.root().join("purge/ledger.jsonl")).unwrap();
    assert!(
        !ledger_text.contains("restricted-roadmap") && !ledger_text.contains("roadmap"),
        "{ledger_text}"
    );
    let status = format!("{:?}", pending(&store).unwrap());
    assert!(
        !status.contains("restricted-roadmap") && !status.contains("SECRET"),
        "{status}"
    );
    // The runtime's visible view of a fenced operation names no source either.
    for op in b.runtime.list("ctl") {
        assert!(!format!("{op:?}").contains("restricted-roadmap"), "{op:?}");
    }
    let _ = Ledger::open(store.root()).unwrap();
}
