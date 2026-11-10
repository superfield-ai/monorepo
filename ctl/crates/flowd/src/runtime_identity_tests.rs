// Runtime-name reconciliation tests (`runtime-name-reconcile`). Included
// into `execution.rs`'s test module after `attempt_state_tests.rs`, so the
// harness, `ScriptStepRunner`, `FakeSupervisor`, `crashed_running_attempt`
// and `restarted` are shared.

use crate::runtime_identity::{self, RuntimeInspection, ATTEMPT_LABEL_KEY};

/// Criterion 1: the name is on the record, derived from (instance,
/// attempt), persisted with Preparing → Ready and so before any `docker
/// run`; the step container's sandbox then carries `--name <that name>`
/// and the three labels.
#[test]
fn the_runtime_name_is_persisted_before_the_first_container_and_names_it() {
    let root = scratch_root("rn-persisted");
    let (projects, oid) = two_step_project(&root);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let begun = h
        .engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();
    let id = begun.execution_id;
    let expected = runtime_identity::runtime_name(crate::reconcile::instance_id(), id);

    // Persisted with the Ready(0) record: no step has run yet.
    let record = h.engine.get_attempt(id).unwrap();
    assert_eq!(record.runtime_name.as_deref(), Some(expected.as_str()));
    assert_eq!(record.lifecycle, Some(AttemptState::Ready { next_step: 0 }));
    assert!(h.runner.calls().is_empty());

    submit(&h, id, "a", 1001).unwrap();
    let sandbox = h.runner.last_sandbox().unwrap();
    let args = &sandbox.docker_args;
    let at = args.iter().position(|a| a == "--name").unwrap();
    assert_eq!(args[at + 1], expected);
    for label in [
        format!("{}={id}", crate::reconcile::RUN_LABEL_KEY),
        format!("{ATTEMPT_LABEL_KEY}={id}"),
    ] {
        let at = args
            .iter()
            .position(|a| a == &label)
            .unwrap_or_else(|| panic!("{label} missing from {args:?}"));
        assert_eq!(args[at - 1], "--label");
    }
    // The instance label is added by `spawn::run_step_commands` itself;
    // the record and the sandbox agree on the one name.
    let record = h.engine.get_attempt(id).unwrap();
    assert_eq!(record.runtime_name.as_deref(), Some(expected.as_str()));
}

/// Criterion 2a: a restart that finds the named container still running
/// adopts the attempt into Reconciling (nothing is re-run) and asked by
/// the persisted name.
#[test]
fn restart_adopts_a_running_named_container_into_reconciling() {
    let root = scratch_root("rn-running");
    let (durable, id, _ws, _oid, projects) = crashed_running_attempt(&root);
    let (engine, sup) = restarted(&root, durable, projects, RuntimeProbe::Found, 300);
    sup.inspect_as(RuntimeInspection::Running);
    assert_eq!(engine.reconcile().unwrap(), 1);
    let record = engine.get_attempt(id).unwrap();
    assert!(
        matches!(record.lifecycle, Some(AttemptState::Reconciling { resumable: false, .. })),
        "{:?}",
        record.lifecycle
    );
    let asked = sup.inspected();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0, record.runtime_name);
    assert!(record.runtime_name.is_some());
    assert_eq!(asked[0].1, AttemptState::Running { step: 0 });
}

/// Criterion 2b: the named container exited while the daemon was down:
/// its exit code is recorded on the step and the attempt goes through
/// Stopping to Failed once removal is confirmed.
#[test]
fn restart_records_the_exit_of_a_named_container_that_finished_unwatched() {
    let root = scratch_root("rn-exited");
    let (durable, id, workspace, oid, projects) = crashed_running_attempt(&root);
    let (engine, sup) = restarted(&root, durable, projects, RuntimeProbe::Found, 300);
    sup.inspect_as(RuntimeInspection::Exited(Some(3)));
    assert_eq!(engine.reconcile().unwrap(), 1);
    let record = engine.get_attempt(id).unwrap();
    assert_eq!(record.lifecycle, Some(AttemptState::Failed));
    assert_eq!(record.stop_cause, Some(StopCause::StepFailed));
    assert_eq!(record.steps[0].exit_code, Some(3));
    assert_eq!(record.steps[0].status, AttemptStepStatus::Failed);
    assert_eq!(record.steps[1].status, AttemptStepStatus::Skipped);
    assert_eq!(
        history(&record),
        vec!["preparing", "ready", "running", "stopping", "failed"]
    );
    assert!(!Path::new(&workspace).exists(), "cleanup confirmed before Failed");
    assert!(!held_after_restart(&engine, &oid), "a settled attempt releases its slot");
}

