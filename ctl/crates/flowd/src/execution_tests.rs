// Attempt-engine tests (`flowd-v2-execution-attempts-provenance`).
//
// These tests exercise the authority-owned attempt state machine for real:
// every `begin`/`submit_step`/`cancel_attempt`/`verify_candidate` call runs
// the engine's actual code against a real scratch git repository and a real
// durable store, and steps are executed for real through
// [`ScriptStepRunner`] (a local `sh -c` — real process execution, no Docker
// required on the host). The confined production runner
// ([`ConfinedStepRunner`]) is the same code `crate::spawn::run_step_commands`
// already exercises against Docker; here the state machine must be provable
// on any host, so no test silently skips when Docker is absent.

use super::*;
use forge_flowd_protocol::ManifestStep;
use forge_flowd_proto_grpc::DurableStore;
use std::collections::HashSet;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;

// --- test helpers ----------------------------------------------------------

fn scratch_root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flowd-execution-test-{}-{}-{}",
        std::process::id(),
        name,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("git {:?} failed: {}", args, e));
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A scratch git repository with one commit; returns (repo_dir, head_oid).
fn init_repo(root: &Path, name: &str) -> (PathBuf, String) {
    let repo = root.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.email", "test@flowd"]);
    git(&repo, &["config", "user.name", "flowd test"]);
    std::fs::write(repo.join("README.md"), format!("# test repo {}\n", name)).unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-m", "initial"]);
    let oid = git(&repo, &["rev-parse", "HEAD"]);
    (repo, oid)
}

fn manifest_step(id: &str, command: &str) -> ManifestStep {
    ManifestStep {
        id: id.to_string(),
        command: command.to_string(),
        timeout_seconds: None,
    }
}

/// The path of the gate flow file every fixture project pins.
const GATE_FLOW_PATH: &str = ".forgectl/gate.yaml";

/// Write `text` at `GATE_FLOW_PATH` in the repository at `repo` and commit it
/// on the checked-out branch (`main` for every fixture repository), so the
/// destination's tip holds the gate file the project pins. A directory that
/// is not a git repository is left alone: the project then pins a digest no
/// repository will ever match.
fn commit_gate_flow(repo: &Path, text: &str) {
    if !repo.join(".git").exists() {
        return;
    }
    std::fs::create_dir_all(repo.join(".forgectl")).unwrap();
    std::fs::write(repo.join(GATE_FLOW_PATH), text).unwrap();
    git(repo, &["add", GATE_FLOW_PATH]);
    git(repo, &["commit", "-m", "gate flow", "--allow-empty"]);
}

/// A registered project that pins a gate flow file with `steps`, which is
/// committed to the repository's trunk (`main`). The steps live only in that
/// file: the project holds a path and a digest.
fn project(project_id: &str, repository: &str, steps: Vec<ManifestStep>) -> RegisteredProject {
    let pairs: Vec<(&str, &str)> = steps
        .iter()
        .map(|s| (s.id.as_str(), s.command.as_str()))
        .collect();
    let (text, gate_flow) = forge_flowd_protocol::GateFlowPin::render("gate", GATE_FLOW_PATH, &pairs);
    commit_gate_flow(Path::new(repository), &text);
    RegisteredProject {
        project_id: project_id.to_string(),
        repository: repository.to_string(),
        protected_destination: "refs/heads/main".to_string(),
        allowed_staging_refs: vec!["refs/heads/staging/merge".to_string()],
        gate_flow,
        execution_profile: "ci-unprivileged".to_string(),
        image: "ci-image:latest".to_string(),
        builder_image: "docker:27".to_string(),
        builder_platform: "linux/amd64".to_string(),
        image_contexts: Vec::new(),
        secrets: Vec::new(),
        mounts: Vec::new(),
        network_rules: Vec::new(),
        allowed_parameters: Vec::new(),
        defaults: forge_flowd_protocol::ManifestDefaults {
            max_runtime_seconds: 600,
            lease_seconds: 60,
            max_attempt_duration_seconds: 3600,
        },
        runtime_limits: forge_flowd_protocol::ResourceLimits::default(),
        policy_version: "1".to_string(),
        allow_submodules: false,
        trusted_executors: Vec::new(),
        revoked_keys: Vec::new(),
        receipt_freshness_seconds: None,
        ancestry_rule: None,
        pinned_policy: None,
        application: None,
    }
}

/// A step runner that really executes `sh -c <command>` in the workspace
/// (no Docker), records every invocation, and can be told to fail specific
/// commands.
#[derive(Debug)]
struct ScriptStepRunner {
    fail_commands: Mutex<HashSet<String>>,
    canned: Mutex<Vec<(String, String)>>,
    #[allow(clippy::type_complexity)]
    calls: Mutex<Vec<(String, Vec<(String, String)>, SandboxConfig)>>,
}

impl ScriptStepRunner {
    fn new() -> Self {
        ScriptStepRunner {
            fail_commands: Mutex::new(HashSet::new()),
            canned: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn fail(&self, command: &str) {
        self.fail_commands.lock().unwrap().insert(command.to_string());
    }

    /// Answer any command containing `needle` with exit 0 and `stdout`,
    /// without executing anything — used to stand in for the confined
    /// builder on hosts where the builder image is not present.
    fn answer(&self, needle: &str, stdout: &str) {
        self.canned
            .lock()
            .unwrap()
            .push((needle.to_string(), stdout.to_string()));
    }

    fn calls(&self) -> Vec<(String, Vec<(String, String)>)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(c, env, _)| (c.clone(), env.clone()))
            .collect()
    }

    fn last_sandbox(&self) -> Option<SandboxConfig> {
        self.calls.lock().unwrap().last().map(|(_, _, s)| s.clone())
    }
}

impl AttemptStepRuntime for ScriptStepRunner {
    fn run(
        &self,
        command: &str,
        workspace: &Path,
        sandbox: &SandboxConfig,
        env: &[(String, String)],
        _label: &str,
        _max_output_bytes: u64,
    ) -> Result<StepRun, String> {
        self.calls
            .lock()
            .unwrap()
            .push((command.to_string(), env.to_vec(), sandbox.clone()));
        if self.fail_commands.lock().unwrap().contains(command) {
            return Ok(StepRun {
                exit_code: Some(1),
                stdout: String::new(),
                stderr: "scripted failure".to_string(),
                failed_command: Some(command.to_string()),
                output_exhausted: false,
            });
        }
        if let Some((_, stdout)) = self
            .canned
            .lock()
            .unwrap()
            .iter()
            .find(|(needle, _)| command.contains(needle))
        {
            return Ok(StepRun {
                exit_code: Some(0),
                stdout: stdout.clone(),
                stderr: String::new(),
                failed_command: None,
                output_exhausted: false,
            });
        }
        let out = Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(workspace)
            .envs(env.iter().cloned())
            .output()
            .map_err(|e| format!("cannot spawn sh: {}", e))?;
        Ok(StepRun {
            exit_code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            failed_command: if out.status.success() {
                None
            } else {
                Some(command.to_string())
            },
            output_exhausted: false,
        })
    }
}

/// A scripted runtime supervisor: answers `probe`/`terminate` with whatever
/// the test set, so termination confirmation (found / absent /
/// undeterminable) is driven by the test, not by a Docker daemon.
#[derive(Debug)]
struct FakeSupervisor {
    probe: Mutex<crate::attempt_state::RuntimeProbe>,
    terminate: Mutex<crate::attempt_state::RuntimeProbe>,
    /// The name-based answer (`runtime-name-reconcile`); `None` derives it
    /// from `probe` like the trait default.
    inspection: Mutex<Option<crate::runtime_identity::RuntimeInspection>>,
    /// Every record `inspect` was asked about: (runtime_name, state).
    inspected: Mutex<Vec<(Option<String>, AttemptState)>>,
}

impl FakeSupervisor {
    fn new() -> Self {
        FakeSupervisor {
            probe: Mutex::new(crate::attempt_state::RuntimeProbe::Absent),
            terminate: Mutex::new(crate::attempt_state::RuntimeProbe::Absent),
            inspection: Mutex::new(None),
            inspected: Mutex::new(Vec::new()),
        }
    }

