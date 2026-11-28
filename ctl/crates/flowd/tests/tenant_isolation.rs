//! `flowd-tenant-isolation-and-merge-lock-leak`: one flowd serves several
//! consumer repositories, and one consumer never locks or blocks another's
//! work (`docs/technical/lazy-spawn.md`, "Tenant isolation").

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

mod real_flowd_support;

use forge_core::bound::{self, wire};
use forge_core::SandboxConfig;
use forge_flowd_proto_grpc::pb;
use forge_flowd_proto_grpc::pb::flowd_server::Flowd;
use forge_flowd_proto_grpc::{
    FlowdService, OperationId, ProtocolError, SessionStore, MAX_BUILDS_PER_PROJECT,
    MAX_CONCURRENT_BUILDS,
};
use forge_flowd_protocol::{
    AttemptRecord, AttemptStatus, BeginExecutionIntent, BeginExecutionOutcome, CandidateBinding,
    CandidateRequest, ExecutionBackend,
};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Stops the daemon a test lazily spawned: it is no child of this process, so
/// it is found by the unique `--config` path on its command line.
struct DaemonReaper<'a>(&'a Path);

impl Drop for DaemonReaper<'_> {
    fn drop(&mut self) {
        let needle = self.0.display().to_string();
        let Ok(procs) = std::fs::read_dir("/proc") else {
            return;
        };
        for entry in procs.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            let is_flowd = cmdline
                .split(|b| *b == 0)
                .any(|arg| arg == needle.as_bytes());
            if is_flowd && pid != std::process::id() as i32 {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

/// Repo A holds its `superfield-merge.lock`, and a leaked non-CLOEXEC copy of
/// it is open in this process while flowd is lazily spawned. Repo B's gate and
/// run_step are answered within 5 s, and A's lock is free the moment its
/// holder lets go, with flowd still serving B.
#[test]
fn second_repo_merges_while_first_holds_its_lock() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: flowd refuses to start without one"
    );
    use forge_ci::lazy_spawn::{ensure_flowd_reachable_with, SpawnInputs, SpawnOutcome};
    let _lock = real_flowd_support::lock_against_concurrent_reconcile_orphans_tests();
    let install = real_flowd_support::build_scratch_install("tenants");
    let _daemon = DaemonReaper(&install.config_path);

    let repo_a = install.dir.join("repo-a");
    let repo_b = install.dir.join("repo-b");
    let lock_a = repo_a.join(".git/superfield-merge.lock");
    let lock_b = repo_b.join(".git/superfield-merge.lock");
    std::fs::create_dir_all(repo_b.join(".git")).unwrap();
    std::fs::write(&lock_b, b"").unwrap();
    // Repo A's merge: `flock` held, its descriptor inheritable, flowd spawned
    // under it.
    let holder_a = real_flowd_support::hold_lock_inheritable(&lock_a);

    // `resolve_flowd_binary` refuses `target/debug`: spawn a copy.
    let binary = install.dir.join("flowd-copy");
    std::fs::copy(real_flowd_support::flowd_binary(), &binary).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let inputs = SpawnInputs {
        binary: Some(binary),
        profile: None,
        endpoint: None,
        config_path: Ok(install.config_path.clone()),
        poll_timeout: Duration::from_secs(20),
        inherit_fds_defeat_run: false,
    };
    let outcome = ensure_flowd_reachable_with(&install.socket_path, &inputs);
    assert!(matches!(outcome, SpawnOutcome::Spawned), "{outcome:?}");

    // Repo B merges: its own lock is free, and flowd answers its gate and
    // run_step promptly.
    let started = Instant::now();
    assert!(
        real_flowd_support::lock_is_free(&lock_b),
        "repo B's lock is its own"
    );
    match real_flowd_support::send_gate(&install.socket_path, &repo_b, "b1") {
        wire::GateResponse::Done { .. } => {}
        other => panic!("repo B's gate must be answered Done, got {other:?}"),
    }
    let sandbox = SandboxConfig {
        image: "ci:1".to_string(),
        ..Default::default()
    };
    let commands = vec!["true".to_string()];
    // Any answer, including a refusal by policy, is an answer: what is under
    // test is that flowd does not wait on repo A.
    let _ = bound::run_step(
        bound::RunStepArgs {
            step_id: "fetch",
            capabilities: &[],
            secrets: &[],
            sandbox: &sandbox,
            commands: &commands,
            workdir: &repo_b,
            env: &[],
            cache: &[],
            cache_root: None,
            run_id: "tenant-b-run",
            project: "",
            sha: "",
            workflow_hash: "",
            workflow_source: "",
            group: "",
            traceparent: None,
        },
        &install.socket_path,
        "forgectl ci-exec",
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "repo B waited {:?} on repo A's lock",
        started.elapsed()
    );

    // And repo A's lock belongs to repo A's holder alone.
    drop(holder_a);
    assert!(
        real_flowd_support::lock_is_free(&lock_a),
        "repo A's merge lock outlived its holder"
    );
}