/// Criterion 2c: the record says Running but no container with the
/// persisted name exists: termination is confirmed-absent, so Stopping →
/// Failed with cause RuntimeLost, never Reconciling or Unknown.
#[test]
fn restart_settles_a_running_record_whose_named_container_is_absent_as_runtime_lost() {
    let root = scratch_root("rn-absent");
    let (durable, id, _ws, oid, projects) = crashed_running_attempt(&root);
    let (engine, sup) = restarted(&root, durable, projects, RuntimeProbe::Absent, 300);
    sup.inspect_as(RuntimeInspection::Absent);
    assert_eq!(engine.reconcile().unwrap(), 1);
    let record = engine.get_attempt(id).unwrap();
    assert_eq!(record.lifecycle, Some(AttemptState::Failed));
    assert_eq!(record.stop_cause, Some(StopCause::RuntimeLost));
    assert_eq!(record.status, AttemptStatus::Failed);
    assert!(record.failure_reason.as_deref().unwrap().contains("runtime name"));
    assert!(!record.lifecycle_history.iter().any(|s| s.is_uncertain()));
    assert!(!held_after_restart(&engine, &oid));
}

/// Criterion 2d: a record still Preparing with no named container is
/// Failed(StartUncertain), and the step runner is never invoked: an
/// uncertain start is never blindly re-run.
#[test]
fn restart_never_reruns_a_preparing_attempt_without_a_container() {
    let root = scratch_root("rn-preparing");
    let (durable, id, _ws, oid, projects) = crashed_running_attempt(&root);
    let mut record = durable.load_attempt(&id).unwrap().unwrap();
    record.lifecycle = Some(AttemptState::Preparing);
    record.lifecycle_history = vec![AttemptState::Preparing];
    record.status = AttemptStatus::Preparing;
    record.steps[0].status = AttemptStepStatus::Pending;
    durable.save_attempt(&record).unwrap();

    let supervisor = Arc::new(FakeSupervisor::new());
    supervisor.inspect_as(RuntimeInspection::Absent);
    let runner = Arc::new(ScriptStepRunner::new());
    let engine = AttemptEngine::new(projects, durable, root.join("repos"), root.join("runs"))
        .with_runtime_supervisor(Arc::clone(&supervisor) as Arc<dyn crate::attempt_state::RuntimeSupervisor>)
        .with_docker_probe(Arc::new(|| true))
        .with_step_runner(Arc::clone(&runner) as Arc<dyn AttemptStepRuntime>)
        .with_clock(Arc::new(|| 2000));
    assert_eq!(engine.reconcile().unwrap(), 1);

    let record = engine.get_attempt(id).unwrap();
    assert_eq!(record.lifecycle, Some(AttemptState::Failed));
    assert_eq!(record.stop_cause, Some(StopCause::StartUncertain));
    assert_eq!(history(&record), vec!["preparing", "stopping", "failed"]);
    assert!(runner.calls().is_empty(), "the step must never be re-run");
    assert!(record.steps.iter().all(|s| s.status == AttemptStepStatus::Skipped));
    assert!(!held_after_restart(&engine, &oid), "a retry is a new attempt");

    // The transition table itself admits the two new causes only into Failed.
    use crate::attempt_state::check_transition;
    for cause in [StopCause::RuntimeLost, StopCause::StartUncertain] {
        let stopping = AttemptState::Stopping { cause };
        assert_eq!(check_transition(stopping, AttemptState::Failed), Ok(()));
        assert!(check_transition(stopping, AttemptState::Cancelled).is_err());
        assert!(check_transition(stopping, AttemptState::TimedOut).is_err());
        assert_eq!(crate::attempt_state::settled_state(cause), AttemptState::Failed);
    }
}

/// Criterion 4: a runner that errors after the name was persisted
/// (`docker create` failed, or never reported). The engine asks the
/// supervisor about the attempt — whose record already carries the name —
/// and decides Failed (confirmed absent) or Reconciling (still there)
/// from the answer, never from the error text.
#[test]
fn a_create_error_after_the_name_was_persisted_is_decided_by_inspection() {
    for (inspection, expect_failed) in [
        (RuntimeInspection::Absent, true),
        (RuntimeInspection::Running, false),
    ] {
        let root = scratch_root("rn-create-error");
        let (projects, oid) = two_step_project(&root);
        let h = harness(projects, root.join("repos"), root.join("runs"));
        let supervisor = Arc::clone(&h.supervisor);
        let engine = h.engine.with_step_runner(Arc::new(LostRunner));
        let begun = engine
            .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
            .unwrap();
        let id = begun.execution_id;
        let name = engine.get_attempt(id).unwrap().runtime_name.clone();
        assert!(name.is_some(), "the name is persisted before the create");

        supervisor.inspect_as(inspection);
        let err = engine
            .submit_step(&SubmitStepIntent {
                execution_id: id,
                step_id: "a".to_string(),
                session_id: "session-1".to_string(),
                now: 1001,
                operation_id: None,
            })
            .unwrap_err();
        assert!(matches!(err, ProtocolError::UnknownOutcome(_)), "{err:?}");

        let record = engine.get_attempt(id).unwrap();
        assert_eq!(record.runtime_name, name);
        if expect_failed {
            assert_eq!(record.lifecycle, Some(AttemptState::Failed), "{inspection:?}");
            assert_eq!(record.stop_cause, Some(StopCause::Interrupted));
            assert!(history(&record).contains(&"reconciling"));
        } else {
            assert!(
                matches!(record.lifecycle, Some(AttemptState::Reconciling { resumable: false, .. })),
                "{inspection:?}: {:?}",
                record.lifecycle
            );
        }
    }
}