    fn answer(&self, probe: crate::attempt_state::RuntimeProbe) {
        *self.probe.lock().unwrap() = probe;
        *self.terminate.lock().unwrap() = probe;
    }

    /// Script the by-name inspection: `Exited` reads as `Found` for the
    /// probe and `Absent` for termination (removing an exited container
    /// always succeeds).
    #[allow(dead_code)]
    fn inspect_as(&self, inspection: crate::runtime_identity::RuntimeInspection) {
        use crate::attempt_state::RuntimeProbe;
        use crate::runtime_identity::RuntimeInspection;
        *self.inspection.lock().unwrap() = Some(inspection);
        *self.probe.lock().unwrap() = inspection.probe();
        *self.terminate.lock().unwrap() = match inspection {
            RuntimeInspection::Running => RuntimeProbe::Found,
            RuntimeInspection::Exited(_) | RuntimeInspection::Absent => RuntimeProbe::Absent,
            RuntimeInspection::Undeterminable => RuntimeProbe::Undeterminable,
        };
    }

    #[allow(dead_code)]
    fn inspected(&self) -> Vec<(Option<String>, AttemptState)> {
        self.inspected.lock().unwrap().clone()
    }
}

impl crate::attempt_state::RuntimeSupervisor for FakeSupervisor {
    fn probe(&self, _record: &AttemptRecord) -> crate::attempt_state::RuntimeProbe {
        *self.probe.lock().unwrap()
    }

    fn terminate(&self, _record: &AttemptRecord) -> crate::attempt_state::RuntimeProbe {
        *self.terminate.lock().unwrap()
    }

    fn inspect(&self, record: &AttemptRecord) -> crate::runtime_identity::RuntimeInspection {
        self.inspected
            .lock()
            .unwrap()
            .push((record.runtime_name.clone(), record.state()));
        match *self.inspection.lock().unwrap() {
            Some(inspection) => inspection,
            None => match self.probe(record) {
                crate::attempt_state::RuntimeProbe::Found => {
                    crate::runtime_identity::RuntimeInspection::Running
                }
                crate::attempt_state::RuntimeProbe::Absent => {
                    crate::runtime_identity::RuntimeInspection::Absent
                }
                crate::attempt_state::RuntimeProbe::Undeterminable => {
                    crate::runtime_identity::RuntimeInspection::Undeterminable
                }
            },
        }
    }
}

struct Harness {
    #[allow(dead_code)]
    root: PathBuf,
    engine: AttemptEngine,
    runner: Arc<ScriptStepRunner>,
    supervisor: Arc<FakeSupervisor>,
    clock: Arc<AtomicU64>,
    session_id: String,
}

fn harness(projects: HashMap<String, RegisteredProject>, repos_root: PathBuf, run_root: PathBuf) -> Harness {
    let durable = Arc::new(
        DurableStore::new_in_memory("installation-1", forge_flowd_proto_grpc::DurableConfig::default())
            .unwrap(),
    );
    let runner = Arc::new(ScriptStepRunner::new());
    let supervisor = Arc::new(FakeSupervisor::new());
    let clock = Arc::new(AtomicU64::new(1000));
    let clock_handle = Arc::clone(&clock);
    let engine = AttemptEngine::new(projects, durable, repos_root, run_root.clone())
        .with_step_runner(Arc::clone(&runner) as Arc<dyn AttemptStepRuntime>)
        .with_runtime_supervisor(
            Arc::clone(&supervisor) as Arc<dyn crate::attempt_state::RuntimeSupervisor>
        )
        .with_docker_probe(Arc::new(|| true))
        .with_clock(Arc::new(move || clock_handle.load(Ordering::SeqCst)));
    Harness {
        root: run_root,
        engine,
        runner,
        supervisor,
        clock,
        session_id: "session-1".to_string(),
    }
}

fn begin_intent(project_id: &str, source_oid: &str, commands: Vec<String>) -> BeginExecutionIntent {
    BeginExecutionIntent {
        spec: ExecutionSpec {
            project_id: project_id.to_string(),
            source_oid: source_oid.to_string(),
            commands,
            ..ExecutionSpec::default()
        },
        idempotency_key: format!("key-{}", project_id),
        workspace: None,
        destination_ref: None,
        staging_ref: None,
        candidate_oid: None,
        session_id: "session-1".to_string(),
        now: 1000,
    }
}

// --- admission, resolution, expectations ------------------------------------

