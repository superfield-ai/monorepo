// `secret-identity-delivery` tests. Included from `execution.rs`'s test
// module so they share the real harness. Fake secrets in temp dirs only.

use crate::profile_limits::SecretDelivery;
use crate::secret_delivery::{self as sd, Identity};

fn me() -> Identity {
    sd::authority_identity()
}

/// A project with one registered fake secret and a profile for it.
fn secret_project(root: &Path, profile: ExecutionProfile, network: Option<&str>) -> (ExecutionProfiles, HashMap<String, RegisteredProject>, String, PathBuf) {
    let (repo, oid) = init_repo(root, "ctl");
    let secret_file = root.join("tok-source");
    std::fs::write(&secret_file, "fake-s3cret-value\n").unwrap();
    let mut p = project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "echo ok")]);
    p.execution_profile = profile.name.clone();
    p.secrets = vec![forge_flowd_protocol::SecretSourceEntry {
        name: "TOKEN".to_string(),
        file: secret_file.clone(),
    }];
    if let Some(n) = network {
        p.network_rules = vec![n.to_string()];
    }
    let mut projects = HashMap::new();
    projects.insert("ctl".to_string(), p);
    (ExecutionProfiles::from_config(&[profile]).unwrap(), projects, oid, secret_file)
}

fn identity_profile(name: &str, uid: u32, gid: u32) -> ExecutionProfile {
    ExecutionProfile {
        name: name.to_string(),
        uid: Some(uid),
        gid: Some(gid),
        secret_delivery: SecretDelivery::File,
        ..ci_small()
    }
}

fn started(h: &Harness, oid: &str) -> OperationId {
    h.engine
        .begin(&begin_intent("ctl", oid, vec![]), OperationId::new(), OperationId::new())
        .expect("begin")
        .execution_id
}

/// Reads the delivered secret file while the "container" runs, then runs
/// the wrapped runner.
struct PeekRunner {
    inner: Arc<ScriptStepRunner>,
    seen: Mutex<Vec<(u32, String, PathBuf)>>,
}

impl AttemptStepRuntime for PeekRunner {
    fn run(
        &self,
        command: &str,
        workspace: &Path,
        sandbox: &SandboxConfig,
        env: &[(String, String)],
        label: &str,
        max: u64,
    ) -> Result<StepRun, String> {
        if let Some(m) = sandbox.docker_args.iter().find(|a| a.ends_with(":/run/secrets:ro")) {
            let dir = PathBuf::from(m.trim_end_matches(":/run/secrets:ro"));
            let file = dir.join("TOKEN");
            let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions());
            self.seen
                .lock()
                .unwrap()
                .push((mode & 0o777, std::fs::read_to_string(&file).unwrap(), dir));
        }
        self.inner.run(command, workspace, sandbox, env, label, max)
    }
}