/// Criterion 3: the keep set, with no docker: a live (non-terminal)
/// record is kept, a terminal one is not, and the `attempts/<id>`
/// workspace of a kept attempt survives the run_root sweep while every
/// other entry goes.
#[test]
fn the_sweep_keeps_the_workspace_of_a_live_attempt_and_removes_the_rest() {
    // The sweep below asks real docker (when present) and would remove the
    // docker test's fixture containers: serialize behind the same lock.
    let _lock = lock_real_flowd_starts();
    let root = scratch_root("rn-sweep-dirs");
    let (durable, id, workspace, _oid, _projects) = crashed_running_attempt(&root);
    let mut records = durable.list_attempts().unwrap();
    assert_eq!(runtime_identity::live_attempt_ids(&records), HashSet::from([id.to_string()]));
    records[0].lifecycle = Some(AttemptState::Failed);
    assert!(runtime_identity::live_attempt_ids(&records).is_empty());

    let run_root = root.join("runs");
    assert!(Path::new(&workspace).starts_with(&run_root));
    let stale = run_root.join("attempts").join("stale-attempt");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(run_root.join("leftover"), b"x").unwrap();
    let keep = HashSet::from([id.to_string()]);
    // A private instance label (`flowd-docker-tests-race-reconciler`): this
    // test sweeps its own run root, never the containers other tests in this
    // process are running under the process label.
    let instance = test_instance_label("rn-sweep-root");
    let report =
        crate::reconcile::reconcile_orphans_in_instance(&run_root, None, &keep, &instance)
            .expect("sweep; docker ps may be skipped");
    assert!(Path::new(&workspace).exists(), "{report:?}");
    assert!(!stale.exists(), "{report:?}");
    assert!(!run_root.join("leftover").exists(), "{report:?}");
}

/// Criterion 3 against real docker: a container labeled
/// `flowd.attempt=<live id>` (plus this instance's run and instance
/// labels) survives the sweep; a sibling whose attempt is not live is
/// removed.
#[test]
fn the_sweep_leaves_a_live_attempts_container_alone_and_removes_a_dead_ones() {
    let docker = Command::new("docker").arg("version").output();
    if !docker.map(|o| o.status.success()).unwrap_or(false) {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let _lock = lock_real_flowd_starts();
    let live = OperationId::new();
    let dead = OperationId::new();
    // Fixtures and sweep share one private instance label, so the sweep
    // cannot reach a step another test in this process is running.
    let instance = test_instance_label("rn-sweep-docker");
    let run = |attempt: OperationId| -> String {
        let name = runtime_identity::runtime_name(crate::reconcile::instance_id(), attempt);
        let mut args = vec!["run".to_string(), "-d".to_string()];
        args.extend(runtime_identity::docker_args(&name, attempt));
        args.push("--label".to_string());
        args.push(instance.clone());
        args.extend(["alpine:3", "sleep", "300"].map(str::to_string));
        let out = Command::new("docker").args(&args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let live_id = run(live);
    let dead_id = run(dead);
    let live_name = runtime_identity::runtime_name(crate::reconcile::instance_id(), live);

    let root = scratch_root("rn-sweep-docker");
    let keep = HashSet::from([live.to_string()]);
    let report = crate::reconcile::reconcile_orphans_in_instance(
        &root.join("runs"),
        None,
        &keep,
        &instance,
    )
    .unwrap();

    let live_after = runtime_identity::inspect_container(&live_name);
    let dead_after = runtime_identity::inspect_container(
        &runtime_identity::runtime_name(crate::reconcile::instance_id(), dead),
    );
    let attempt_label = runtime_identity::container_attempt(&live_id);
    let _ = Command::new("docker").args(["rm", "-f", &live_id]).output();
    let _ = Command::new("docker").args(["rm", "-f", &dead_id]).output();

    assert_eq!(live_after, RuntimeInspection::Running, "{report:?}");
    assert_eq!(dead_after, RuntimeInspection::Absent, "{report:?}");
    assert_eq!(attempt_label.as_deref(), Some(live.to_string().as_str()));
    assert!(report.kept_attempt_containers.iter().any(|k| live_id.starts_with(k.as_str())));
    assert!(report.removed_containers.iter().any(|k| dead_id.starts_with(k.as_str())));
}

/// The same cross-process lock `reconcile.rs`'s own docker tests take, so
/// a real flowd started by an integration test cannot sweep this test's
/// fixture mid-flight (same path, duplicated because test modules do not
/// share private helpers).
fn lock_real_flowd_starts() -> std::fs::File {
    let path = std::env::temp_dir().join("flowd-real-process-reconcile.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .expect("open cross-process test lock file");
    let rc = unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) };
    assert_eq!(rc, 0, "flock({}) failed", path.display());
    file
}

/// A `flowd.instance=` label unique to one test in one process
/// (`flowd-docker-tests-race-reconciler`).
fn test_instance_label(tag: &str) -> String {
    format!(
        "{}=test-{tag}-{}-{}",
        crate::reconcile::INSTANCE_LABEL_KEY,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}