#[test]
fn begin_resolves_the_registered_project_and_verifies_the_source_object() {
    let root = scratch_root("begin");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("build", "test -f README.md")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let outcome = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin");
    assert!(outcome.gate_eligible);
    assert_eq!(outcome.required_step_ids, vec!["build"]);
    assert!(outcome.manifest_digest.starts_with("sha256:"));

    // The workspace is a real checkout of the exact source object.
    let workspace = Path::new(&outcome.workspace);
    assert!(workspace.join("README.md").exists());
    let head = git(workspace, &["rev-parse", "HEAD"]);
    assert_eq!(head, oid);

    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.status, AttemptStatus::Ready);
    assert_eq!(record.manifest.source_oid, oid);
    assert_eq!(record.manifest.object_format, "sha1");
    assert_eq!(record.manifest.repository, repo.to_str().unwrap());
    assert_eq!(record.manifest.steps[0].command, "test -f README.md");
    // The workspace's hooks are pointed at /dev/null.
    let hooks = git(workspace, &["config", "--get", "core.hooksPath"]);
    assert_eq!(hooks, "/dev/null");

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn begin_refuses_an_unregistered_project() {
    let root = scratch_root("unregistered");
    let h = harness(HashMap::new(), root.join("repos"), root.join("runs"));
    let err = h
        .engine
        .begin(
            &begin_intent("nope", &"a".repeat(40), vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .unwrap_err();
    assert!(matches!(err, ProtocolError::PolicyDenied(_)), "{:?}", err);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn begin_refuses_a_source_object_absent_from_the_registered_repository() {
    let root = scratch_root("absent-source");
    let (repo, _oid) = init_repo(&root, "ctl");
    let (other_repo, other_oid) = init_repo(&root, "other");
    let _ = other_repo;
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("build", "true")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let err = h
        .engine
        .begin(
            &begin_intent("ctl", &other_oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .unwrap_err();
    assert!(matches!(err, ProtocolError::InvalidRequest(_)), "{:?}", err);
    assert!(err.to_string().contains("not found"), "{}", err);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn caller_hashes_and_commands_are_expectations_never_trusted_facts() {
    let root = scratch_root("expectations");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project(
            "ctl",
            repo.to_str().unwrap(),
            vec![
                manifest_step("build", "true"),
                manifest_step("test", "false"),
            ],
        ),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));

    // A caller command list that does not match the authority-resolved
    // manifest is refused by name.
    let err = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec!["true".to_string()]),
            OperationId::new(),
            OperationId::new(),
        )
        .unwrap_err();
    assert!(matches!(err, ProtocolError::InvalidRequest(_)), "{:?}", err);
    assert!(
        err.to_string().contains("expectations to compare"),
        "{}",
        err
    );

    // A caller workflow digest that does not match the resolved manifest
    // digest is refused by name.
    let mut intent = begin_intent("ctl", &oid, vec![]);
    intent.spec.workflow_digest = "sha256:deadbeef".to_string();
    let err = h
        .engine
        .begin(&intent, OperationId::new(), OperationId::new())
        .unwrap_err();
    assert!(matches!(err, ProtocolError::InvalidRequest(_)), "{:?}", err);
    assert!(err.to_string().contains("workflow_digest"), "{}", err);

    // An exact match is accepted.
    let outcome = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec!["true".to_string(), "false".to_string()]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin with matching commands");
    assert_eq!(outcome.required_step_ids, vec!["build", "test"]);
    std::fs::remove_dir_all(&root).ok();
}

// --- one slot, one workspace, one complete attempt --------------------------

#[test]
fn one_slot_and_one_workspace_cover_every_sequential_step() {
    let root = scratch_root("one-slot");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project(
            "ctl",
            repo.to_str().unwrap(),
            vec![manifest_step("a", "true"), manifest_step("b", "true")],
        ),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let first = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("first begin");

    // A second begin for the same project is RESOURCE_EXHAUSTED — one
    // execution slot per project — and creates no pending work: no attempt
    // record, and the refused admission's operations are settled terminal.
    let err = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .unwrap_err();
    assert!(matches!(err, ProtocolError::ResourceExhausted(_)), "{:?}", err);
    assert!(err.to_string().contains("one execution slot"), "{}", err);
    assert_eq!(
        h.engine.durable().list_attempts().unwrap().len(),
        1,
        "a refused begin must not create an attempt record"
    );

    // Both steps run in the same workspace.
    let w1 = first.workspace.clone();
    h.engine
        .submit_step(&SubmitStepIntent {
            execution_id: first.execution_id,
            step_id: "a".to_string(),
            session_id: h.session_id.clone(),
            now: 1001,
            operation_id: None,
        })
        .expect("step a");
    h.engine
        .submit_step(&SubmitStepIntent {
            execution_id: first.execution_id,
            step_id: "b".to_string(),
            session_id: h.session_id.clone(),
            now: 1002,
            operation_id: None,
        })
        .expect("step b");
    let record = h.engine.get_attempt(first.execution_id).unwrap();
    assert_eq!(record.status, AttemptStatus::Succeeded);
    assert_eq!(record.workspace, w1);
    // The workspace is gone after finalization.
    assert!(!Path::new(&w1).exists());

    // The slot is released only after the terminal attempt: a fresh begin
    // now succeeds and gets a fresh workspace.
    let second = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("second begin after terminal");
    assert_ne!(second.workspace, w1);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn only_the_next_manifest_step_is_accepted() {
    let root = scratch_root("next-step");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project(
            "ctl",
            repo.to_str().unwrap(),
            vec![manifest_step("a", "true"), manifest_step("b", "true")],
        ),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let outcome = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin");

    // Submitting step b before a is refused; an arbitrary replacement
    // command cannot be smuggled in either (the manifest is fixed).
    for bad in ["b", "not-a-step"] {
        let err = h
            .engine
            .submit_step(&SubmitStepIntent {
                execution_id: outcome.execution_id,
                step_id: bad.to_string(),
                session_id: h.session_id.clone(),
                now: 1001,
                operation_id: None,
            })
            .unwrap_err();
        assert!(
            matches!(err, ProtocolError::StalePrecondition(_)),
            "{:?}",
            err
        );
        assert!(err.to_string().contains("expected a"), "{}", err);
    }
    h.engine
        .submit_step(&SubmitStepIntent {
            execution_id: outcome.execution_id,
            step_id: "a".to_string(),
            session_id: h.session_id.clone(),
            now: 1001,
            operation_id: None,
        })
        .expect("step a");
    // Only b remains.
    let err = h
        .engine
        .submit_step(&SubmitStepIntent {
            execution_id: outcome.execution_id,
            step_id: "a".to_string(),
            session_id: h.session_id.clone(),
            now: 1002,
            operation_id: None,
        })
        .unwrap_err();
    assert!(matches!(err, ProtocolError::StalePrecondition(_)), "{:?}", err);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_failed_or_mixed_attempt_cannot_pass() {
    let root = scratch_root("cannot-pass");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project(
            "ctl",
            repo.to_str().unwrap(),
            vec![manifest_step("a", "true"), manifest_step("b", "true")],
        ),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    h.runner.fail("true");

    let outcome = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin");
    let submission = h
        .engine
        .submit_step(&SubmitStepIntent {
            execution_id: outcome.execution_id,
            step_id: "a".to_string(),
            session_id: h.session_id.clone(),
            now: 1001,
            operation_id: None,
        })
        .expect("step a submission");
    assert_eq!(submission.step_status, AttemptStepStatus::Failed);
    assert_eq!(submission.attempt_status, AttemptStatus::Failed);
    assert!(submission.remaining_step_ids.is_empty());

    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.status, AttemptStatus::Failed);
    assert!(record.failure_reason.as_deref().unwrap().contains("step a failed"));

    // Retrying the failed step on the same attempt is refused: a failed
    // attempt cannot become passing by resubmitting.
    let err = h
        .engine
        .submit_step(&SubmitStepIntent {
            execution_id: outcome.execution_id,
            step_id: "a".to_string(),
            session_id: h.session_id.clone(),
            now: 1002,
            operation_id: None,
        })
        .unwrap_err();
    assert!(matches!(err, ProtocolError::StalePrecondition(_)), "{:?}", err);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn cancellation_invalidates_the_attempt_and_releases_the_slot() {
    let root = scratch_root("cancel");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let outcome = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin");

    let status = h.engine.cancel_attempt(outcome.execution_id).expect("cancel");
    assert_eq!(status, AttemptStatus::Cancelled);
    // Idempotent.
    assert_eq!(h.engine.cancel_attempt(outcome.execution_id).unwrap(), AttemptStatus::Cancelled);

    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.status, AttemptStatus::Cancelled);
    assert_eq!(record.steps[0].status, AttemptStepStatus::Skipped);

    // A cancelled attempt cannot be submitted against, and the slot is
    // free for a fresh complete attempt.
    let err = h
        .engine
        .submit_step(&SubmitStepIntent {
            execution_id: outcome.execution_id,
            step_id: "a".to_string(),
            session_id: h.session_id.clone(),
            now: 1001,
            operation_id: None,
        })
        .unwrap_err();
    assert!(matches!(err, ProtocolError::StalePrecondition(_)), "{:?}", err);
    h.engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("fresh begin after cancel");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn cancelling_a_running_step_never_releases_its_workspace_or_slot_before_the_step_returns() {
    struct BlockingRunner {
        started: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl AttemptStepRuntime for BlockingRunner {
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
            self.release.lock().unwrap().recv().unwrap();
            Ok(StepRun {
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
                failed_command: None,
                output_exhausted: false,
            })
        }
    }

    let root = scratch_root("cancel-running");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project(
            "ctl",
            repo.to_str().unwrap(),
            vec![manifest_step("a", "true"), manifest_step("b", "true")],
        ),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let engine = Arc::new(h.engine.with_step_runner(Arc::new(BlockingRunner {
        started: started_tx,
        release: Mutex::new(release_rx),
    })));
    let first = engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap();

    let run_engine = Arc::clone(&engine);
    let run_id = first.execution_id;
    let run = std::thread::spawn(move || {
        run_engine.submit_step(&SubmitStepIntent {
            execution_id: run_id,
            step_id: "a".to_string(),
            session_id: "session-1".to_string(),
            now: 1001,
            operation_id: None,
        })
    });
    started_rx.recv().unwrap();

    // The cancel answers `RunningStep` (stopping) without waiting for the
    // step (`flowd-cancel-rpc-times-out-under-load`); what it must not do
    // is free the workspace or the slot while the step's code still runs.
    let cancel_engine = Arc::clone(&engine);
    let (cancel_tx, cancel_rx) = mpsc::channel();
    std::thread::spawn(move || cancel_tx.send(cancel_engine.cancel_attempt(run_id)).unwrap());
    // Event awaited: the cancel's answer; 20 s is generous for a loaded host.
    let answered = cancel_rx.recv_timeout(std::time::Duration::from_secs(20));
    if answered.is_err() {
        release_tx.send(()).unwrap();
    }
    let answered = answered.expect("timed out after 20s: the cancel waited for the running step");
    assert_eq!(answered.unwrap(), AttemptStatus::RunningStep);
    assert!(Path::new(&first.workspace).exists());
    let busy = engine.begin(
        &begin_intent("ctl", &oid, vec![]),
        OperationId::new(),
        OperationId::new(),
    );
    assert!(matches!(busy, Err(ProtocolError::ResourceExhausted(_))));

    release_tx.send(()).unwrap();
    // The step finished after the cancel was requested: its result is
    // discarded and the attempt ends cancelled (`execution_cancel.rs`).
    assert_eq!(run.join().unwrap().unwrap().attempt_status, AttemptStatus::Cancelled);
    assert_eq!(engine.cancel_attempt(run_id).unwrap(), AttemptStatus::Cancelled);
    assert!(!Path::new(&first.workspace).exists());
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn lease_expiry_abandons_the_attempt_and_releases_the_slot() {
    let root = scratch_root("lease");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let outcome = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin");
    let first_workspace = outcome.workspace.clone();

    // The lease covers gaps between submissions: a submission long after
    // the lease abandons the attempt rather than running the step.
    h.clock.store(1000 + 61, Ordering::SeqCst); // lease_seconds = 60
    let err = h
        .engine
        .submit_step(&SubmitStepIntent {
            execution_id: outcome.execution_id,
            step_id: "a".to_string(),
            session_id: h.session_id.clone(),
            now: 1061,
            operation_id: None,
        })
        .unwrap_err();
    assert!(matches!(err, ProtocolError::StalePrecondition(_)), "{:?}", err);
    assert!(err.to_string().contains("abandoned"), "{}", err);

    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.status, AttemptStatus::Abandoned);
    assert!(!Path::new(&first_workspace).exists(), "workspace cleaned up");

    // A fresh attempt starts fresh.
    h.engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("fresh begin after abandonment");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_submission_from_a_non_owner_session_is_refused() {
    let root = scratch_root("owner");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let outcome = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin");
    let err = h
        .engine
        .submit_step(&SubmitStepIntent {
            execution_id: outcome.execution_id,
            step_id: "a".to_string(),
            session_id: "session-other".to_string(),
            now: 1001,
            operation_id: None,
        })
        .unwrap_err();
    assert!(matches!(err, ProtocolError::PolicyDenied(_)), "{:?}", err);
    std::fs::remove_dir_all(&root).ok();
}

// --- developer mutable workspaces -------------------------------------------

#[test]
fn developer_mutable_workspace_runs_are_labeled_non_gating() {
    let root = scratch_root("non-gating");
    let dev_workspace = root.join("runs").join("dev-workspace");
    std::fs::create_dir_all(&dev_workspace).unwrap();
    std::fs::write(dev_workspace.join("WIP.txt"), "wip").unwrap();
    // The steps are the pinned gate file's even for a developer run, so the
    // registered repository must have a trunk to read it from.
    let (repo, _initial) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));

    let mut intent = begin_intent("ctl", "", vec![]);
    intent.workspace = Some(dev_workspace.display().to_string());
    let outcome = h
        .engine
        .begin(&intent, OperationId::new(), OperationId::new())
        .expect("begin with developer workspace");
    assert!(!outcome.gate_eligible);

    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert!(!record.manifest.gate_eligible);
    assert_eq!(record.manifest.source_oid, "");
    // No checkout was made: the daemon never touched the caller's path
    // beyond running steps in it.
    assert!(dev_workspace.join("WIP.txt").exists());
    std::fs::remove_dir_all(&root).ok();
}

// --- a candidate cannot change the gate steps ----------------------------------

/// Policy adoption is retired (`flowd-gate-steps-from-pinned-flow-file`): a
/// candidate's own `.forgectl.yaml` and gate file never contribute steps. The
/// steps are the pinned file's, read from trunk, whatever the candidate holds.
#[test]
fn a_candidates_own_ci_workflow_and_gate_file_cannot_change_the_gate_steps() {
    let root = scratch_root("no-adoption");
    let (repo, _initial) = init_repo(&root, "ctl");
    let p = project(
        "ctl",
        repo.to_str().unwrap(),
        vec![
            manifest_step("build", "echo registered-build"),
            manifest_step("test", "echo registered-test"),
        ],
    );
    // A candidate that rewrites the gate file to a single weaker step and
    // names it in its own project file.
    git(&repo, &["checkout", "-q", "-B", "cand", "main"]);
    std::fs::write(repo.join(".forgectl.yaml"), "ci:\n  workflow: .forgectl/gate.yaml\n").unwrap();
    std::fs::write(
        repo.join(GATE_FLOW_PATH),
        "name: gate\nsteps:\n  - id: build\n    run: echo sneaky\n",
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "weaken the gate"]);
    let cand = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "main"]);
    let mut projects = HashMap::new();
    projects.insert("ctl".to_string(), p);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let outcome = h
        .engine
        .begin(&begin_intent("ctl", &cand, vec![]), OperationId::new(), OperationId::new())
        .expect("begin with a candidate that rewrote the gate file");
    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.manifest.required_step_ids, vec!["build", "test"]);
    assert_eq!(record.manifest.steps[0].command, "echo registered-build");
    assert_eq!(record.manifest.steps[1].command, "echo registered-test");
    std::fs::remove_dir_all(&root).ok();
}

