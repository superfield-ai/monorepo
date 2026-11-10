// Attempt state machine tests (`attempt-state-machine`). Included into
// `execution.rs`'s test module after `execution_tests.rs`, so the harness,
// scratch repos, `ScriptStepRunner` and `FakeSupervisor` are shared.

use crate::attempt_state::{check_transition, IllegalTransition, RuntimeProbe};
use forge_flowd_protocol::{AttemptState, StopCause};

fn history(record: &AttemptRecord) -> Vec<&'static str> {
    record.lifecycle_history.iter().map(AttemptState::label).collect()
}

fn reconciling(resumable: bool, cause: Option<StopCause>) -> AttemptState {
    AttemptState::Reconciling {
        since: 1,
        budget_seconds: 10,
        resumable,
        cause,
    }
}

/// Every state the table knows, with representative payloads.
fn all_states() -> Vec<AttemptState> {
    use AttemptState::*;
    let mut v = vec![
        Preparing,
        Ready { next_step: 0 },
        Ready { next_step: 1 },
        Running { step: 0 },
        Running { step: 1 },
        Finalizing,
        Succeeded,
        Failed,
        Cancelled,
        TimedOut,
        Unknown,
        reconciling(true, None),
        reconciling(false, Some(StopCause::Interrupted)),
    ];
    for cause in [
        StopCause::StepFailed,
        StopCause::Interrupted,
        StopCause::Cancelled,
        StopCause::DeadlineExceeded,
        StopCause::LeaseExpired,
        StopCause::Superseded,
        StopCause::CleanupFailed,
    ] {
        v.push(Stopping { cause });
    }
    v
}

#[test]
fn the_transition_table_admits_every_legal_move_and_only_those() {
    use AttemptState::*;
    let legal: Vec<(AttemptState, AttemptState)> = vec![
        (Preparing, Ready { next_step: 0 }),
        (Ready { next_step: 0 }, Running { step: 0 }),
        (Running { step: 0 }, Ready { next_step: 1 }),
        (Ready { next_step: 1 }, Running { step: 1 }),
        (Running { step: 1 }, Finalizing),
        (Running { step: 0 }, Finalizing),
        (Finalizing, Succeeded),
        (Running { step: 0 }, Stopping { cause: StopCause::StepFailed }),
        (Stopping { cause: StopCause::StepFailed }, Failed),
        (Ready { next_step: 0 }, Stopping { cause: StopCause::Cancelled }),
        (Stopping { cause: StopCause::Cancelled }, Cancelled),
        (Ready { next_step: 1 }, Stopping { cause: StopCause::DeadlineExceeded }),
        (Stopping { cause: StopCause::DeadlineExceeded }, TimedOut),
        (Stopping { cause: StopCause::LeaseExpired }, TimedOut),
        (Stopping { cause: StopCause::Interrupted }, Failed),
        (Stopping { cause: StopCause::Superseded }, Failed),
        (Stopping { cause: StopCause::CleanupFailed }, Failed),
        (Stopping { cause: StopCause::StepFailed }, reconciling(false, Some(StopCause::StepFailed))),
        (Running { step: 0 }, reconciling(false, Some(StopCause::Interrupted))),
        (Finalizing, Stopping { cause: StopCause::CleanupFailed }),
        (Finalizing, reconciling(false, None)),
        (Preparing, Stopping { cause: StopCause::Interrupted }),
        (Preparing, reconciling(false, None)),
        (Ready { next_step: 0 }, reconciling(true, None)),
        (reconciling(true, None), Ready { next_step: 1 }),
        (reconciling(false, Some(StopCause::Interrupted)), Stopping { cause: StopCause::Interrupted }),
        (reconciling(false, Some(StopCause::Interrupted)), Unknown),
        (reconciling(true, None), Unknown),
    ];
    for (from, to) in &legal {
        assert_eq!(check_transition(*from, *to), Ok(()), "{from} -> {to} must be legal");
    }

    // Named illegal moves: the ones that would let an uncertain or failed
    // attempt look green, resume, or skip confirmation.
    let illegal: Vec<(AttemptState, AttemptState)> = vec![
        (Ready { next_step: 0 }, Succeeded),
        (Running { step: 0 }, Succeeded),
        (Running { step: 0 }, Failed),
        (Running { step: 0 }, Ready { next_step: 0 }),
        (Running { step: 0 }, Ready { next_step: 2 }),
        (Ready { next_step: 1 }, Running { step: 0 }),
        (Stopping { cause: StopCause::StepFailed }, Succeeded),
        (Stopping { cause: StopCause::StepFailed }, Cancelled),
        (Stopping { cause: StopCause::Cancelled }, Failed),
        (Stopping { cause: StopCause::DeadlineExceeded }, Failed),
        (Stopping { cause: StopCause::StepFailed }, Ready { next_step: 0 }),
        (reconciling(false, Some(StopCause::Interrupted)), Ready { next_step: 0 }),
        (reconciling(false, None), Running { step: 0 }),
        (reconciling(false, None), Succeeded),
        (reconciling(true, None), Succeeded),
        (Unknown, Failed),
        (Unknown, Ready { next_step: 0 }),
        (Unknown, Succeeded),
        (Failed, Ready { next_step: 0 }),
        (Succeeded, Ready { next_step: 0 }),
        (Cancelled, Running { step: 0 }),
        (TimedOut, reconciling(false, None)),
        (Preparing, Running { step: 0 }),
        (Preparing, Succeeded),
        (Finalizing, Failed),
    ];
    for (from, to) in &illegal {
        assert_eq!(
            check_transition(*from, *to),
            Err(IllegalTransition { from: *from, to: *to }),
            "{from} -> {to} must be refused"
        );
    }

    // Exhaustive: terminal states accept nothing, and every pair of
    // representative states is legal exactly when the families below say
    // so (Reconciling's `since`/`budget`/`cause` payload never matters).
    let family_legal = |from: AttemptState, to: AttemptState| -> bool {
        use AttemptState::*;
        match (from, to) {
            (Ready { .. }, Reconciling { resumable: true, .. }) => true,
            (_, Reconciling { resumable: true, .. }) => false,
            (Preparing | Ready { .. } | Running { .. } | Finalizing | Stopping { .. }, Reconciling { .. }) => true,
            (Preparing | Ready { .. } | Running { .. } | Finalizing | Reconciling { .. }, Stopping { .. }) => true,
            (Reconciling { .. }, Unknown) => true,
            (Reconciling { resumable, .. }, Ready { .. }) => resumable,
            (Reconciling { .. }, _) => false,
            _ => legal.iter().any(|(f, t)| *f == from && *t == to),
        }
    };
    for from in all_states() {
        for to in all_states() {
            let verdict = check_transition(from, to);
            if from.is_terminal() {
                assert!(verdict.is_err(), "terminal {from} -> {to} must be refused");
            }
            assert_eq!(
                verdict.is_ok(),
                family_legal(from, to),
                "{from} -> {to}: table and list disagree"
            );
        }
    }
    let err: ProtocolError = IllegalTransition { from: Unknown, to: Succeeded }.into();
    assert!(err.to_string().contains("illegal attempt transition"), "{err}");
}

