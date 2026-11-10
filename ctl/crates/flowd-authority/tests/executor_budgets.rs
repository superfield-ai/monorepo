//! `ctx-executor-budgets`: a leased step runs under the budgets its plan
//! declared, with only the authority it was granted, against a server-built
//! input envelope; a step that fails, overruns or is cancelled never becomes
//! a candidate. Deterministic fake executors stand in for every adapter; the
//! real confined adapter is tested in `crates/flowd`.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use flowd_authority::context_ops::executor::*;
use flowd_authority::context_ops::*;
use forge_flow_model::types::StepConclusion;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-ctx-exec-{name}-{}-{}",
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

const NOW: u64 = 1_000;
const CAPABILITY: &str = "context-executor/1";

fn budget() -> StepBudget {
    StepBudget {
        wall_time_secs: 60,
        input_bytes: 1024,
        output_bytes: 1024,
        tokens: 1000,
        model_calls: 2,
        cost_units: 5,
    }
}

fn step(id: &str, kind: &str, needs: &[&str], budget: StepBudget) -> StepDefinition {
    StepDefinition {
        id: id.into(),
        kind: kind.into(),
        inputs: vec!["snapshot".into()],
        outputs: vec![format!("{id}-out")],
        needs: needs.iter().map(|s| s.to_string()).collect(),
        executor_capability: CAPABILITY.into(),
        budget,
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

fn one_step(b: StepBudget, attempts: u32) -> OperationDefinition {
    definition(vec![step("only", "retrieval", &[], b)], attempts)
}

fn limits() -> NamespaceLimits {
    NamespaceLimits {
        max_operations: 8,
        per_domain_concurrency: 1,
        per_domain_operations: 4,
        max_retry_attempts: 3,
        max_deadline_secs: 100_000,
        pool_concurrency: PoolReservations {
            capture: 2,
            reads: 2,
            maintenance: 2,
        },
    }
}

fn admit(
    rt: &ContextOperationRuntime,
    key: &str,
    domain: &str,
    def: OperationDefinition,
) -> flowd_authority::context_ops::runtime::Admission {
    rt.admit(
        AdmissionRequest {
            namespace: "ctl".into(),
            domain: domain.into(),
            pool: CapacityPool::Maintenance,
            causation_id: format!("cause-{key}"),
            idempotency_key: key.into(),
            request_digest: format!("digest-{key}"),
            definition: def,
            input_snapshot: InputSnapshotRef {
                namespace: "ctl".into(),
                commit_seq: 7,
                digest: "a".repeat(64),
            },
        },
        NOW,
    )
    .unwrap()
}

struct Bench {
    dir: PathBuf,
    rt: ContextOperationRuntime,
    store: CandidateStore,
    policy: GrantPolicy,
}

impl Bench {
    fn new(name: &str) -> Self {
        let dir = scratch(name);
        let rt = ContextOperationRuntime::open(&dir.join("ops"), NOW).unwrap();
        rt.declare_limits("ctl", limits()).unwrap();
        let store = CandidateStore::open(&dir.join("candidates")).unwrap();
        let mut policy = GrantPolicy::default();
        policy.allow(
            CAPABILITY,
            AllowedGrants {
                credentials: ["API_KEY".to_string()].into(),
                tools: ["grep".to_string()].into(),
                egress: Default::default(),
            },
        );
        Bench {
            dir,
            rt,
            store,
            policy,
        }
    }

    fn runner(&self) -> ContextStepRunner<'_> {
        let mut r = ContextStepRunner::new(&self.rt, &self.store, &self.policy);
        r.grace = Duration::from_millis(200);
        r
    }

    fn leased(
        &self,
        key: &str,
        def: OperationDefinition,
    ) -> (flowd_authority_id::OperationId, Lease) {
        let adm = admit(&self.rt, key, key, def);
        let lease = self.rt.lease(adm.operation_id, "exec-a", 600, NOW).unwrap();
        (adm.operation_id, lease)
    }

    fn candidates_on_disk(&self) -> usize {
        std::fs::read_dir(self.dir.join("candidates"))
            .unwrap()
            .count()
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

mod flowd_authority_id {
    pub use forge_flowd_protocol::OperationId;
}

fn input(bytes: &[u8]) -> Vec<StepInput> {
    vec![StepInput {
        name: "snapshot".into(),
        bytes: bytes.to_vec(),
    }]
}

/// What a fake executor does.
#[derive(Clone)]
enum Behaviour {
    Output(Vec<u8>),
    OutputOfSize(usize),
    Fail(String),
    /// Charge this many model calls (tokens, cost each), stopping at the
    /// first refusal and propagating it.
    Calls(Vec<(u64, u64)>),
    /// Charge calls and ignore a refusal, returning output anyway.
    CallsIgnoringRefusal(Vec<(u64, u64)>),
    /// Run until cancelled, then return `Cancelled`.
    UntilCancelled,
    /// Ignore the cancel token for this long.
    Stubborn(Duration),
    Sleep(Duration, Vec<u8>),
}

struct Fake {
    behaviour: Behaviour,
    trust: InputTrust,
    capability: &'static str,
    started: Arc<AtomicUsize>,
    /// Bumped when `execute` returns, whatever it returns. A runner that
    /// waited for its executor can only have the result after this.
    finished: Arc<AtomicUsize>,
    seen_grants: Arc<std::sync::Mutex<Option<Grants>>>,
}

impl Fake {
    fn new(b: Behaviour) -> Self {
        Fake {
            behaviour: b,
            trust: InputTrust::EnforcedInput,
            capability: CAPABILITY,
            started: Arc::new(AtomicUsize::new(0)),
            finished: Arc::new(AtomicUsize::new(0)),
            seen_grants: Arc::new(std::sync::Mutex::new(None)),
        }
    }
}

impl ContextStepExecutor for Fake {
    fn capability(&self) -> &str {
        self.capability
    }
    fn trust(&self) -> InputTrust {
        self.trust
    }
    fn execute(
        &self,
        request: &StepRequest<'_>,
        meter: &Meter,
        cancel: &CancelToken,
    ) -> Result<Vec<u8>, ExecFailure> {
        self.started.fetch_add(1, Ordering::SeqCst);
        *self.seen_grants.lock().unwrap() = Some(request.grants.clone());
        let outcome = match &self.behaviour {
            Behaviour::Output(b) => Ok(b.clone()),
            Behaviour::OutputOfSize(n) => Ok(vec![b'x'; *n]),
            Behaviour::Fail(m) => Err(ExecFailure::Failed(m.clone())),
            Behaviour::Calls(calls) => {
                for (tokens, cost) in calls {
                    meter
                        .charge_model_call(*tokens, *cost)
                        .map_err(ExecFailure::Budget)?;
                }
                Ok(b"done".to_vec())
            }
            Behaviour::CallsIgnoringRefusal(calls) => {
                for (tokens, cost) in calls {
                    let _ = meter.charge_model_call(*tokens, *cost);
                }
                Ok(b"done anyway".to_vec())
            }
            Behaviour::UntilCancelled => {
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(ExecFailure::Cancelled)
            }
            Behaviour::Stubborn(d) => {
                std::thread::sleep(*d);
                Ok(b"too late".to_vec())
            }
            Behaviour::Sleep(d, out) => {
                std::thread::sleep(*d);
                Ok(out.clone())
            }
        };
        self.finished.fetch_add(1, Ordering::SeqCst);
        outcome
    }
}

fn reported(
    run: StepRun,
) -> (
    OperationState,
    StepConclusion,
    Option<RetainedCandidate>,
    Option<String>,
    Usage,
) {
    match run {
        StepRun::Reported {
            state,
            conclusion,
            retained,
            error,
            usage,
        } => (state, conclusion, retained, error, usage),
        other => panic!("expected a reported step, got {other:?}"),
    }
}

#[test]
fn a_two_step_plan_runs_to_a_retained_candidate_with_a_server_built_envelope() {
    let b = Bench::new("success");
    let def = definition(
        vec![
            step("gather", "retrieval", &[], budget()),
            step("write", "update", &["gather"], budget()),
        ],
        1,
    );
    let (id, lease) = b.leased("op", def);
    let exec = Arc::new(Fake::new(Behaviour::Output(b"first".to_vec())));
    let (state, conclusion, retained, error, _) = reported(
        b.runner()
            .run_step(
                id,
                &lease,
                exec,
                input(b"snapshot bytes"),
                &Grants::default(),
                &CancelToken::new(),
                NOW,
            )
            .unwrap(),
    );
    assert_eq!(conclusion, StepConclusion::Success);
    assert!(error.is_none());
    assert!(matches!(state, OperationState::Running { ref step } if step == "write"));
    let first = retained.unwrap();
    // The envelope is the server's: the lease's fence, the pinned snapshot,
    // the digest of every input, and the executor's trust class.
    assert_eq!(first.envelope.fence, lease.fence);
    assert_eq!(first.envelope.operation_id, id);
    assert_eq!(first.envelope.snapshot.commit_seq, 7);
    assert_eq!(first.envelope.inputs.len(), 1);
    assert_eq!(
        first.envelope.inputs[0].digest,
        sha256_hex(b"snapshot bytes")
    );
    assert_eq!(first.envelope.trust, InputTrust::EnforcedInput);
    assert_eq!(first.digest, sha256_hex(b"first"));
    assert_eq!(b.store.read(&first.digest).unwrap(), b"first");
    assert_eq!(
        b.store.record(&first.digest, id, lease.fence).unwrap(),
        first
    );

    let exec = Arc::new(Fake::new(Behaviour::Output(b"final".to_vec())));
    let (state, _, retained, _, _) = reported(
        b.runner()
            .run_step(
                id,
                &lease,
                exec,
                input(b"snapshot bytes"),
                &Grants::default(),
                &CancelToken::new(),
                NOW,
            )
            .unwrap(),
    );
    let digest = sha256_hex(b"final");
    assert_eq!(
        state,
        OperationState::CandidateReady {
            candidate_digest: digest.clone()
        }
    );
    assert_eq!(retained.unwrap().digest, digest);
    assert_eq!(b.rt.get(id).unwrap().output_digests.len(), 2);
}

#[test]
fn an_oversize_output_is_a_failure_and_never_a_candidate() {
    let b = Bench::new("oversize-output");
    let (id, lease) = b.leased("op", one_step(budget(), 1));
    let exec = Arc::new(Fake::new(Behaviour::OutputOfSize(2048)));
    let (state, conclusion, retained, error, usage) = reported(
        b.runner()
            .run_step(
                id,
                &lease,
                exec,
                input(b"x"),
                &Grants::default(),
                &CancelToken::new(),
                NOW,
            )
            .unwrap(),
    );
    assert_eq!(conclusion, StepConclusion::Failure);
    assert!(retained.is_none());
    assert!(error.unwrap().contains("OutputBytes"), "names the budget");
    assert_eq!(usage.output_bytes, 2048, "what it tried is on the record");
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    let record = b.rt.get(id).unwrap();
    assert!(record.output_digests.is_empty());
    assert_eq!(b.candidates_on_disk(), 0, "nothing was retained");
}

#[test]
fn an_oversize_input_is_refused_before_the_executor_starts() {
    let b = Bench::new("oversize-input");
    let (id, lease) = b.leased("op", one_step(budget(), 1));
    let exec = Arc::new(Fake::new(Behaviour::Output(b"never".to_vec())));
    let started = Arc::clone(&exec.started);
    let (_, conclusion, retained, error, usage) = reported(
        b.runner()
            .run_step(
                id,
                &lease,
                exec,
                input(&vec![b'i'; 4096]),
                &Grants::default(),
                &CancelToken::new(),
                NOW,
            )
            .unwrap(),
    );
    assert_eq!(
        started.load(Ordering::SeqCst),
        0,
        "no model resources were spent"
    );
    assert_eq!(conclusion, StepConclusion::Failure);
    assert!(retained.is_none());
    assert!(error.unwrap().contains("InputBytes"));
    assert_eq!(usage.model_calls, 0);
}

#[test]
fn a_failed_step_retries_within_its_policy_then_fails_without_a_candidate() {
    let b = Bench::new("failed");
    let (id, lease) = b.leased("op", one_step(budget(), 2));
    let exec = Arc::new(Fake::new(Behaviour::Fail("tool crashed".into())));
    let (state, conclusion, retained, error, _) = reported(
        b.runner()
            .run_step(
                id,
                &lease,
                exec.clone(),
                input(b"x"),
                &Grants::default(),
                &CancelToken::new(),
                NOW,
            )
            .unwrap(),
    );
    assert_eq!(conclusion, StepConclusion::Failure);
    assert!(
        matches!(state, OperationState::Waiting { .. }),
        "{state:?}: a retry remains"
    );
    assert!(retained.is_none() && error.unwrap().contains("tool crashed"));
    // Eligible again after the backoff; the second attempt fails for good.
    b.rt.make_eligible(id, NOW + 31).unwrap();
    let lease2 = b.rt.lease(id, "exec-b", 600, NOW + 31).unwrap();
    let (state, _, retained, _, _) = reported(
        b.runner()
            .run_step(
                id,
                &lease2,
                exec,
                input(b"x"),
                &Grants::default(),
                &CancelToken::new(),
                NOW + 31,
            )
            .unwrap(),
    );
    assert!(matches!(state, OperationState::Failed { .. }), "{state:?}");
    assert!(retained.is_none());
    assert!(b.rt.get(id).unwrap().output_digests.is_empty());
    assert_eq!(b.candidates_on_disk(), 0);
}

#[test]
fn tokens_model_calls_and_cost_are_each_a_budget_and_a_refused_call_is_never_spent() {
    for (name, calls, kind, expect_calls) in [
        ("calls", vec![(1, 1), (1, 1), (1, 1)], "ModelCalls", 2),
        ("tokens", vec![(600, 1), (600, 1)], "Tokens", 1),
        ("cost", vec![(1, 3), (1, 3)], "Cost", 1),
    ] {
        let b = Bench::new(name);
        let (id, lease) = b.leased("op", one_step(budget(), 1));
        let exec = Arc::new(Fake::new(Behaviour::Calls(calls)));
        let (_, conclusion, retained, error, usage) = reported(
            b.runner()
                .run_step(
                    id,
                    &lease,
                    exec,
                    input(b"x"),
                    &Grants::default(),
                    &CancelToken::new(),
                    NOW,
                )
                .unwrap(),
        );
        assert_eq!(conclusion, StepConclusion::Failure, "{name}");
        assert!(retained.is_none(), "{name}");
        assert!(error.unwrap().contains(kind), "{name}");
        assert_eq!(
            usage.model_calls, expect_calls,
            "{name}: the refused call is not counted"
        );
        assert!(
            usage.tokens <= 1000 && usage.cost_units <= 5,
            "{name}: {usage:?}"
        );
    }
}

#[test]
fn an_executor_that_ignores_a_refused_call_and_returns_output_is_still_a_failure() {
    let b = Bench::new("ignores-refusal");
    let (id, lease) = b.leased("op", one_step(budget(), 1));
    let exec = Arc::new(Fake::new(Behaviour::CallsIgnoringRefusal(vec![
        (1, 1),
        (1, 1),
        (1, 1),
    ])));
    let (_, conclusion, retained, _, _) = reported(
        b.runner()
            .run_step(
                id,
                &lease,
                exec,
                input(b"x"),
                &Grants::default(),
                &CancelToken::new(),
                NOW,
            )
            .unwrap(),
    );
    assert_eq!(conclusion, StepConclusion::Failure);
    assert!(
        retained.is_none(),
        "output obtained over budget is not trusted"
    );
}

/// The wall-time budget every case below runs under.
const TIGHT_WALL_SECS: u64 = 1;

/// How long a stubborn executor keeps running after the runner has given up
/// on it. Nothing waits for this: it only has to be long enough that the
/// executor cannot plausibly have finished on its own by the time the runner
/// returns, which is what makes [`WallTimeCase::executor_finished`] mean
/// "the runner waited" rather than "the host was slow".
const STUBBORN_RUN: Duration = Duration::from_secs(600);

/// Multiple of the wall-time budget a case gives the runner before failing.
/// A liveness bound, not a measurement: an executor that runs until
/// cancelled would hang the suite rather than fail it if the budget were
/// never enforced. Thirty times a one-second budget leaves nothing for host
/// load to reach — the bound this replaced was five seconds for the same
/// budget, and lost twice to a host at load 64 on 2026-10-20.
const LIVENESS_MULTIPLE: u64 = 30;

/// What the runner did with a step whose wall-time budget expired.
struct WallTimeCase {
    conclusion: StepConclusion,
    retained: bool,
    candidates_on_disk: usize,
    /// Whether the executor's own run had returned when the runner did.
    executor_finished: bool,
    /// Reported in failures only; nothing asserts on it.
    elapsed: Duration,
}

/// Run one step with a `TIGHT_WALL_SECS` wall-time budget against
/// `behaviour`, and report what the runner made of it.
///
/// The step runs on a thread of its own, deliberately detached: a runner
/// that does not enforce the budget never returns, and a scoped thread would
/// join it forever instead of failing here.
fn wall_time_case(name: &'static str, behaviour: Behaviour) -> WallTimeCase {
    let limit = Duration::from_secs(TIGHT_WALL_SECS * LIVENESS_MULTIPLE);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut tight = budget();
        tight.wall_time_secs = TIGHT_WALL_SECS;
        let b = Bench::new(name);
        let (id, lease) = b.leased("op", one_step(tight, 1));
        let exec = Arc::new(Fake::new(behaviour));
        let finished = Arc::clone(&exec.finished);
        let started = Instant::now();
        let run = b.runner().run_step(
            id,
            &lease,
            exec,
            input(b"x"),
            &Grants::default(),
            &CancelToken::new(),
            NOW,
        );
        let elapsed = started.elapsed();
        let (_, conclusion, retained, _, _) = reported(run.unwrap());
        let _ = tx.send(WallTimeCase {
            conclusion,
            retained: retained.is_some(),
            candidates_on_disk: b.candidates_on_disk(),
            executor_finished: finished.load(Ordering::SeqCst) > 0,
            elapsed,
        });
    });
    match rx.recv_timeout(limit) {
        Ok(case) => case,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!(
            "{name}: the runner did not return within {limit:?}, \
             {LIVENESS_MULTIPLE}x the {TIGHT_WALL_SECS}s wall-time budget: \
             nothing enforced the budget from outside, or the runner is \
             still waiting for its executor"
        ),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            panic!("{name}: the step runner thread panicked; its failure is above")
        }
    }
}