// --- exact merge-candidate binding ------------------------------------------

fn publish_candidate(repo: &Path, branch: &str, base: &str, file: &str, content: &str) -> String {
    git(repo, &["checkout", "-B", branch, base]);
    std::fs::write(repo.join(file), content).unwrap();
    git(repo, &["add", file]);
    git(repo, &["commit", "-m", "candidate"]);
    let oid = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["checkout", "main"]);
    oid
}

#[test]
fn candidate_binding_verifies_the_exact_object_intended_for_the_destination() {
    let root = scratch_root("candidate");
    let (repo, _oid) = init_repo(&root, "ctl");
    let candidate = publish_candidate(&repo, "staging/merge", "main", "candidate.txt", "c1");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));

    // The exact candidate object on the allowed staging ref binds.
    let binding = h
        .engine
        .verify_candidate(&CandidateRequest {
            project_id: "ctl".to_string(),
            destination_ref: "refs/heads/main".to_string(),
            staging_ref: "refs/heads/staging/merge".to_string(),
            candidate_oid: candidate.clone(),
            now: 1000,
        })
        .expect("verify candidate");
    assert_eq!(binding.candidate_oid, candidate);
    assert_eq!(binding.object_format, "sha1");

    // A moved staging ref is refused: the evidence must bind the exact
    // object later offered to the gate, never a moved trunk reuse.
    let moved = publish_candidate(&repo, "staging/merge", "main", "candidate.txt", "c2");
    let err = h
        .engine
        .verify_candidate(&CandidateRequest {
            project_id: "ctl".to_string(),
            destination_ref: "refs/heads/main".to_string(),
            staging_ref: "refs/heads/staging/merge".to_string(),
            candidate_oid: candidate.clone(),
            now: 1001,
        })
        .unwrap_err();
    assert!(matches!(err, ProtocolError::StalePrecondition(_)), "{:?}", err);
    assert!(err.to_string().contains("candidate moved"), "{}", err);
    // The new object itself verifies fine.
    h.engine
        .verify_candidate(&CandidateRequest {
            project_id: "ctl".to_string(),
            destination_ref: "refs/heads/main".to_string(),
            staging_ref: "refs/heads/staging/merge".to_string(),
            candidate_oid: moved.clone(),
            now: 1001,
        })
        .expect("verify moved candidate itself");

    // An unregistered staging ref and a wrong destination are refused.
    let err = h
        .engine
        .verify_candidate(&CandidateRequest {
            project_id: "ctl".to_string(),
            destination_ref: "refs/heads/main".to_string(),
            staging_ref: "refs/heads/feature/anything".to_string(),
            candidate_oid: moved.clone(),
            now: 1002,
        })
        .unwrap_err();
    assert!(matches!(err, ProtocolError::PolicyDenied(_)), "{:?}", err);
    let err = h
        .engine
        .verify_candidate(&CandidateRequest {
            project_id: "ctl".to_string(),
            destination_ref: "refs/heads/other".to_string(),
            staging_ref: "refs/heads/staging/merge".to_string(),
            candidate_oid: moved.clone(),
            now: 1002,
        })
        .unwrap_err();
    assert!(matches!(err, ProtocolError::PolicyDenied(_)), "{:?}", err);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn begin_records_the_candidate_binding_in_the_manifest() {
    let root = scratch_root("candidate-begin");
    let (repo, _oid) = init_repo(&root, "ctl");
    let candidate = publish_candidate(&repo, "staging/merge", "main", "c.txt", "c");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let mut intent = begin_intent("ctl", &candidate, vec![]);
    intent.destination_ref = Some("refs/heads/main".to_string());
    intent.staging_ref = Some("refs/heads/staging/merge".to_string());
    intent.candidate_oid = Some(candidate.clone());
    let outcome = h
        .engine
        .begin(&intent, OperationId::new(), OperationId::new())
        .expect("begin with candidate binding");
    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    let binding = record.manifest.candidate.expect("candidate binding recorded");
    assert_eq!(binding.candidate_oid, candidate);
    assert_eq!(binding.destination_ref, "refs/heads/main");
    assert_eq!(binding.staging_ref, "refs/heads/staging/merge");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn begin_rejects_a_verified_candidate_when_the_test_source_differs() {
    let root = scratch_root("candidate-source-mismatch");
    let (repo, old_source) = init_repo(&root, "ctl");
    let candidate = publish_candidate(&repo, "staging/merge", "main", "c.txt", "c");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let mut intent = begin_intent("ctl", &old_source, vec![]);
    intent.destination_ref = Some("refs/heads/main".to_string());
    intent.staging_ref = Some("refs/heads/staging/merge".to_string());
    intent.candidate_oid = Some(candidate);
    let execution_id = OperationId::new();
    let err = h
        .engine
        .begin(&intent, execution_id, OperationId::new())
        .unwrap_err();
    assert!(matches!(err, ProtocolError::StalePrecondition(_)), "{err:?}");
    assert!(err.to_string().contains("tested source object"), "{err}");
    assert!(!root.join("runs/attempts").join(execution_id.to_string()).exists());
    let private_clone = root.join("repos/ctl");
    let worktree_list = git(&private_clone, &["worktree", "list", "--porcelain"]);
    assert!(!worktree_list.contains(&execution_id.to_string()));
    std::fs::remove_dir_all(&root).ok();
}

// --- confined builder -------------------------------------------------------

fn repo_with_dockerfile(root: &Path, dockerfile: &str) -> (PathBuf, String) {
    let (repo, _oid) = init_repo(root, "ctl");
    std::fs::create_dir_all(repo.join("ci")).unwrap();
    std::fs::write(repo.join("ci/Dockerfile"), dockerfile).unwrap();
    git(&repo, &["add", "ci/Dockerfile"]);
    git(&repo, &["commit", "-m", "add dockerfile"]);
    let oid = git(&repo, &["rev-parse", "HEAD"]);
    (repo, oid)
}

#[test]
fn builder_records_recipe_context_base_image_entrypoint_and_platform() {
    let root = scratch_root("builder");
    let (repo, oid) = repo_with_dockerfile(
        &root,
        "FROM --platform=linux/arm64 alpine:3.20\nRUN echo hi\nENTRYPOINT [\"/bin/sh\",\"-c\"]\n",
    );
    let mut projects = HashMap::new();
    let mut p = project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]);
    p.image = "dockerfile:ci/Dockerfile".to_string();
    projects.insert("ctl".to_string(), p);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    // The script runner answers the builder's digest query the way the
    // confined builder would.
    h.runner
        .answer("docker build", "FLOWD_BUILD_DIGEST=sha256:0123456789abcdef\n");
    let engine = h.engine.with_step_runner(Arc::clone(&h.runner) as Arc<dyn AttemptStepRuntime>);
    let outcome = engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin with dockerfile image");
    let record = engine.get_attempt(outcome.execution_id).unwrap();
    let build = record.manifest.build.expect("build provenance recorded");
    assert_eq!(build.recipe_digest, format!("sha256:{}", sha256_hex(b"FROM --platform=linux/arm64 alpine:3.20\nRUN echo hi\nENTRYPOINT [\"/bin/sh\",\"-c\"]\n")));
    assert_eq!(build.base_image, "alpine:3.20");
    assert_eq!(build.platform, "linux/arm64");
    assert_eq!(build.entrypoint, vec!["/bin/sh", "-c"]);
    assert_eq!(build.context, "ci");
    assert_eq!(build.result_digest.as_deref(), Some("sha256:0123456789abcdef"));
    assert!(build.result_image.starts_with("flowd-builder/"));

    // The builder invocation carried no host mounts, no Docker control
    // credentials and no push credentials.
    let builder_command = h
        .runner
        .calls()
        .first()
        .expect("builder ran")
        .0
        .clone();
    assert!(builder_command.contains("docker build"), "{}", builder_command);
    for forbidden in [
        "docker.sock", "DOCKER_CONFIG", "DOCKER_AUTH", "docker login", "docker push", "--mount",
    ] {
        assert!(
            !builder_command.contains(forbidden),
            "builder command must not carry {}: {}",
            forbidden,
            builder_command
        );
    }
    // The builder container itself is the confined nested-engine profile.
    let sandbox = h.runner.last_sandbox().expect("builder sandbox");
    assert!(sandbox.nested_containers, "builder runs with the nested-engine grant");
    assert_eq!(sandbox.image, "docker:27");
    std::fs::remove_dir_all(&root).ok();
}