struct AdmittingBackend;

impl ExecutionBackend for AdmittingBackend {
    fn begin(
        &self,
        _: &BeginExecutionIntent,
        execution_id: OperationId,
        preparation_operation_id: OperationId,
    ) -> Result<BeginExecutionOutcome, ProtocolError> {
        Ok(BeginExecutionOutcome {
            execution_id,
            preparation_operation_id,
            manifest_digest: "sha256:stub".to_string(),
            required_step_ids: Vec::new(),
            workspace: String::new(),
            gate_eligible: false,
        })
    }
    fn submit_step(
        &self,
        _: &forge_flowd_protocol::SubmitStepIntent,
    ) -> Result<forge_flowd_protocol::StepSubmissionOutcome, ProtocolError> {
        Err(ProtocolError::Unavailable("stub".to_string()))
    }
    fn get_attempt(&self, _: OperationId) -> Result<AttemptRecord, ProtocolError> {
        Err(ProtocolError::Unavailable("stub".to_string()))
    }
    fn cancel_attempt(&self, _: OperationId) -> Result<AttemptStatus, ProtocolError> {
        Ok(AttemptStatus::Cancelled)
    }
    fn verify_candidate(&self, _: &CandidateRequest) -> Result<CandidateBinding, ProtocolError> {
        Err(ProtocolError::Unavailable("stub".to_string()))
    }
}

const TOKEN: &str = "tenant-token";

fn begin(project: &str, key: &str) -> tonic::Request<pb::BeginExecutionRequest> {
    let mut request = tonic::Request::new(pb::BeginExecutionRequest {
        spec: Some(pb::ExecutionSpec {
            project_id: project.to_string(),
            source_oid: "a".repeat(40),
            execution_profile: "ci-unprivileged".to_string(),
            ..Default::default()
        }),
        idempotency_key: key.to_string(),
        ..Default::default()
    });
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
    request
}

/// Repo A holds its whole per-project share of the build slots. Repo B's
/// `begin_execution` is still admitted, and A's own next one is refused by
/// name. No project can take every slot.
#[tokio::test]
async fn one_project_cannot_take_every_build_slot() {
    const { assert!(MAX_BUILDS_PER_PROJECT < MAX_CONCURRENT_BUILDS) };
    let store = SessionStore::new("tenants");
    store.register_simple_session(TOKEN, "s-tenants", vec!["run.submit".to_string()], u64::MAX);
    let svc = FlowdService::new_with_session_store("tenants", store)
        .with_execution_backend(Arc::new(AdmittingBackend));

    let held: Vec<_> = (0..MAX_BUILDS_PER_PROJECT)
        .map(|_| svc.project_builds().try_acquire("repo-a").unwrap())
        .collect();
    assert_eq!(
        svc.project_builds().held_by("repo-a"),
        MAX_BUILDS_PER_PROJECT
    );

    let err = svc
        .begin_execution(begin("repo-a", "a-next"))
        .await
        .expect_err("repo A is past its share");
    assert_eq!(err.code(), tonic::Code::ResourceExhausted);
    assert!(
        err.message().contains("per-project build share"),
        "{}",
        err.message()
    );

    let admitted = svc
        .begin_execution(begin("repo-b", "b-first"))
        .await
        .expect("repo B is admitted while repo A holds its whole share");
    assert!(admitted.into_inner().execution_id.is_some());
    assert_eq!(
        svc.build_semaphore().available_permits(),
        MAX_CONCURRENT_BUILDS,
        "no global build slot is left held"
    );

    drop(held);
    assert_eq!(svc.project_builds().held_by("repo-a"), 0);
    svc.begin_execution(begin("repo-a", "a-again"))
        .await
        .expect("repo A is admitted again once its share is released");
}