#[test]
fn wall_time_is_enforced_from_outside_even_on_an_executor_that_ignores_cancellation() {
    // Cooperative: sees the token and stops. It never returns on its own, so
    // a reported timeout can only have come from the runner's own clock.
    let cooperative = wall_time_case("wall-cooperative", Behaviour::UntilCancelled);
    assert_eq!(cooperative.conclusion, StepConclusion::TimedOut);
    assert!(!cooperative.retained);

    // Stubborn: would run for STUBBORN_RUN and then return output. What
    // proves the runner gave up on it rather than waited is that its run had
    // not returned when the runner did — not how long the runner took, which
    // is the host's business and not this test's.
    let stubborn = wall_time_case("wall-stubborn", Behaviour::Stubborn(STUBBORN_RUN));
    assert_eq!(stubborn.conclusion, StepConclusion::TimedOut);
    assert!(!stubborn.retained, "its late answer reached someone");
    assert!(
        !stubborn.executor_finished,
        "the runner waited for the executor's {STUBBORN_RUN:?} run: it returned after {:?}",
        stubborn.elapsed
    );
    assert_eq!(stubborn.candidates_on_disk, 0);
}

#[test]
fn a_cancellation_fence_stops_the_running_step_and_nothing_is_reported_or_retained() {
    let b = Bench::new("cancel");
    let (id, lease) = b.leased("op", one_step(budget(), 3));
    let rt = &b.rt;
    let result = std::thread::scope(|s| {
        let h = s.spawn(|| {
            b.runner().run_step(
                id,
                &lease,
                Arc::new(Fake::new(Behaviour::UntilCancelled)),
                input(b"x"),
                &Grants::default(),
                &CancelToken::new(),
                NOW,
            )
        });
        std::thread::sleep(Duration::from_millis(100));
        rt.request_cancel(id, NOW + 1).unwrap();
        h.join().unwrap()
    });
    assert!(matches!(result.unwrap(), StepRun::Cancelled { .. }));
    assert!(matches!(
        b.rt.get(id).unwrap().state,
        OperationState::CancelRequested { .. }
    ));
    assert!(b.rt.get(id).unwrap().output_digests.is_empty());
    assert_eq!(b.candidates_on_disk(), 0);
    // The caller finishes the cancellation through the runtime as before.
    b.rt.finish_cancel(id, "executor stopped; nothing retained", NOW + 2)
        .unwrap();
}