/// `forgectl-ci-image-named-build-contexts`: the confined builder passes the
/// granted named contexts to `docker build`, mounts them read-only, and
/// refuses a name the node does not grant before the builder runs.
#[test]
fn builder_passes_granted_named_contexts_and_refuses_ungranted_ones() {
    let root = scratch_root("builder-ctx");
    let (repo, oid) = repo_with_dockerfile(&root, "FROM scratch\nCOPY --from=web marker /marker\n");
    let web = root.join("web-input");
    std::fs::create_dir_all(&web).unwrap();
    std::fs::write(web.join("marker"), "x").unwrap();
    let make = |granted: bool| {
        let mut projects = HashMap::new();
        let mut p = project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]);
        p.image = "dockerfile:ci/Dockerfile".to_string();
        p.image_contexts = vec!["web".to_string()];
        projects.insert("ctl".to_string(), p);
        let h = harness(projects, root.join("repos"), root.join("runs"));
        h.runner
            .answer("docker build", "FLOWD_BUILD_DIGEST=sha256:0123456789abcdef\n");
        let grants = if granted {
            std::collections::BTreeMap::from([("web".to_string(), web.display().to_string())])
        } else {
            Default::default()
        };
        let engine = h
            .engine
            .with_build_context_grants(grants)
            .with_step_runner(Arc::clone(&h.runner) as Arc<dyn AttemptStepRuntime>);
        (h.runner, engine)
    };
    let (runner, engine) = make(true);
    engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .expect("begin with a granted context");
    let command = runner.calls().first().expect("builder ran").0.clone();
    assert!(
        command.contains(&format!("--build-context web={}", web.display())),
        "{command}"
    );
    let sandbox = runner.last_sandbox().expect("builder sandbox");
    assert!(
        sandbox
            .docker_args
            .contains(&format!("{0}:{0}:ro", web.display())),
        "{:?}",
        sandbox.docker_args
    );

    let (runner, engine) = make(false);
    let err = engine
        .begin(&begin_intent("ctl", &oid, vec![]), OperationId::new(), OperationId::new())
        .unwrap_err();
    assert!(err.to_string().contains("does not grant the build context web"), "{err}");
    assert!(runner.calls().is_empty(), "the builder must not run");
    std::fs::remove_dir_all(&root).ok();
}

fn sha256_hex(bytes: &[u8]) -> String {
    forge_flowd_proto_grpc::durable::types::hex_encode(
        &forge_flowd_proto_grpc::durable::types::sha256_digest(bytes),
    )
}