#[test]
fn uncertainty_states_hold_the_slot_and_never_pass() {
    for state in all_states() {
        if state.is_uncertain() {
            assert!(state.holds_slot(), "{state}");
            assert!(!state.may_emit_success(), "{state}");
        }
        assert_eq!(state.may_emit_success(), state == AttemptState::Succeeded);
    }
    assert!(!AttemptState::Failed.holds_slot());
    assert!(AttemptState::Unknown.holds_slot());
    assert!(AttemptState::Unknown.is_terminal());
}

/// A runner that reports it lost the step (the fake "runtime killed
/// mid-step" hook): the engine must not guess an outcome.
struct LostRunner;
impl AttemptStepRuntime for LostRunner {
    fn run(
        &self,
        _command: &str,
        _workspace: &Path,
        _sandbox: &SandboxConfig,
        _env: &[(String, String)],
        _label: &str,
        _max_output_bytes: u64,
    ) -> Result<StepRun, String> {
        Err("runtime vanished before it reported".to_string())
    }
}

fn two_step_project(root: &Path) -> (HashMap<String, RegisteredProject>, String) {
    let (repo, oid) = init_repo(root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project(
            "ctl",
            repo.to_str().unwrap(),
            vec![manifest_step("a", "true"), manifest_step("b", "true")],
        ),
    );
    (projects, oid)
}

fn submit(h: &Harness, id: OperationId, step: &str, now: u64) -> Result<StepSubmissionOutcome, ProtocolError> {
    h.engine.submit_step(&SubmitStepIntent {
        execution_id: id,
        step_id: step.to_string(),
        session_id: h.session_id.clone(),
        now,
        operation_id: None,
    })
}

fn slot_is_held(h: &Harness, oid: &str) -> bool {
    matches!(
        h.engine.begin(&begin_intent("ctl", oid, vec![]), OperationId::new(), OperationId::new()),
        Err(ProtocolError::ResourceExhausted(_))
    )
}