#[test]
fn a_caller_side_cancel_token_also_stops_the_step() {
    let b = Bench::new("cancel-token");
    let (id, lease) = b.leased("op", one_step(budget(), 3));
    let token = CancelToken::new();
    let t2 = token.clone();
    let h = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        t2.cancel();
    });
    let run = b
        .runner()
        .run_step(
            id,
            &lease,
            Arc::new(Fake::new(Behaviour::UntilCancelled)),
            input(b"x"),
            &Grants::default(),
            &token,
            NOW,
        )
        .unwrap();
    h.join().unwrap();
    assert!(matches!(run, StepRun::Cancelled { .. }));
    assert!(b.rt.get(id).unwrap().output_digests.is_empty());
}

#[test]
fn a_superseded_lease_cannot_start_and_one_replaced_mid_run_retains_nothing() {
    let b = Bench::new("lease");
    let (id, old) = b.leased("op", one_step(budget(), 3));
    // Replaced before the run: refused, the executor never starts.
    let newer = b.rt.lease(id, "exec-b", 600, NOW + 1_000).unwrap();
    assert!(newer.fence > old.fence);
    let exec = Arc::new(Fake::new(Behaviour::Output(b"stale".to_vec())));
    let started = Arc::clone(&exec.started);
    let err = b
        .runner()
        .run_step(
            id,
            &old,
            exec,
            input(b"x"),
            &Grants::default(),
            &CancelToken::new(),
            NOW,
        )
        .unwrap_err();
    assert!(
        matches!(err, RunError::Runtime(RuntimeError::FenceSuperseded { .. })),
        "{err}"
    );
    assert_eq!(started.load(Ordering::SeqCst), 0);

    // Replaced while running: the late report is refused and what was
    // retained for the old fence is removed with it.
    let b = Bench::new("lease-mid");
    let (id, old) = b.leased("op", one_step(budget(), 3));
    let rt = &b.rt;
    let err = std::thread::scope(|s| {
        let h = s.spawn(|| {
            b.runner().run_step(
                id,
                &old,
                Arc::new(Fake::new(Behaviour::Sleep(
                    Duration::from_millis(300),
                    b"late".to_vec(),
                ))),
                input(b"x"),
                &Grants::default(),
                &CancelToken::new(),
                NOW,
            )
        });
        std::thread::sleep(Duration::from_millis(100));
        rt.lease(id, "exec-b", 600, NOW + 1_000).unwrap();
        h.join().unwrap().unwrap_err()
    });
    assert!(
        matches!(err, RunError::Runtime(RuntimeError::FenceSuperseded { .. })),
        "{err}"
    );
    assert_eq!(
        b.candidates_on_disk(),
        0,
        "a superseded lease retains nothing"
    );
    assert!(b.rt.get(id).unwrap().output_digests.is_empty());
}