#[test]
fn builder_refuses_when_docker_is_unavailable() {
    let root = scratch_root("builder-no-docker");
    let (repo, oid) = repo_with_dockerfile(&root, "FROM alpine:3\n");
    let mut projects = HashMap::new();
    let mut p = project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]);
    p.image = "dockerfile:ci/Dockerfile".to_string();
    projects.insert("ctl".to_string(), p);
    let durable = Arc::new(
        DurableStore::new_in_memory("installation-1", forge_flowd_proto_grpc::DurableConfig::default())
            .unwrap(),
    );
    let runner = Arc::new(ScriptStepRunner::new());
    let engine = AttemptEngine::new(projects, durable, root.join("repos"), root.join("runs"))
        .with_step_runner(Arc::clone(&runner) as Arc<dyn AttemptStepRuntime>)
        .with_docker_probe(Arc::new(|| false));
    let err = engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .unwrap_err();
    assert!(matches!(err, ProtocolError::ExecutionFailed(_)), "{:?}", err);
    assert!(
        err.to_string().contains("no unconfined builder fallback"),
        "{}",
        err
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn builder_refuses_when_provenance_cannot_be_established() {
    let root = scratch_root("builder-no-provenance");
    let (repo, oid) = repo_with_dockerfile(&root, "FROM alpine:3\n");
    let mut projects = HashMap::new();
    let mut p = project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]);
    p.image = "dockerfile:ci/Dockerfile".to_string();
    projects.insert("ctl".to_string(), p);
    let durable = Arc::new(
        DurableStore::new_in_memory("installation-1", forge_flowd_proto_grpc::DurableConfig::default())
            .unwrap(),
    );
    let runner = Arc::new(ScriptStepRunner::new());
    let engine = AttemptEngine::new(projects, durable, root.join("repos"), root.join("runs"))
        .with_step_runner(Arc::clone(&runner) as Arc<dyn AttemptStepRuntime>)
        .with_docker_probe(Arc::new(|| true));
    // The builder runs but never reports its result digest: provenance
    // cannot be established, so preparation refuses.
    runner.answer("docker build", "built ok\n");
    let err = engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .unwrap_err();
    assert!(matches!(err, ProtocolError::ExecutionFailed(_)), "{:?}", err);
    assert!(
        err.to_string().contains("provenance cannot be established"),
        "{}",
        err
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn builder_refuses_a_recipe_without_a_base_image() {
    let root = scratch_root("builder-no-from");
    let (repo, oid) = repo_with_dockerfile(&root, "RUN echo no-from\n");
    let mut projects = HashMap::new();
    let mut p = project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]);
    p.image = "dockerfile:ci/Dockerfile".to_string();
    projects.insert("ctl".to_string(), p);
    let durable = Arc::new(
        DurableStore::new_in_memory("installation-1", forge_flowd_proto_grpc::DurableConfig::default())
            .unwrap(),
    );
    let runner = Arc::new(ScriptStepRunner::new());
    let engine = AttemptEngine::new(projects, durable, root.join("repos"), root.join("runs"))
        .with_step_runner(Arc::clone(&runner) as Arc<dyn AttemptStepRuntime>)
        .with_docker_probe(Arc::new(|| true));
    let err = engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .unwrap_err();
    assert!(matches!(err, ProtocolError::ExecutionFailed(_)), "{:?}", err);
    assert!(err.to_string().contains("no parseable FROM"), "{}", err);
    std::fs::remove_dir_all(&root).ok();
}

// --- secrets -----------------------------------------------------------------

#[test]
fn manifests_carry_only_secret_references_and_steps_get_values_from_protected_sources() {
    let root = scratch_root("secrets");
    let (repo, oid) = init_repo(&root, "ctl");
    let secret_file = root.join("registry-token");
    std::fs::write(&secret_file, "s3cr3t-value\n").unwrap();
    let mut projects = HashMap::new();
    let mut p = project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "test -n \"$REGISTRY_TOKEN\"")]);
    p.secrets = vec![forge_flowd_protocol::SecretSourceEntry {
        name: "REGISTRY_TOKEN".to_string(),
        file: secret_file.clone(),
    }];
    projects.insert("ctl".to_string(), p);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let outcome = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin");

    // The public manifest carries only the reference — never the value.
    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    let canonical = record.manifest.canonical_json().unwrap();
    assert!(!canonical.contains("s3cr3t-value"), "{}", canonical);
    assert!(canonical.contains("REGISTRY_TOKEN"), "{}", canonical);

    // The step really receives the value from the protected source.
    let submission = h
        .engine
        .submit_step(&SubmitStepIntent {
            execution_id: outcome.execution_id,
            step_id: "a".to_string(),
            session_id: h.session_id.clone(),
            now: 1001,
            operation_id: None,
        })
        .expect("step ran with secret");
    assert_eq!(submission.step_status, AttemptStepStatus::Succeeded);
    let (_, env) = &h.runner.calls()[0];
    assert!(env.iter().any(|(k, v)| k == "REGISTRY_TOKEN" && v == "s3cr3t-value"));
    std::fs::remove_dir_all(&root).ok();
}

// --- crash recovery ----------------------------------------------------------

#[test]
fn reconcile_marks_interrupted_attempts_reconciling_and_holds_their_slot() {
    let root = scratch_root("reconcile");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]),
    );
    let durable = Arc::new(
        DurableStore::new_in_memory("installation-1", forge_flowd_proto_grpc::DurableConfig::default())
            .unwrap(),
    );
    let runner = Arc::new(ScriptStepRunner::new());
    let clock = Arc::new(AtomicU64::new(2000));
    let clock_handle = Arc::clone(&clock);
    let engine_a = AttemptEngine::new(projects.clone(), Arc::clone(&durable), root.join("repos"), root.join("runs"))
        .with_step_runner(Arc::clone(&runner) as Arc<dyn AttemptStepRuntime>)
        .with_clock(Arc::new(move || clock_handle.load(Ordering::SeqCst)));
    let outcome = engine_a
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin");
    drop(engine_a); // "crash"

    // A fresh engine over the same durable store re-reserves the slot and
    // marks the interrupted attempt Reconciling.
    let engine_b = AttemptEngine::new(projects, durable, root.join("repos"), root.join("runs"))
        .with_step_runner(Arc::clone(&runner) as Arc<dyn AttemptStepRuntime>)
        .with_clock(Arc::new(|| 2001));
    let reconciled = engine_b.reconcile().expect("reconcile");
    assert_eq!(reconciled, 1);
    let record = engine_b.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.status, AttemptStatus::Reconciling);

    // The slot is still held: no second attempt for the same project.
    let err = engine_b
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .unwrap_err();
    assert!(matches!(err, ProtocolError::ResourceExhausted(_)), "{:?}", err);
    std::fs::remove_dir_all(&root).ok();
}

// --- runtime supervision & watchdog tests ------------------------------------

