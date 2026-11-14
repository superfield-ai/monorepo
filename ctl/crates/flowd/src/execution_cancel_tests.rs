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

impl AttemptStepRuntime for KillableRunner {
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
        // Event awaited: the supervisor's `terminate` flipping `killed`.
        // The cap only stops a broken cancel from hanging the suite; it is
        // far past the test's own 20 s settle bound below.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !self.killed.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out after 120s waiting for the supervisor to terminate the running step"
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
    // Event awaited: the runner reporting that step `a` has started.
    started_rx
        .recv_timeout(std::time::Duration::from_secs(120))
        .expect("timed out after 120s waiting for step `a` to start running");

    // "Promptly" is the property under test: the cancel must not wait for
    // the step, which would otherwise run until the runner's 120 s cap.
    // The bound is 20 s rather than the control-plane's 5 s so a loaded
    // 16-cpu host does not fail it; it still sits far below the 120 s a
    // cancel that waited for the step would take.
    let cancel_engine = Arc::clone(&engine);
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = cancel_engine.cancel_attempt(execution_id);
        done_tx.send(result).unwrap();
    });
    let cancelled = done_rx
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect(
            "timed out after 20s waiting for cancel_attempt to return: \
             cancel of a running step must not wait for the step",
        );
    // Settled already, or still stopping under its own submission.
    let cancelled = cancelled.unwrap();
    assert!(
        matches!(cancelled, AttemptStatus::Cancelled | AttemptStatus::RunningStep),
        "{cancelled:?}"
    );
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

/// A runner whose step, once terminated, still takes as long as the test
/// says to return — a container whose kill and removal are slow on a
/// loaded host.
struct SlowTeardownRunner {
    started: mpsc::Sender<()>,
    killed: Arc<std::sync::atomic::AtomicBool>,
    teardown_done: std::sync::Mutex<mpsc::Receiver<()>>,
}

impl AttemptStepRuntime for SlowTeardownRunner {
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
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !self.killed.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out after 120s waiting for the supervisor to terminate the running step"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Event awaited: the test releasing the teardown. Capped so a
        // broken cancel cannot hang the suite.
        let _ = self
            .teardown_done
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(120));
        Ok(StepRun {
            exit_code: Some(137),
            stdout: String::new(),
            stderr: String::new(),
            failed_command: Some("sleep 300".to_string()),
            output_exhausted: false,
        })
    }
}

/// `flowd-cancel-rpc-times-out-under-load`: the cancel answers `RunningStep`
/// (wire: `STOPPING`) while the step's teardown is still under way, rather
/// than waiting on the submission's lock for it; the submission then ends
/// the attempt as `Cancelled`.
#[test]
fn cancel_answers_stopping_without_waiting_for_a_slow_step_teardown() {
    let root = scratch_root("cancel-slow-teardown");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "sleep 300")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let supervisor = Arc::new(KillingSupervisor {
        killed: Arc::clone(&killed),
        terminations: std::sync::atomic::AtomicUsize::new(0),
    });
    let (started_tx, started_rx) = mpsc::channel();
    let (teardown_tx, teardown_rx) = mpsc::channel();
    let engine = Arc::new(
        h.engine
            .with_step_runner(Arc::new(SlowTeardownRunner {
                started: started_tx,
                killed: Arc::clone(&killed),
                teardown_done: std::sync::Mutex::new(teardown_rx),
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
    started_rx
        .recv_timeout(std::time::Duration::from_secs(120))
        .expect("timed out after 120s waiting for step `a` to start running");

    let cancel_engine = Arc::clone(&engine);
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        done_tx.send(cancel_engine.cancel_attempt(execution_id)).unwrap();
    });
    // The teardown is held open for the whole wait: a cancel that waited
    // for it cannot answer. 20 s is generous for a loaded host.
    let answered = done_rx.recv_timeout(std::time::Duration::from_secs(20));
    teardown_tx.send(()).unwrap();
    let answered = answered.expect(
        "timed out after 20s waiting for cancel_attempt: it waited on the step's teardown",
    );
    assert_eq!(answered.unwrap(), AttemptStatus::RunningStep);
    assert!(supervisor.terminations.load(Ordering::SeqCst) >= 1);

    let outcome = run.join().unwrap().unwrap();
    assert_eq!(outcome.attempt_status, AttemptStatus::Cancelled);
    assert_eq!(engine.get_attempt(execution_id).unwrap().status, AttemptStatus::Cancelled);
    // A second cancel, once settled, reports the settled status.
    assert_eq!(engine.cancel_attempt(execution_id).unwrap(), AttemptStatus::Cancelled);
    std::fs::remove_dir_all(&root).ok();
}

/// `forge-flowd-execution-probe-cancel-tests-fail`: cancelling a prepared
/// attempt answers `STOPPING` (`RunningStep`) without waiting for a slow
/// workspace removal. The attempt ends `Cancelled`, slot freed, only after
/// the removal finishes.
#[test]
fn cancel_of_a_prepared_attempt_does_not_wait_on_slow_workspace_removal() {
    let root = scratch_root("cancel-prepared-slow-removal");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let engine = Arc::new(h.engine);
    engine.arm_background_cancel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let entered_hook = Arc::clone(&entered);
    *engine.workspace_removal_hook.lock().unwrap() = Some(Arc::new(move || {
        entered_hook.store(true, Ordering::SeqCst);
        // Held open past the 5 s control deadline's worth of any real wait.
        let _ = release_rx.lock().unwrap().recv_timeout(std::time::Duration::from_secs(60));
    }));
    let begun = engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    let execution_id = begun.execution_id;

    let cancel_engine = Arc::clone(&engine);
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        done_tx.send(cancel_engine.cancel_attempt(execution_id)).unwrap();
    });
    let answered = done_rx.recv_timeout(std::time::Duration::from_secs(1));
    let answered = answered.expect("cancel of a prepared attempt waited on workspace removal");
    assert_eq!(answered.unwrap(), AttemptStatus::RunningStep);
    // Removal is blocked: nothing is settled and the slot is not free.
    assert_ne!(engine.get_attempt(execution_id).unwrap().status, AttemptStatus::Cancelled);
    // A second cancel while stopping also answers at once.
    assert_eq!(engine.cancel_attempt(execution_id).unwrap(), AttemptStatus::RunningStep);

    release_tx.send(()).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        if engine.get_attempt(execution_id).unwrap().status == AttemptStatus::Cancelled {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out after 60s waiting for the attempt to settle Cancelled after removal"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(entered.load(Ordering::SeqCst));
    std::fs::remove_dir_all(&root).ok();
}