#[test]
fn grants_beyond_the_capability_policy_are_refused_before_anything_runs_and_secrets_never_print() {
    let b = Bench::new("grants");
    let (id, lease) = b.leased("op", one_step(budget(), 1));
    let mut greedy = Grants::default();
    greedy
        .credentials
        .insert("AWS_SECRET".into(), Secret::new("hunter2"));
    let exec = Arc::new(Fake::new(Behaviour::Output(b"x".to_vec())));
    let started = Arc::clone(&exec.started);
    let err = b
        .runner()
        .run_step(
            id,
            &lease,
            exec,
            input(b"x"),
            &greedy,
            &CancelToken::new(),
            NOW,
        )
        .unwrap_err();
    assert!(matches!(err, RunError::Grant(_)), "{err}");
    assert!(err.to_string().contains("AWS_SECRET") && !err.to_string().contains("hunter2"));
    assert_eq!(started.load(Ordering::SeqCst), 0);
    let mut egress = Grants::default();
    egress.egress.insert("example.com".into());
    assert!(matches!(
        b.policy.scope(CAPABILITY, &egress),
        Err(GrantRefusal { kind: "egress", .. })
    ));

    // Within policy: granted, visible to the executor, redacted everywhere else.
    let mut ok = Grants::default();
    ok.credentials
        .insert("API_KEY".into(), Secret::new("s3cr3t-value"));
    ok.tools.insert("grep".into());
    assert!(
        !format!("{ok:?}").contains("s3cr3t-value"),
        "Debug must not print a secret"
    );
    let exec = Arc::new(Fake::new(Behaviour::Fail(
        "auth failed for key s3cr3t-value".into(),
    )));
    let seen = Arc::clone(&exec.seen_grants);
    let (_, _, retained, error, _) = reported(
        b.runner()
            .run_step(id, &lease, exec, input(b"x"), &ok, &CancelToken::new(), NOW)
            .unwrap(),
    );
    assert!(retained.is_none());
    let error = error.unwrap();
    assert!(
        error.contains("[redacted]") && !error.contains("s3cr3t-value"),
        "{error}"
    );
    assert_eq!(
        seen.lock().unwrap().as_ref().unwrap().credentials["API_KEY"].expose(),
        "s3cr3t-value"
    );
    assert_eq!(
        redact("a s3cr3t-value b", &["s3cr3t-value"]),
        "a [redacted] b"
    );
}