#[test]
fn attempt_deadline_exhaustion_terminates_attempt() {
    let root = scratch_root("deadline-exhaustion");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    let mut p = project(
        "ctl",
        repo.to_str().unwrap(),
        vec![manifest_step("a", "true"), manifest_step("b", "true")],
    );
    p.defaults.max_attempt_duration_seconds = 100;
    projects.insert("ctl".to_string(), p);
    let h = harness(projects, root.join("repos"), root.join("runs"));

    let outcome = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin");

    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.absolute_deadline, Some(1100)); // now 1000 + 100

    // Advance clock past the attempt deadline
    h.clock.store(1101, Ordering::SeqCst);

    let err = h
        .engine
        .submit_step(&SubmitStepIntent {
            execution_id: outcome.execution_id,
            step_id: "a".to_string(),
            session_id: h.session_id.clone(),
            now: 1101,
            operation_id: None,
        })
        .unwrap_err();

    assert!(matches!(err, ProtocolError::StalePrecondition(_)));
    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.status, AttemptStatus::Failed);
    assert!(record.failure_reason.as_deref().unwrap().contains("attempt deadline exceeded"));

    // Slot should be released so a new attempt can begin
    let next_begin = h.engine.begin(
        &begin_intent("ctl", &oid, vec![]),
        OperationId::new(),
        OperationId::new(),
    );
    assert!(next_begin.is_ok());

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn output_exhaustion_terminates_and_records_limit_exceeded() {
    let root = scratch_root("output-exhaustion");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project(
            "ctl",
            repo.to_str().unwrap(),
            vec![manifest_step("a", "echo 'This output is definitely longer than twenty bytes'")],
        ),
    );
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    h.engine = h.engine.with_max_output_bytes(20);

    let outcome = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin");

    let err = h
        .engine
        .submit_step(&SubmitStepIntent {
            execution_id: outcome.execution_id,
            step_id: "a".to_string(),
            session_id: h.session_id.clone(),
            now: 1001,
            operation_id: None,
        })
        .unwrap_err();

    assert!(matches!(err, ProtocolError::ExecutionFailed(_)));
    assert!(err.to_string().contains("OUTPUT_LIMIT_EXCEEDED"));

    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.status, AttemptStatus::Failed);
    assert!(record.failure_reason.as_deref().unwrap().contains("OUTPUT_LIMIT_EXCEEDED"));

    // Slot reservation released
    let next_begin = h.engine.begin(
        &begin_intent("ctl", &oid, vec![]),
        OperationId::new(),
        OperationId::new(),
    );
    assert!(next_begin.is_ok());

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn degraded_executor_refuses_admissions_until_reconciled() {
    let root = scratch_root("degraded-executor");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));

    h.engine.set_degraded(true);
    assert!(h.engine.is_degraded());

    let err = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .unwrap_err();
    assert!(matches!(err, ProtocolError::ResourceExhausted(_)));
    assert!(err.to_string().contains("runtime capacity is degraded"));

    h.engine.set_degraded(false);
    let ok = h.engine.begin(
        &begin_intent("ctl", &oid, vec![]),
        OperationId::new(),
        OperationId::new(),
    );
    assert!(ok.is_ok());

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn cancellation_is_idempotent_and_cleans_up() {
    let root = scratch_root("cancel-idempotent");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    projects.insert(
        "ctl".to_string(),
        project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]),
    );
    let h = harness(projects, root.join("repos"), root.join("runs"));

    let outcome = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin");

    let first_cancel = h.engine.cancel_attempt(outcome.execution_id).expect("first cancel");
    assert_eq!(first_cancel, AttemptStatus::Cancelled);

    let second_cancel = h.engine.cancel_attempt(outcome.execution_id).expect("idempotent second cancel");
    assert_eq!(second_cancel, AttemptStatus::Cancelled);

    let record = h.engine.get_attempt(outcome.execution_id).unwrap();
    assert_eq!(record.status, AttemptStatus::Cancelled);

    // Slot is released, can start another
    let next_begin = h.engine.begin(
        &begin_intent("ctl", &oid, vec![]),
        OperationId::new(),
        OperationId::new(),
    );
    assert!(next_begin.is_ok());

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn runtime_limits_are_applied_to_sandbox() {
    let root = scratch_root("runtime-limits");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut projects = HashMap::new();
    let mut p = project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]);
    p.runtime_limits = forge_flowd_protocol::ResourceLimits {
        cpu_millicores: Some(2500),
        memory_bytes: Some(512 * 1024 * 1024),
        disk_bytes: Some(20 * 1024 * 1024 * 1024),
    };
    projects.insert("ctl".to_string(), p);
    let h = harness(projects, root.join("repos"), root.join("runs"));

    let outcome = h
        .engine
        .begin(
            &begin_intent("ctl", &oid, vec![]),
            OperationId::new(),
            OperationId::new(),
        )
        .expect("begin");

    let submission = h
        .engine
        .submit_step(&SubmitStepIntent {
            execution_id: outcome.execution_id,
            step_id: "a".to_string(),
            session_id: h.session_id.clone(),
            now: 1001,
            operation_id: None,
        })
        .expect("submit step");
    assert_eq!(submission.step_status, AttemptStepStatus::Succeeded);

    let sb = h.runner.last_sandbox().expect("sandbox config captured");
    // A project's own limits may only tighten the named execution profile
    // (`ci-small`: 2 CPU, 4 GiB, 10 GiB): 2.5 CPU and 20 GiB do not loosen
    // it, 512 MiB does tighten it.
    assert_eq!(sb.cpus, "2.00");
    assert_eq!(sb.memory, "536870912b");
    assert!(sb.docker_args.iter().any(|arg| arg.starts_with("--storage-opt=size=10737418240b")));

    std::fs::remove_dir_all(&root).ok();
}

// --- config validation -------------------------------------------------------

#[test]
fn validate_registered_projects_refuses_invalid_registry_entries() {
    let mut entry = crate::config::RegisteredProjectYaml {
        project_id: "ctl".to_string(),
        repository: "/srv/git/ctl.git".to_string(),
        protected_destination: "refs/heads/main".to_string(),
        allowed_staging_refs: vec![],
        gate_flow: forge_flowd_protocol::GateFlowPin {
            name: "gate".to_string(),
            path: ".forgectl/gate.yaml".to_string(),
            digest: format!("sha256:{}", "ab".repeat(32)),
        },
        execution_profile: "ci-unprivileged".to_string(),
        image: "ci:1".to_string(),
        builder_image: "docker:27".to_string(),
        builder_platform: "linux/amd64".to_string(),
        image_contexts: Vec::new(),
        secrets: vec![],
        mounts: vec![],
        network_rules: vec![],
        allowed_parameters: vec![],
        defaults: forge_flowd_protocol::ManifestDefaults {
            max_runtime_seconds: 3600,
            lease_seconds: 600,
            max_attempt_duration_seconds: 14400,
        },
        runtime_limits: forge_flowd_protocol::ResourceLimits::default(),
        policy_version: "1".to_string(),
        allow_submodules: false,
        trusted_executors: vec![],
        revoked_keys: vec![],
        receipt_freshness_seconds: None,
        ancestry_rule: None,
        pinned_policy: None,
        application: None,
    };
    let ok = validate_registered_projects(std::slice::from_ref(&entry)).expect("valid entry");
    assert_eq!(ok.len(), 1);

    entry.project_id = "".to_string();
    let err = validate_registered_projects(std::slice::from_ref(&entry)).unwrap_err();
    assert!(err.contains("empty project_id"), "{}", err);
    entry.project_id = "ctl".to_string();

    entry.gate_flow.digest = "sha256:abc".to_string();
    let err = validate_registered_projects(std::slice::from_ref(&entry)).unwrap_err();
    assert!(err.contains("gate_flow.digest"), "{}", err);
    entry.gate_flow.digest = format!("sha256:{}", "ab".repeat(32));

    entry.gate_flow.path = "../outside.yaml".to_string();
    let err = validate_registered_projects(std::slice::from_ref(&entry)).unwrap_err();
    assert!(err.contains("gate_flow.path"), "{}", err);
}

#[test]
fn policy_config_with_projects_parses() {
    let yaml = r#"
projects:
  - project_id: ctl
    repository: /srv/git/ctl.git
    protected_destination: refs/heads/main
    allowed_staging_refs: [refs/heads/staging/merge]
    gate_flow:
      name: gate
      path: .forgectl/gate.yaml
      digest: "sha256:0000000000000000000000000000000000000000000000000000000000000000"
    execution_profile: ci-unprivileged
    image: "dockerfile:ci/Dockerfile"
    builder_image: "ci:test-suite"
    builder_platform: linux/amd64
    secrets:
      - name: REGISTRY_TOKEN
        file: /etc/flowd/secrets/registry-token
    network_rules: [forgectl-egress]
    policy_version: "1"
"#;
    let config: crate::config::PolicyConfig = serde_saphyr::from_str(yaml).unwrap();
    assert_eq!(config.projects.len(), 1);
    assert_eq!(config.projects[0].gate_flow.path, ".forgectl/gate.yaml");
    assert_eq!(config.projects[0].builder_platform, "linux/amd64");
    let registry = validate_registered_projects(&config.projects).expect("valid");
    let p = &registry["ctl"];
    assert_eq!(p.image, "dockerfile:ci/Dockerfile");
    assert_eq!(p.secrets.len(), 1);
    assert_eq!(p.network_rules, vec!["forgectl-egress"]);
}

