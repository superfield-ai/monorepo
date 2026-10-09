// `clean-vm-install-test`: cancelling an attempt while its step runs
// terminates the runtime and settles promptly (`execution_cancel.rs`).
// Included into `execution.rs`'s test module beside `execution_tests.rs`,
// whose helpers (`harness`, `init_repo`, `project`, `manifest_step`,
// `begin_intent`) it reuses.

/// A runner whose step runs until the supervisor terminates it — a
/// container that sleeps, as the real one does.
struct KillableRunner {
    started: mpsc::Sender<()>,
    killed: Arc<std::sync::atomic::AtomicBool>,
}

impl StepRunner for KillableRunner {
    fn run(
        &self,
        _command: &str,
        _workspace: &Path,
        _sandbox: &SandboxConfig,
        _env: &[(String, String)],
        _label: &str,
        _max_output_bytes: u64,
    ) -> Result<StepRun, String> {
        self.started.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !self.killed.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the step was never terminated"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(StepRun {
            exit_code: Some(137),
            stdout: String::new(),
            stderr: String::new(),
            failed_command: Some("sleep 300".to_string()),
            output_exhausted: false,
        })
    }
}

/// A supervisor whose `terminate` kills the runner above and confirms it.
struct KillingSupervisor {
    killed: Arc<std::sync::atomic::AtomicBool>,
    terminations: std::sync::atomic::AtomicUsize,
}

impl crate::attempt_state::RuntimeSupervisor for KillingSupervisor {
    fn probe(&self, _record: &AttemptRecord) -> crate::attempt_state::RuntimeProbe {
        if self.killed.load(Ordering::SeqCst) {
            crate::attempt_state::RuntimeProbe::Absent
        } else {
            crate::attempt_state::RuntimeProbe::Found
        }
    }
    fn terminate(&self, _record: &AttemptRecord) -> crate::attempt_state::RuntimeProbe {
        self.terminations.fetch_add(1, Ordering::SeqCst);
        self.killed.store(true, Ordering::SeqCst);
        crate::attempt_state::RuntimeProbe::Absent
    }
}

#[test]
fn cancelling_a_running_step_terminates_its_runtime_and_settles_cancelled_promptly() {
    let root = scratch_root("cancel-kills-running");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project(
            "ctl",
            repo.to_str().unwrap(),
            vec![manifest_step("a", "sleep 300"), manifest_step("b", "true")],
        ),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let supervisor = Arc::new(KillingSupervisor {
        killed: Arc::clone(&killed),
        terminations: std::sync::atomic::AtomicUsize::new(0),
    });
    let (started_tx, started_rx) = mpsc::channel();
    let engine = Arc::new(
        h.engine
            .with_step_runner(Arc::new(KillableRunner {
                started: started_tx,
                killed: Arc::clone(&killed),
            }))
            .with_runtime_supervisor(
                Arc::clone(&supervisor) as Arc<dyn crate::attempt_state::RuntimeSupervisor>
            ),
    );
    let begun = engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    let execution_id = begun.execution_id;

    let run_engine = Arc::clone(&engine);
    let run = std::thread::spawn(move || {
        run_engine.submit_step(&SubmitStepIntent {
            execution_id,
            step_id: "a".to_string(),
            session_id: "session-1".to_string(),
            now: 1001,
            operation_id: None,
        })
    });
    started_rx.recv().unwrap();

    // The cancel must settle well inside the control-plane deadline (5 s)
    // even though the step would otherwise run for minutes.
    let cancel_engine = Arc::clone(&engine);
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = cancel_engine.cancel_attempt(execution_id);
        done_tx.send(result).unwrap();
    });
    let cancelled = done_rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("cancel of a running step must not wait for the step");
    assert_eq!(cancelled.unwrap(), AttemptStatus::Cancelled);
    // Once from the cancel request, once more from the attempt's own stop.
    assert!(supervisor.terminations.load(Ordering::SeqCst) >= 1);

    // The owning submission saw the request and ended the attempt itself.
    let outcome = run.join().unwrap().unwrap();
    assert_eq!(outcome.attempt_status, AttemptStatus::Cancelled);
    assert_eq!(outcome.step_status, AttemptStepStatus::Failed);
    assert!(outcome.remaining_step_ids.is_empty());
    let record = engine.get_attempt(execution_id).unwrap();
    assert_eq!(record.status, AttemptStatus::Cancelled);
    assert_eq!(record.steps[1].status, AttemptStepStatus::Skipped);
    assert!(
        record
            .failure_reason
            .as_deref()
            .unwrap_or_default()
            .contains("cancelled by CancelExecution"),
        "{:?}",
        record.failure_reason
    );
    assert!(!Path::new(&begun.workspace).exists(), "the workspace is gone");

    // The slot is free again, and the note did not leak to the next attempt.
    let again = engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .expect("the slot is released");
    assert_ne!(again.execution_id, execution_id);
    assert!(!engine.take_cancel_request(again.execution_id));
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_cancel_request_for_an_attempt_that_is_not_running_is_a_no_op() {
    let root = scratch_root("cancel-not-running");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let begun = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    // Ready, not running: nothing is noted and nothing is terminated.
    h.engine.request_cancel_of_running(begun.execution_id);
    assert!(!h.engine.take_cancel_request(begun.execution_id));
    h.engine.request_cancel_of_running(OperationId::new());
    assert_eq!(h.engine.cancel_attempt(begun.execution_id).unwrap(), AttemptStatus::Cancelled);
    std::fs::remove_dir_all(&root).ok();
}