#[test]
fn an_executor_of_the_wrong_capability_or_an_input_the_plan_does_not_name_is_refused() {
    let b = Bench::new("scope");
    let (id, lease) = b.leased("op", one_step(budget(), 1));
    let mut wrong = Fake::new(Behaviour::Output(b"x".to_vec()));
    wrong.capability = "something-else/1";
    let err = b
        .runner()
        .run_step(
            id,
            &lease,
            Arc::new(wrong),
            input(b"x"),
            &Grants::default(),
            &CancelToken::new(),
            NOW,
        )
        .unwrap_err();
    assert!(matches!(err, RunError::CapabilityMismatch { .. }), "{err}");

    let exec = Arc::new(Fake::new(Behaviour::Output(b"x".to_vec())));
    let started = Arc::clone(&exec.started);
    let sneaky = vec![
        StepInput {
            name: "snapshot".into(),
            bytes: b"ok".to_vec(),
        },
        StepInput {
            name: "private-notes".into(),
            bytes: b"not granted".to_vec(),
        },
    ];
    let err = b
        .runner()
        .run_step(
            id,
            &lease,
            exec,
            sneaky,
            &Grants::default(),
            &CancelToken::new(),
            NOW,
        )
        .unwrap_err();
    assert!(
        matches!(err, RunError::UngrantedInput(ref n) if n == "private-notes"),
        "{err}"
    );
    assert_eq!(started.load(Ordering::SeqCst), 0);
}