#[test]
fn the_forward_path_persists_every_state_with_its_step_index() {
    let root = scratch_root("forward-path");
    let (projects, oid) = two_step_project(&root);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let first = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    let record = h.engine.get_attempt(first.execution_id).unwrap();
    assert_eq!(record.lifecycle, Some(AttemptState::Ready { next_step: 0 }));
    assert_eq!(record.current_step_index(), Some(0));

    submit(&h, first.execution_id, "a", 1001).unwrap();
    let record = h.engine.get_attempt(first.execution_id).unwrap();
    assert_eq!(record.lifecycle, Some(AttemptState::Ready { next_step: 1 }));
    assert_eq!(record.current_step_index(), Some(1));

    // Running(1) and Finalizing were persisted on the way (the event
    // journal records each transition, in order, before its effect).
    let out = submit(&h, first.execution_id, "b", 1002).unwrap();
    assert_eq!(out.attempt_status, AttemptStatus::Succeeded);
    let record = h.engine.get_attempt(first.execution_id).unwrap();
    assert_eq!(record.lifecycle, Some(AttemptState::Succeeded));
    assert!(record.state().may_emit_success());
    assert_eq!(
        history(&record),
        vec!["preparing", "ready", "running", "ready", "running", "finalizing", "succeeded"]
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_lost_runtime_mid_step_is_reconciling_then_unknown_and_never_passes() {
    let root = scratch_root("lost-runtime");
    let (projects, oid) = two_step_project(&root);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let key = crate::receipt::ReceiptKey::generate("k1", "node").unwrap();
    let supervisor = Arc::clone(&h.supervisor);
    let clock = Arc::clone(&h.clock);
    let engine = h
        .engine
        .with_step_runner(Arc::new(LostRunner))
        .with_receipt_key(Arc::new(key))
        .with_reconcile_budget(100);
    let h = Harness {
        root: root.join("runs"),
        engine,
        runner: Arc::new(ScriptStepRunner::new()),
        supervisor,
        clock,
        session_id: "session-1".to_string(),
    };
    let first = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();

    // The runtime cannot be asked after the step is lost.
    h.supervisor.answer(RuntimeProbe::Undeterminable);
    let err = submit(&h, first.execution_id, "a", 1001).unwrap_err();
    assert!(matches!(err, ProtocolError::UnknownOutcome(_)), "{err:?}");
    let record = h.engine.get_attempt(first.execution_id).unwrap();
    assert!(
        matches!(record.lifecycle, Some(AttemptState::Reconciling { resumable: false, .. })),
        "{:?}",
        record.lifecycle
    );
    assert_eq!(record.status, AttemptStatus::Reconciling);
    assert!(record.receipt.is_none());
    assert!(!record.status.is_passing());
    assert!(slot_is_held(&h, &oid), "Reconciling must keep the slot");
    assert!(Path::new(&first.workspace).exists(), "no cleanup without confirmation");

    // Resubmitting cannot resume a step whose outcome is lost.
    let err = submit(&h, first.execution_id, "a", 1002).unwrap_err();
    assert!(matches!(err, ProtocolError::StalePrecondition(_)), "{err:?}");

    // Within the budget the reaper keeps probing; the attempt stays put.
    h.clock.store(1050, Ordering::SeqCst);
    let report = h.engine.reap_once(1050);
    assert_eq!(report.reconciling, vec![first.execution_id]);
    assert!(slot_is_held(&h, &oid));

    // Budget spent with no conclusion: Unknown, slot still held, nothing
    // signed, and the receipt path refuses the record outright.
    h.clock.store(1101, Ordering::SeqCst);
    let report = h.engine.reap_once(1101);
    assert_eq!(report.unknown, vec![first.execution_id]);
    let record = h.engine.get_attempt(first.execution_id).unwrap();
    assert_eq!(record.lifecycle, Some(AttemptState::Unknown));
    assert_eq!(record.status, AttemptStatus::Unknown);
    assert!(record.receipt.is_none());
    assert!(slot_is_held(&h, &oid), "Unknown must keep the slot");
    let rk = h.engine.receipt_key.as_ref().unwrap();
    assert!(rk.sign_attempt(&record, 1101, true).unwrap_err().contains("refusing to sign"));
    // Cancelling an Unknown attempt changes nothing: it is terminal.
    assert_eq!(h.engine.cancel_attempt(first.execution_id).unwrap(), AttemptStatus::Unknown);
    assert!(slot_is_held(&h, &oid));
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_lost_runtime_confirmed_absent_fails_through_stopping() {
    let root = scratch_root("lost-absent");
    let (projects, oid) = two_step_project(&root);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let engine = h.engine.with_step_runner(Arc::new(LostRunner));
    let h = Harness {
        root: root.join("runs"),
        engine,
        runner: Arc::new(ScriptStepRunner::new()),
        supervisor: Arc::clone(&h.supervisor),
        clock: Arc::clone(&h.clock),
        session_id: "session-1".to_string(),
    };
    let first = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    h.supervisor.answer(RuntimeProbe::Absent);
    let _ = submit(&h, first.execution_id, "a", 1001).unwrap_err();
    let record = h.engine.get_attempt(first.execution_id).unwrap();
    assert_eq!(record.lifecycle, Some(AttemptState::Failed));
    assert_eq!(record.steps[0].status, AttemptStepStatus::Failed);
    assert_eq!(record.steps[1].status, AttemptStepStatus::Skipped);
    assert!(!Path::new(&first.workspace).exists());
    assert!(!slot_is_held(&h, &oid));
    assert_eq!(
        history(&record),
        vec!["preparing", "ready", "running", "reconciling", "stopping", "failed"]
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn deadline_goes_through_stopping_and_times_out_only_after_confirmed_termination() {
    let root = scratch_root("deadline-stopping");
    let (mut projects, oid) = two_step_project(&root);
    projects.get_mut("ctl").unwrap().defaults.max_attempt_duration_seconds = 100;
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let first = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();

    // Past the deadline, but the runtime will not confirm it is gone.
    h.supervisor.answer(RuntimeProbe::Found);
    h.clock.store(1101, Ordering::SeqCst);
    let err = submit(&h, first.execution_id, "a", 1101).unwrap_err();
    assert!(matches!(err, ProtocolError::StalePrecondition(_)), "{err:?}");
    let record = h.engine.get_attempt(first.execution_id).unwrap();
    assert!(
        matches!(
            record.lifecycle,
            Some(AttemptState::Reconciling { cause: Some(StopCause::DeadlineExceeded), resumable: false, .. })
        ),
        "{:?}",
        record.lifecycle
    );
    assert!(slot_is_held(&h, &oid), "no TimedOut, no slot release");
    assert!(Path::new(&first.workspace).exists());

    // Termination confirmed: Stopping → TimedOut, cleanup done, slot free.
    h.supervisor.answer(RuntimeProbe::Absent);
    let report = h.engine.reap_once(1102);
    assert_eq!(report.settled, vec![first.execution_id]);
    let record = h.engine.get_attempt(first.execution_id).unwrap();
    assert_eq!(record.lifecycle, Some(AttemptState::TimedOut));
    assert_eq!(record.status, AttemptStatus::Failed);
    assert!(!Path::new(&first.workspace).exists());
    assert!(!slot_is_held(&h, &oid));
    assert_eq!(
        history(&record),
        vec!["preparing", "ready", "stopping", "reconciling", "stopping", "timed_out"]
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_failed_step_ends_the_attempt_and_a_retry_is_a_fresh_attempt_and_workspace() {
    let root = scratch_root("failed-step-retry");
    let (projects, oid) = two_step_project(&root);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    h.runner.fail("true");
    let first = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    let out = submit(&h, first.execution_id, "a", 1001).unwrap();
    assert_eq!(out.step_status, AttemptStepStatus::Failed);
    assert_eq!(out.attempt_status, AttemptStatus::Failed);
    assert!(out.remaining_step_ids.is_empty());
    let record = h.engine.get_attempt(first.execution_id).unwrap();
    assert_eq!(record.lifecycle, Some(AttemptState::Failed));
    assert_eq!(record.steps[1].status, AttemptStepStatus::Skipped);
    assert!(!Path::new(&first.workspace).exists());

    // No step may be retried on the old attempt.
    for step in ["a", "b"] {
        let err = submit(&h, first.execution_id, step, 1002).unwrap_err();
        assert!(matches!(err, ProtocolError::StalePrecondition(_)), "{err:?}");
    }

    // The retry is a new attempt: new id, new workspace, starting at step 0.
    let retry = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    assert_ne!(retry.execution_id, first.execution_id);
    assert_ne!(retry.workspace, first.workspace);
    assert!(Path::new(&retry.workspace).exists());
    let record = h.engine.get_attempt(retry.execution_id).unwrap();
    assert_eq!(record.lifecycle, Some(AttemptState::Ready { next_step: 0 }));
    std::fs::remove_dir_all(&root).ok();
}

/// Build a durable store holding one attempt stopped mid-step (as a daemon
/// crash during `Running(0)` would leave it), returning (store, id,
/// workspace, oid, projects).
#[allow(clippy::type_complexity)]
fn crashed_running_attempt(
    root: &Path,
) -> (
    Arc<DurableStore>,
    OperationId,
    String,
    String,
    HashMap<String, RegisteredProject>,
) {
    let (projects, oid) = two_step_project(root);
    let durable = Arc::new(
        DurableStore::new_in_memory("installation-1", forge_flowd_proto_grpc::DurableConfig::default())
            .unwrap(),
    );
    let engine = AttemptEngine::new(projects.clone(), Arc::clone(&durable), root.join("repos"), root.join("runs"))
        .with_runtime_supervisor(Arc::new(FakeSupervisor::new()))
        .with_step_runner(Arc::new(ScriptStepRunner::new()))
        .with_clock(Arc::new(|| 1000));
    let begun = engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    let mut record = engine.get_attempt(begun.execution_id).unwrap();
    engine
        .advance(&mut record, AttemptState::Running { step: 0 }, 1001)
        .unwrap();
    record.steps[0].status = AttemptStepStatus::Running;
    durable.save_attempt(&record).unwrap();
    drop(engine); // crash
    (durable, begun.execution_id, begun.workspace, oid, projects)
}

fn restarted(
    root: &Path,
    durable: Arc<DurableStore>,
    projects: HashMap<String, RegisteredProject>,
    probe: RuntimeProbe,
    budget: u64,
) -> (AttemptEngine, Arc<FakeSupervisor>) {
    restarted_at(root, durable, projects, probe, budget, 2000)
}

fn restarted_at(
    root: &Path,
    durable: Arc<DurableStore>,
    projects: HashMap<String, RegisteredProject>,
    probe: RuntimeProbe,
    budget: u64,
    now: u64,
) -> (AttemptEngine, Arc<FakeSupervisor>) {
    let supervisor = Arc::new(FakeSupervisor::new());
    supervisor.answer(probe);
    let engine = AttemptEngine::new(projects, durable, root.join("repos"), root.join("runs"))
        .with_runtime_supervisor(Arc::clone(&supervisor) as Arc<dyn crate::attempt_state::RuntimeSupervisor>)
        .with_docker_probe(Arc::new(|| true))
        .with_step_runner(Arc::new(ScriptStepRunner::new()))
        .with_reconcile_budget(budget)
        .with_clock(Arc::new(move || now));
    (engine, supervisor)
}

fn held_after_restart(engine: &AttemptEngine, oid: &str) -> bool {
    matches!(
        engine.begin(&begin_intent("ctl", oid, vec![]), OperationId::new(), OperationId::new()),
        Err(ProtocolError::ResourceExhausted(_))
    )
}

#[test]
fn restart_adopts_a_running_attempt_whose_runtime_is_found_into_reconciling() {
    let root = scratch_root("restart-found");
    let (durable, id, workspace, oid, projects) = crashed_running_attempt(&root);
    let (engine, _sup) = restarted(&root, durable, projects, RuntimeProbe::Found, 300);
    assert_eq!(engine.reconcile().unwrap(), 1);
    let record = engine.get_attempt(id).unwrap();
    assert!(
        matches!(record.lifecycle, Some(AttemptState::Reconciling { resumable: false, .. })),
        "{:?}",
        record.lifecycle
    );
    // Not restarted, not resumed, not released.
    assert!(matches!(
        engine.submit_step(&SubmitStepIntent {
            execution_id: id,
            step_id: "a".to_string(),
            session_id: "session-1".to_string(),
            now: 2001,
            operation_id: None,
        }),
        Err(ProtocolError::StalePrecondition(_))
    ));
    assert!(held_after_restart(&engine, &oid));
    assert!(Path::new(&workspace).exists());
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn restart_fails_a_running_attempt_whose_runtime_is_confirmed_absent_with_cleanup() {
    let root = scratch_root("restart-absent");
    let (durable, id, workspace, oid, projects) = crashed_running_attempt(&root);
    let (engine, _sup) = restarted(&root, durable, projects, RuntimeProbe::Absent, 300);
    assert_eq!(engine.reconcile().unwrap(), 1);
    let record = engine.get_attempt(id).unwrap();
    assert_eq!(record.lifecycle, Some(AttemptState::Failed));
    assert_eq!(record.status, AttemptStatus::Failed);
    assert_eq!(record.steps[0].status, AttemptStepStatus::Failed);
    assert_eq!(record.steps[1].status, AttemptStepStatus::Skipped);
    assert!(!Path::new(&workspace).exists(), "cleanup confirmed before Failed");
    assert!(!held_after_restart(&engine, &oid), "slot released after confirmed cleanup");
    // `runtime-name-reconcile`: a runtime confirmed absent by name is
    // confirmed termination, so no Reconciling detour; cause RuntimeLost.
    assert_eq!(
        history(&record),
        vec!["preparing", "ready", "running", "stopping", "failed"]
    );
    assert_eq!(record.stop_cause, Some(StopCause::RuntimeLost));
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn restart_moves_an_undeterminable_running_attempt_to_unknown_and_keeps_its_slot() {
    // With no budget left, startup itself concludes Unknown.
    let root = scratch_root("restart-undeterminable");
    let (durable, id, workspace, oid, projects) = crashed_running_attempt(&root);
    let projects_again = projects.clone();
    let (engine, _sup) = restarted(&root, durable, projects, RuntimeProbe::Undeterminable, 0);
    assert_eq!(engine.reconcile().unwrap(), 1);
    let record = engine.get_attempt(id).unwrap();
    assert_eq!(record.lifecycle, Some(AttemptState::Unknown));
    assert!(record.receipt.is_none());
    assert!(Path::new(&workspace).exists(), "no cleanup without confirmation");
    engine.set_degraded(false);
    assert!(held_after_restart(&engine, &oid), "Unknown keeps the slot");
    // ...and keeps it across yet another restart.
    let (engine2, _sup) = restarted(
        &root,
        Arc::clone(engine.durable()),
        projects_again,
        RuntimeProbe::Undeterminable,
        0,
    );
    engine2.reconcile().unwrap();
    engine2.set_degraded(false);
    assert!(held_after_restart(&engine2, &oid));
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn restart_with_budget_keeps_an_undeterminable_attempt_reconciling_until_the_budget_ends() {
    let root = scratch_root("restart-undeterminable-budget");
    let (durable, id, _workspace, oid, projects) = crashed_running_attempt(&root);
    let (engine, sup) = restarted(&root, durable, projects, RuntimeProbe::Undeterminable, 50);
    engine.reconcile().unwrap();
    let record = engine.get_attempt(id).unwrap();
    assert!(matches!(record.lifecycle, Some(AttemptState::Reconciling { .. })));
    assert!(engine.is_degraded(), "an unanswerable runtime degrades the executor");
    engine.set_degraded(false);
    assert!(held_after_restart(&engine, &oid));

    // Still undeterminable at the budget's end: Unknown, slot held.
    let report = engine.reap_once(2050);
    assert_eq!(report.unknown, vec![id]);
    assert_eq!(engine.get_attempt(id).unwrap().lifecycle, Some(AttemptState::Unknown));
    engine.set_degraded(false);
    assert!(held_after_restart(&engine, &oid));
    let _ = sup;
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn restart_adopts_a_ready_attempt_as_resumable_and_the_next_step_continues_it() {
    let root = scratch_root("restart-ready");
    let (projects, oid) = two_step_project(&root);
    let durable = Arc::new(
        DurableStore::new_in_memory("installation-1", forge_flowd_proto_grpc::DurableConfig::default())
            .unwrap(),
    );
    let engine_a = AttemptEngine::new(projects.clone(), Arc::clone(&durable), root.join("repos"), root.join("runs"))
        .with_runtime_supervisor(Arc::new(FakeSupervisor::new()))
        .with_step_runner(Arc::new(ScriptStepRunner::new()))
        .with_clock(Arc::new(|| 1000));
    let begun = engine_a
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    drop(engine_a);
    // Restart inside the lease (lease_seconds = 60).
    let (engine, _sup) = restarted_at(&root, durable, projects, RuntimeProbe::Undeterminable, 0, 1030);
    engine.reconcile().unwrap();
    let record = engine.get_attempt(begun.execution_id).unwrap();
    assert!(
        matches!(record.lifecycle, Some(AttemptState::Reconciling { resumable: true, .. })),
        "{:?}",
        record.lifecycle
    );
    // Nothing was running, so the reaper never escalates it to Unknown...
    let report = engine.reap_once(1031);
    assert!(report.unknown.is_empty() && report.settled.is_empty(), "{report:?}");
    assert!(!engine.is_degraded(), "a resumable attempt is never probed");
    // ...and the owning session continues from Ready(0) → Running(0).
    let engine = engine.with_step_runner(Arc::new(ScriptStepRunner::new()));
    let out = engine
        .submit_step(&SubmitStepIntent {
            execution_id: begun.execution_id,
            step_id: "a".to_string(),
            session_id: "session-1".to_string(),
            now: 1032,
            operation_id: None,
        })
        .unwrap();
    assert_eq!(out.attempt_status, AttemptStatus::Ready);
    assert_eq!(
        engine.get_attempt(begun.execution_id).unwrap().lifecycle,
        Some(AttemptState::Ready { next_step: 1 })
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn cancellation_without_confirmed_termination_stays_reconciling_with_the_slot_held() {
    let root = scratch_root("cancel-unconfirmed");
    let (projects, oid) = two_step_project(&root);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let first = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    h.supervisor.answer(RuntimeProbe::Undeterminable);
    let err = h.engine.cancel_attempt(first.execution_id).unwrap_err();
    assert!(matches!(err, ProtocolError::Unavailable(_)), "{err:?}");
    let record = h.engine.get_attempt(first.execution_id).unwrap();
    assert!(matches!(
        record.lifecycle,
        Some(AttemptState::Reconciling { cause: Some(StopCause::Cancelled), .. })
    ));
    assert!(h.engine.is_degraded());
    h.engine.set_degraded(false);
    assert!(slot_is_held(&h, &oid));

    // Confirmation arrives: Stopping(cancelled) → Cancelled.
    h.supervisor.answer(RuntimeProbe::Absent);
    assert_eq!(h.engine.cancel_attempt(first.execution_id).unwrap(), AttemptStatus::Cancelled);
    assert_eq!(
        h.engine.get_attempt(first.execution_id).unwrap().lifecycle,
        Some(AttemptState::Cancelled)
    );
    assert!(!slot_is_held(&h, &oid));
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn legacy_records_without_a_persisted_state_are_inferred_from_status() {
    let root = scratch_root("legacy-record");
    let (projects, oid) = two_step_project(&root);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let first = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    let mut record = h.engine.get_attempt(first.execution_id).unwrap();
    record.lifecycle = None;
    record.status = AttemptStatus::RunningStep;
    h.engine.durable().save_attempt(&record).unwrap();
    let loaded = h.engine.get_attempt(first.execution_id).unwrap();
    assert_eq!(loaded.lifecycle, None);
    assert_eq!(loaded.state(), AttemptState::Running { step: 0 });
    assert_eq!(loaded.current_step_index(), Some(0));
    std::fs::remove_dir_all(&root).ok();
}

// --- execution-watchdog: the independent watchdog gate ----------------------

/// A watchdog that never acknowledges (unreachable, or refusing).
struct RefusingWatchdog;

impl crate::watchdog::AttemptWatchdog for RefusingWatchdog {
    fn arm(&self, _: &str, _: &str, _: u64) -> Result<u64, String> {
        Err("watchdog at /run/flowd/flowd-watchdog.sock unreachable".into())
    }
    fn renew(&self, _: &str, _: u64) -> Result<u64, String> {
        Err("unreachable".into())
    }
    fn disarm(&self, _: &str, _: bool) -> Result<bool, String> {
        Err("unreachable".into())
    }
    fn status(&self) -> Result<crate::watchdog::WatchdogReport, String> {
        Err("unreachable".into())
    }
}

/// Arms, but refuses every renewal (the lease lapsed while flowd was away).
struct ArmOnlyWatchdog;

impl crate::watchdog::AttemptWatchdog for ArmOnlyWatchdog {
    fn arm(&self, _: &str, _: &str, max_deadline: u64) -> Result<u64, String> {
        Ok(max_deadline)
    }
    fn renew(&self, id: &str, _: u64) -> Result<u64, String> {
        Err(format!("watchdog refused renewal: attempt {id} is terminated"))
    }
    fn disarm(&self, _: &str, confirmed: bool) -> Result<bool, String> {
        Ok(confirmed)
    }
    fn status(&self) -> Result<crate::watchdog::WatchdogReport, String> {
        Ok(Default::default())
    }
}

/// Reports one attempt as `degraded` (termination never confirmed).
struct DegradedWatchdog(String);

impl crate::watchdog::AttemptWatchdog for DegradedWatchdog {
    fn arm(&self, _: &str, _: &str, max_deadline: u64) -> Result<u64, String> {
        Ok(max_deadline)
    }
    fn renew(&self, _: &str, until: u64) -> Result<u64, String> {
        Ok(until)
    }
    fn disarm(&self, _: &str, confirmed: bool) -> Result<bool, String> {
        Ok(confirmed)
    }
    fn status(&self) -> Result<crate::watchdog::WatchdogReport, String> {
        Ok(crate::watchdog::WatchdogReport {
            degraded: true,
            entries: vec![flowd_watchdog::Entry {
                attempt_id: self.0.clone(),
                runtime_name: "flowd-x".into(),
                runtime_identity: None,
                max_deadline: 5000,
                lease_until: 1500,
                armed_at: 1000,
                status: crate::watchdog::WatchdogEntryStatus::Degraded,
                detected_at_ms: Some(1_500_100),
                confirmed_at_ms: None,
                detect_ms: Some(100),
                confirm_ms: None,
                outcome: Some("absence not confirmed; capacity retained".into()),
            }],
        })
    }
}

/// An in-process watchdog core with a fake runtime, so the registry's
/// view of the attempt can be read back.
fn local_watchdog() -> (Arc<crate::watchdog::LocalAttemptWatchdog>, Arc<flowd_watchdog::FakeRuntime>) {
    let dir = scratch_root("local-watchdog");
    let runtime = Arc::new(flowd_watchdog::FakeRuntime::new());
    let core = flowd_watchdog::Core::new(
        flowd_watchdog::Registry::open(&dir.join("registry.json")).unwrap(),
        Arc::clone(&runtime) as Arc<dyn flowd_watchdog::Runtime>,
        "tok".into(),
        flowd_watchdog::Timings::instant(),
    )
    .with_clock_ms(Arc::new(|| 1_000_000));
    (
        Arc::new(crate::watchdog::LocalAttemptWatchdog::new(Arc::new(core), "tok".into())),
        runtime,
    )
}

#[test]
fn begin_refuses_to_start_a_runtime_without_a_watchdog_armed_ack() {
    let root = scratch_root("no-armed-ack");
    let (projects, oid) = two_step_project(&root);
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    h.engine = h.engine.with_attempt_watchdog(Arc::new(RefusingWatchdog));
    let err = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap_err();
    match err {
        ProtocolError::ExecutionFailed(why) => {
            assert!(why.contains("no watchdog Armed ack"), "{why}");
            assert!(why.contains("unreachable"), "{why}");
        }
        other => panic!("expected a named refusal, got {other:?}"),
    }
    assert!(h.runner.calls().is_empty(), "no runtime may be created");
    // The slot was given back: the next refusal is again the watchdog's,
    // not "project busy".
    assert!(!held_after_restart(&h.engine, &oid));
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn begin_arms_the_attempt_horizon_and_each_step_renews_within_it() {
    let root = scratch_root("armed-horizon");
    let (projects, oid) = two_step_project(&root);
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    let (watchdog, _runtime) = local_watchdog();
    h.engine = h.engine.with_attempt_watchdog(Arc::clone(&watchdog) as Arc<dyn crate::watchdog::AttemptWatchdog>);
    let begun = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    let id = begun.execution_id.to_string();
    let record = h.engine.get_attempt(begun.execution_id).unwrap();
    let entry = watchdog.core().entry(&id).expect("armed before any runtime");
    assert_eq!(entry.status, crate::watchdog::WatchdogEntryStatus::Armed);
    assert_eq!(Some(entry.max_deadline), record.absolute_deadline);
    assert_eq!(entry.runtime_name, record.runtime_name.clone().unwrap());
    assert_eq!(entry.lease_until, entry.max_deadline);

    h.engine
        .submit_step(&SubmitStepIntent {
            execution_id: begun.execution_id,
            step_id: "a".into(),
            session_id: h.session_id.clone(),
            now: 1000,
            operation_id: None,
        })
        .unwrap();
    let entry = watchdog.core().entry(&id).unwrap();
    assert!(entry.lease_until <= entry.max_deadline);
    assert!(entry.lease_until >= 1000);
    assert_eq!(entry.status, crate::watchdog::WatchdogEntryStatus::Armed);

    // Cancellation stops the attempt; termination confirmed by the
    // supervisor is passed on and the watchdog lets go.
    h.supervisor.answer(RuntimeProbe::Absent);
    let mut record = h.engine.get_attempt(begun.execution_id).unwrap();
    h.engine.stop(&mut record, StopCause::Cancelled, None, 1002).unwrap();
    assert_eq!(
        watchdog.core().entry(&id).unwrap().status,
        crate::watchdog::WatchdogEntryStatus::Disarmed
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_refused_renewal_means_the_step_is_not_started() {
    let root = scratch_root("refused-renewal");
    let (projects, oid) = two_step_project(&root);
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    h.engine = h.engine.with_attempt_watchdog(Arc::new(ArmOnlyWatchdog));
    let begun = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    h.supervisor.answer(RuntimeProbe::Absent);
    let err = h
        .engine
        .submit_step(&SubmitStepIntent {
            execution_id: begun.execution_id,
            step_id: "a".into(),
            session_id: h.session_id.clone(),
            now: 1000,
            operation_id: None,
        })
        .unwrap_err();
    assert!(matches!(err, ProtocolError::ExecutionFailed(ref why) if why.contains("refused renewal")), "{err:?}");
    assert!(h.runner.calls().is_empty(), "no container for an unrenewed lease");
    let record = h.engine.get_attempt(begun.execution_id).unwrap();
    assert_eq!(record.state(), AttemptState::Failed);
    assert_eq!(record.stop_cause, Some(StopCause::Interrupted));
    assert!(!held_after_restart(&h.engine, &oid), "slot released after a confirmed stop");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn restart_maps_a_watchdog_degraded_attempt_to_reconciling_never_a_pass() {
    let root = scratch_root("watchdog-degraded");
    let (durable, id, _workspace, oid, projects) = crashed_running_attempt(&root);
    // The supervisor would say Absent (normally: settle as lost); the
    // watchdog's registry says it never confirmed termination, which wins.
    let (engine, sup) = restarted(&root, durable, projects, RuntimeProbe::Absent, 300);
    let engine = engine.with_attempt_watchdog(Arc::new(DegradedWatchdog(id.to_string())));
    assert_eq!(engine.reconcile().unwrap(), 1);
    let record = engine.get_attempt(id).unwrap();
    assert!(
        matches!(record.lifecycle, Some(AttemptState::Reconciling { resumable: false, .. })),
        "{:?}",
        record.lifecycle
    );
    assert!(record.degraded);
    assert!(engine.is_degraded());
    assert!(!record.state().may_emit_success());
    assert!(held_after_restart(&engine, &oid), "capacity retained");
    // Budget spent with no conclusion (flowd's own probe cannot answer
    // either): Unknown, slot still held.
    sup.answer(RuntimeProbe::Undeterminable);
    let mut record = engine.get_attempt(id).unwrap();
    engine.reconcile_uncertain(&mut record, 2000 + 301).unwrap();
    assert_eq!(engine.get_attempt(id).unwrap().state(), AttemptState::Unknown);
    assert!(held_after_restart(&engine, &oid));
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn restart_keeps_a_ready_attempt_the_watchdog_calls_degraded_from_resuming() {
    let root = scratch_root("watchdog-degraded-ready");
    let (projects, oid) = two_step_project(&root);
    let durable = Arc::new(
        DurableStore::new_in_memory("installation-1", forge_flowd_proto_grpc::DurableConfig::default())
            .unwrap(),
    );
    let engine = AttemptEngine::new(projects.clone(), Arc::clone(&durable), root.join("repos"), root.join("runs"))
        .with_runtime_supervisor(Arc::new(FakeSupervisor::new()))
        .with_step_runner(Arc::new(ScriptStepRunner::new()))
        .with_clock(Arc::new(|| 1000));
    let begun = engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    drop(engine);
    let (engine, _sup) = restarted(&root, durable, projects, RuntimeProbe::Absent, 300);
    let engine = engine.with_attempt_watchdog(Arc::new(DegradedWatchdog(begun.execution_id.to_string())));
    engine.reconcile().unwrap();
    let record = engine.get_attempt(begun.execution_id).unwrap();
    assert!(
        matches!(record.lifecycle, Some(AttemptState::Reconciling { resumable: false, .. })),
        "{:?}",
        record.lifecycle
    );
    assert!(record.degraded);
    std::fs::remove_dir_all(&root).ok();
}