#[test]
fn attempt_succeeded_signs_and_attaches_execution_receipt() {
    let root = scratch_root("attempt-receipt");
    let (repo_dir, head_oid) = init_repo(&root, "ctl");
    let step = ManifestStep {
        id: "test".to_string(),
        command: "true".to_string(),
        timeout_seconds: Some(60),
    };
    let key = crate::receipt::ReceiptKey::generate("exec-key-1", "flowd-test-node").unwrap();
    let mut project_def = project("ctl", repo_dir.to_str().unwrap(), vec![step]);
    project_def.trusted_executors = vec![forge_flowd_protocol::TrustedExecutor {
        key_id: "exec-key-1".to_string(),
        public_key: key.public_key_hex(),
        allowed_profiles: vec!["ci-unprivileged".to_string()],
    }];

    let mut projects = HashMap::new();
    projects.insert("ctl".to_string(), project_def.clone());

    let durable = Arc::new(
        DurableStore::new_in_memory("installation-1", forge_flowd_proto_grpc::DurableConfig::default())
            .unwrap(),
    );
    let runner = Arc::new(ScriptStepRunner::new());
    let repos_root = root.join("repos");
    let run_root = root.join("runs");
    std::fs::create_dir_all(&repos_root).unwrap();
    std::fs::create_dir_all(&run_root).unwrap();

    let engine = AttemptEngine::new(projects, durable, repos_root, run_root)
        .with_step_runner(Arc::clone(&runner) as Arc<dyn AttemptStepRuntime>)
        .with_docker_probe(Arc::new(|| true))
        .with_clock(Arc::new(|| 1000))
        .with_receipt_key(Arc::new(key));

    let intent = begin_intent("ctl", &head_oid, vec!["true".to_string()]);
    let op_id = OperationId::new();
    let prep_op_id = OperationId::new();
    let begin_outcome = engine.begin(&intent, op_id, prep_op_id).expect("begin");
    assert_eq!(begin_outcome.execution_id, op_id);

    let submit = SubmitStepIntent {
        execution_id: op_id,
        step_id: "test".to_string(),
        session_id: "session-1".to_string(),
        now: 1010,
        operation_id: Some(OperationId::new()),
    };
    let submit_outcome = engine.submit_step(&submit).expect("submit");
    assert_eq!(submit_outcome.attempt_status, AttemptStatus::Succeeded);

    let attempt = engine.get_attempt(op_id).expect("get_attempt");
    assert_eq!(attempt.status, AttemptStatus::Succeeded);

    let receipt = attempt.receipt.expect("receipt must be attached on success");
    assert_eq!(receipt.payload.key_id, "exec-key-1");
    assert_eq!(receipt.payload.issuer, "flowd-test-node");
    assert_eq!(receipt.payload.source_oid, head_oid);
    assert_eq!(receipt.payload.outcome, "succeeded");
    assert_eq!(receipt.payload.attempt_id, op_id);
    assert_eq!(receipt.payload.install_profile, forge_flowd_protocol::InstallProfile::Developer);
    assert!(receipt.payload.cleanup_confirmed);

    let verdict =
        crate::receipt::verify_receipt(&receipt, &project_def, &head_oid, "sha1", None, 1010, &crate::config::TrustConfig::default())
            .expect("signed receipt must pass gate verification");
    assert!(
        !verdict.satisfies_protected,
        "a developer-profile engine issues receipts that verify but do not satisfy protected policy"
    );
}


#[test]
fn test_restart_retains_reservation_and_reaps_expired_leases() {
    let root = scratch_root("restart-reaper");
    let (repo, oid) = init_repo(&root, "repo");
    let p = project("ctl", repo.to_str().unwrap(), vec![manifest_step("build", "true")]);
    let mut projects = HashMap::new();
    projects.insert(p.project_id.clone(), p.clone());
    
    let durable = Arc::new(DurableStore::new_in_memory("installation-1", forge_flowd_proto_grpc::durable::types::DurableConfig::default()).unwrap());
    
    let now = Arc::new(AtomicU64::new(1000));
    let clock = {
        let n = Arc::clone(&now);
        Arc::new(move || n.load(Ordering::SeqCst))
    };
    
    // First daemon starts up, begins execution
    let engine1 = AttemptEngine::new(projects.clone(), Arc::clone(&durable), root.join("repos"), root.join("runs"))
        .with_clock(Arc::clone(&clock) as Arc<dyn Fn() -> u64 + Send + Sync>)
        .with_step_runner(Arc::new(ScriptStepRunner::new()));
    
    let intent = BeginExecutionIntent {
        session_id: "s1".to_string(),
        workspace: None,
        spec: forge_flowd_protocol::ExecutionSpec {
            project_id: p.project_id.clone(),
            source_oid: oid.clone(),
            ..Default::default()
        },
        destination_ref: None,
        staging_ref: None,
        candidate_oid: None,
        idempotency_key: "key-s1".to_string(),
        now: 0,
    };
    
    let eid = forge_flowd_protocol::OperationId::new();
    let prep_id = forge_flowd_protocol::OperationId::new();
    
    let _ = engine1.begin(&intent, eid, prep_id).unwrap();
    
    // Wait... then drop engine1 to simulate crash
    drop(engine1);
    
    // Second daemon starts up. A short reaper interval: the assertion below
    // polls for the reaper's effect rather than sleeping a fixed span, so a
    // slow `cleanup_attempt` (workspace removal on a loaded CI host) cannot
    // turn into a spurious "slot should be freed" failure.
    let engine2 = Arc::new(AttemptEngine::new(projects, Arc::clone(&durable), root.join("repos"), root.join("runs"))
        .with_clock(Arc::clone(&clock) as Arc<dyn Fn() -> u64 + Send + Sync>)
        .with_reaper_interval(std::time::Duration::from_millis(100))
        .with_step_runner(Arc::new(ScriptStepRunner::new())));
        
    engine2.reconcile().unwrap();
    
    // Verify slot is reserved (begin should fail)
    let intent2 = BeginExecutionIntent {
        session_id: "s2".to_string(),
        workspace: None,
        spec: forge_flowd_protocol::ExecutionSpec {
            project_id: p.project_id.clone(),
            source_oid: oid.clone(),
            ..Default::default()
        },
        destination_ref: None,
        staging_ref: None,
        candidate_oid: None,
        idempotency_key: "key-s2".to_string(),
        now: 1000,
    };
    let e2 = engine2.begin(&intent2, forge_flowd_protocol::OperationId::new(), forge_flowd_protocol::OperationId::new());
    assert!(e2.is_err());
    
    // Start reaper
    engine2.start_reaper();
    
    // Fast forward clock past lease_until
    now.store(2000, Ordering::SeqCst);
    
    // Wait for the background reaper to free the slot: poll `begin` until
    // it succeeds, bounded. Each refused `begin` is side-effect free on the
    // reservation table, so retrying it is safe.
    let intent3 = BeginExecutionIntent {
        session_id: "s3".to_string(),
        workspace: None,
        spec: forge_flowd_protocol::ExecutionSpec {
            project_id: p.project_id.clone(),
            source_oid: oid.clone(),
            ..Default::default()
        },
        destination_ref: None,
        staging_ref: None,
        candidate_oid: None,
        idempotency_key: "key-s3".to_string(),
        now: 2000,
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut e3 = engine2.begin(&intent3, forge_flowd_protocol::OperationId::new(), forge_flowd_protocol::OperationId::new());
    while e3.is_err() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
        e3 = engine2.begin(&intent3, forge_flowd_protocol::OperationId::new(), forge_flowd_protocol::OperationId::new());
    }
    assert!(e3.is_ok(), "Slot should be freed after lease expiry: {e3:?}");
}