#[test]
fn an_external_agent_is_recorded_as_an_assertion_with_unknown_ambient_knowledge() {
    let b = Bench::new("trust");
    let (id, lease) = b.leased("op", one_step(budget(), 1));
    let mut external = Fake::new(Behaviour::Output(b"answer".to_vec()));
    external.trust = InputTrust::ExternalAssertion;
    let (_, _, retained, _, _) = reported(
        b.runner()
            .run_step(
                id,
                &lease,
                Arc::new(external),
                input(b"x"),
                &Grants::default(),
                &CancelToken::new(),
                NOW,
            )
            .unwrap(),
    );
    let kept = retained.unwrap();
    assert_eq!(kept.envelope.trust, InputTrust::ExternalAssertion);
    assert!(!kept.envelope.trust.ambient_knowledge_known());
    assert!(kept
        .envelope
        .trust
        .label()
        .contains("ambient knowledge unknown"));
    // The record on disk says the same, so acceptance can read it later.
    let on_disk = b.store.record(&kept.digest, id, lease.fence).unwrap();
    assert_eq!(on_disk.envelope.trust, InputTrust::ExternalAssertion);
    assert!(InputTrust::EnforcedInput.ambient_knowledge_known());
}

#[test]
fn concurrency_is_bounded_a_second_step_cannot_run_in_a_domain_whose_slot_is_taken() {
    let b = Bench::new("concurrency");
    let first = admit(&b.rt, "one", "shared-domain", one_step(budget(), 1));
    let second = admit(&b.rt, "two", "shared-domain", one_step(budget(), 1));
    let _held = b.rt.lease(first.operation_id, "exec-a", 600, NOW).unwrap();
    let err =
        b.rt.lease(second.operation_id, "exec-b", 600, NOW)
            .unwrap_err();
    assert!(
        matches!(err, RuntimeError::Busy { .. }),
        "the domain's concurrency limit is by name: {err}"
    );
}

#[allow(dead_code)]
fn _unused(_: &Path) {}