#[test]
fn file_delivery_is_read_only_ephemeral_and_removed_after_confirmed_termination() {
    let root = scratch_root("sid-file");
    let id = me();
    let (profiles, projects, oid, _) = secret_project(&root, identity_profile("sid-file", id.uid, id.gid), None);
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    let peek = Arc::new(PeekRunner { inner: Arc::clone(&h.runner), seen: Mutex::new(Vec::new()) });
    h.engine = h
        .engine
        .with_execution_profiles(profiles)
        .with_step_runner(Arc::clone(&peek) as Arc<dyn AttemptStepRuntime>);
    let exec = started(&h, &oid);
    // The step fails and the runtime cannot be confirmed gone.
    h.runner.fail("echo ok");
    h.supervisor.answer(RuntimeProbe::Found);
    submit(&h, exec, "a", 1001).ok();
    let (mode, content, dir) = peek.seen.lock().unwrap().last().cloned().expect("runner saw the mount");
    assert_eq!(mode, 0o400);
    assert_eq!(content, "fake-s3cret-value");
    let (_, env, sandbox) = h.runner.calls.lock().unwrap().last().unwrap().clone();
    assert!(env.iter().all(|(_, v)| !v.contains("fake-s3cret")), "{env:?}");
    assert!(env.iter().any(|(k, v)| k == "TOKEN_FILE" && v == "/run/secrets/TOKEN"));
    assert!(sandbox.docker_args.iter().any(|a| a.ends_with(":/run/secrets:ro")));
    assert!(dir.join("TOKEN").exists(), "removed before termination was confirmed");
    // Once termination is confirmed the attempt settles and the files go.
    h.supervisor.answer(RuntimeProbe::Absent);
    h.engine.reap_once(1003);
    h.engine.cancel_attempt(exec).ok();
    assert!(!dir.exists(), "secret files outlived confirmed termination");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn files_go_at_once_when_the_runtime_is_confirmed_gone_after_the_step() {
    let root = scratch_root("sid-gone");
    let id = me();
    let (profiles, projects, oid, _) = secret_project(&root, identity_profile("sid-gone", id.uid, id.gid), None);
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    h.engine = h.engine.with_execution_profiles(profiles);
    let exec = started(&h, &oid);
    submit(&h, exec, "a", 1001).expect("step ran");
    assert!(!sd::secret_dir(&root.join("runs"), exec).exists());
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn the_profile_picks_the_container_identity() {
    let root = scratch_root("sid-user");
    let id = me();
    let (profiles, projects, oid, _) = secret_project(&root, identity_profile("sid-user", id.uid, id.gid), None);
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    h.engine = h.engine.with_execution_profiles(profiles);
    let exec = started(&h, &oid);
    submit(&h, exec, "a", 1001).expect("step ran");
    let sandbox = h.runner.last_sandbox().unwrap();
    let i = sandbox.docker_args.iter().position(|a| a == "--user").expect("--user");
    assert_eq!(sandbox.docker_args[i + 1], format!("{}:{}", id.uid, id.gid));
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn mismatched_workspace_ownership_fails_before_delivery() {
    let root = scratch_root("sid-owner");
    let id = me();
    // The profile names an identity that does not own the workspace.
    let (profiles, projects, oid, _) =
        secret_project(&root, identity_profile("sid-owner", id.uid + 1, id.gid), None);
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    h.engine = h.engine.with_execution_profiles(profiles);
    let exec = started(&h, &oid);
    let err = submit(&h, exec, "a", 1001).unwrap_err().to_string();
    assert!(err.contains("workspace is owned by"), "{err}");
    assert!(h.runner.calls().is_empty(), "the runner must not have been reached");
    assert!(!sd::secret_dir(&root.join("runs"), exec).exists(), "nothing delivered");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn network_plus_secrets_needs_the_combined_grant() {
    let root = scratch_root("sid-net");
    let id = me();
    let (profiles, projects, oid, _) =
        secret_project(&root, identity_profile("sid-net", id.uid, id.gid), Some("egress"));
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    h.engine = h.engine.with_execution_profiles(profiles);
    let exec = started(&h, &oid);
    let err = submit(&h, exec, "a", 1001).unwrap_err().to_string();
    assert!(err.contains("allow_network_with_secrets"), "{err}");
    assert!(h.runner.calls().is_empty());
    std::fs::remove_dir_all(&root).ok();

    let root = scratch_root("sid-net-ok");
    let mut granted = identity_profile("sid-net-ok", id.uid, id.gid);
    granted.allow_network_with_secrets = true;
    let (profiles, projects, oid, _) = secret_project(&root, granted, Some("egress"));
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    h.engine = h.engine.with_execution_profiles(profiles);
    let exec = started(&h, &oid);
    submit(&h, exec, "a", 1001).expect("granted combination runs");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn legacy_env_delivery_still_works_for_a_default_profile() {
    let root = scratch_root("sid-legacy");
    let (_, projects, oid, _) = secret_project(&root, ExecutionProfile { name: "ci-small".into(), ..ci_small() }, None);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let exec = started(&h, &oid);
    submit(&h, exec, "a", 1001).expect("step ran");
    let calls = h.runner.calls();
    let env = &calls.last().unwrap().1;
    assert!(env.iter().any(|(k, v)| k == "TOKEN" && v == "fake-s3cret-value"), "{env:?}");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_builder_holding_credentials_or_the_socket_is_refused() {
    let s = SandboxConfig {
        docker_args: vec!["-v".into(), "/var/run/docker.sock:/var/run/docker.sock".into()],
        ..SandboxConfig::default()
    };
    assert!(forge_sandbox::identity::builder_credential_violation(&s, &[]).is_some());
}

#[test]
fn caches_are_partitioned_by_project_and_trust_profile() {
    let root = Path::new("/cache");
    let a = sd::partitioned_cache_root(root, "ctl", &sd::trust_partition("ci-small", true));
    let b = sd::partitioned_cache_root(root, "ctl", &sd::trust_partition("ci-small", false));
    let c = sd::partitioned_cache_root(root, "other", &sd::trust_partition("ci-small", true));
    let d = sd::partitioned_cache_root(root, "ctl", &sd::trust_partition("dev", true));
    let e = sd::partitioned_cache_root(root, "ctl", &sd::trust_partition("ci-small", false));
    assert_eq!(b, e);
    let all = [&a, &b, &c, &d];
    for (i, x) in all.iter().enumerate() {
        for y in &all[i + 1..] {
            assert_ne!(x, y);
        }
    }
    // A hostile project name cannot climb out or alias a real one.
    let evil = sd::partitioned_cache_root(root, "../etc", "t");
    assert!(evil.starts_with(root));
    assert!(evil.components().all(|c| !matches!(c, std::path::Component::ParentDir)));
    let dots = sd::partitioned_cache_root(root, "..", "t");
    assert!(dots.components().all(|c| !matches!(c, std::path::Component::ParentDir)), "{dots:?}");
    assert_ne!(sd::partitioned_cache_root(root, "a/b", "t"), sd::partitioned_cache_root(root, "a_b", "t"));
}

#[test]
fn unsafe_secret_names_are_never_written() {
    let dir = scratch_root("sid-names").join("s");
    let err = sd::write_secret_files(&dir, &[("../x".into(), "v".into())], me()).unwrap_err();
    assert!(err.contains("safe file name"), "{err}");
    assert!(!dir.exists());
}
