// `secret-identity-delivery-wiring` tests. Included from `execution.rs`'s
// test module so they share the real harness and `secret_identity_tests.rs`'s
// helpers. Fake secrets in temp dirs only.

thread_local! {
    /// What the builder-sandbox hook adds to the real builder sandbox. The
    /// hook runs on the calling thread, so tests never see each other's.
    static BUILDER_TAMPER: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Test-only seam called by `run_confined_builder` right before its guard:
/// no registered input gives the builder sandbox a docker socket, an env
/// flag or a secret mount, so the violation is injected here.
pub(super) fn tamper_builder_sandbox(sandbox: &mut SandboxConfig) {
    BUILDER_TAMPER.with(|t| sandbox.docker_args.extend(t.borrow().iter().cloned()));
}

struct BuilderFx {
    root: PathBuf,
    engine: AttemptEngine,
    runner: Arc<ScriptStepRunner>,
    oid: String,
}

fn builder_fx(name: &str) -> BuilderFx {
    let root = scratch_root(name);
    let (repo, oid) = repo_with_dockerfile(&root, "FROM alpine:3\n");
    let mut p = project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "true")]);
    p.image = "dockerfile:ci/Dockerfile".to_string();
    let mut projects = HashMap::new();
    projects.insert("ctl".to_string(), p);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    h.runner
        .answer("docker build", "FLOWD_BUILD_DIGEST=sha256:0123456789abcdef\n");
    BuilderFx { root, engine: h.engine, runner: h.runner, oid }
}

fn watchdog_files(engine: &AttemptEngine) -> usize {
    std::fs::read_dir(engine.watchdog_manager.watchdogs_dir())
        .map(|d| d.count())
        .unwrap_or(0)
}

#[test]
fn the_builder_guard_refuses_each_credential_the_sandbox_could_carry() {
    let violations: [&[&str]; 3] = [
        &["-v", "/var/run/docker.sock:/var/run/docker.sock"],
        &["-e", "REGISTRY_TOKEN=fake"],
        &["-v", "/tmp/x:/run/secrets:ro"],
    ];
    for args in violations {
        let fx = builder_fx("builder-guard");
        BUILDER_TAMPER.with(|t| *t.borrow_mut() = args.iter().map(|s| s.to_string()).collect());
        let err = fx
            .engine
            .begin(&begin_intent("ctl", &fx.oid, vec![]), OperationId::new(), OperationId::new())
            .unwrap_err()
            .to_string();
        BUILDER_TAMPER.with(|t| t.borrow_mut().clear());
        assert!(err.contains("confined builder refused"), "{args:?}: {err}");
        assert!(fx.runner.calls().is_empty(), "{args:?}: the step runner must never be called");
        assert_eq!(watchdog_files(&fx.engine), 0, "{args:?}: no watchdog may be armed");
        std::fs::remove_dir_all(&fx.root).ok();
    }
}

#[test]
fn a_clean_build_runs_with_an_empty_env_and_no_secret_mount() {
    let fx = builder_fx("builder-clean");
    BUILDER_TAMPER.with(|t| t.borrow_mut().clear());
    fx.engine
        .begin(&begin_intent("ctl", &fx.oid, vec![]), OperationId::new(), OperationId::new())
        .expect("clean build");
    let calls = fx.runner.calls();
    assert_eq!(calls.len(), 1, "only the builder ran");
    assert!(calls[0].1.is_empty(), "builder env must be empty: {:?}", calls[0].1);
    let sandbox = fx.runner.last_sandbox().unwrap();
    assert!(sandbox.env.is_empty());
    assert!(
        sandbox.docker_args.iter().all(|a| !a.contains("/run/secrets") && !a.contains("docker.sock")),
        "{:?}",
        sandbox.docker_args
    );
    std::fs::remove_dir_all(&fx.root).ok();
}

#[test]
fn a_uid_only_profile_with_no_delivery_setting_delivers_a_file_not_an_env_value() {
    let root = scratch_root("sidw-uid-only");
    let id = me();
    // As loaded from YAML: uid set, secret_delivery omitted.
    let profile: ExecutionProfile = serde_saphyr::from_str(&format!(
        "name: sidw-uid\ncpu_cores: 1\nmemory_bytes: 1073741824\npids_max: 64\n\
         workspace_bytes: 1073741824\nattempt_deadline: 600\noutput_retained_bytes: 1048576\n\
         uid: {}\ngid: {}\n",
        id.uid, id.gid
    ))
    .unwrap();
    let (profiles, projects, oid, _) = secret_project(&root, profile, None);
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    h.engine = h.engine.with_execution_profiles(profiles);
    let exec = started(&h, &oid);
    submit(&h, exec, "a", 1001).expect("step ran");
    let (_, env, sandbox) = h.runner.calls.lock().unwrap().last().unwrap().clone();
    assert!(env.iter().any(|(k, v)| k == "TOKEN_FILE" && v == "/run/secrets/TOKEN"), "{env:?}");
    assert!(env.iter().all(|(k, _)| k != "TOKEN"), "{env:?}");
    assert!(sandbox.docker_args.iter().any(|a| a.ends_with(":/run/secrets:ro")));
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn an_explicit_env_profile_with_a_uid_still_delivers_by_environment() {
    let root = scratch_root("sidw-env");
    let id = me();
    let profile = ExecutionProfile {
        name: "sidw-env".to_string(),
        uid: Some(id.uid),
        gid: Some(id.gid),
        secret_delivery: SecretDelivery::Env,
        ..ci_small()
    };
    let (profiles, projects, oid, _) = secret_project(&root, profile, None);
    let mut h = harness(projects, root.join("repos"), root.join("runs"));
    h.engine = h.engine.with_execution_profiles(profiles);
    let exec = started(&h, &oid);
    submit(&h, exec, "a", 1001).expect("step ran");
    let (_, env, sandbox) = h.runner.calls.lock().unwrap().last().unwrap().clone();
    assert!(env.iter().any(|(k, v)| k == "TOKEN" && v == "fake-s3cret-value"), "{env:?}");
    assert!(sandbox.docker_args.iter().all(|a| !a.ends_with(":/run/secrets:ro")));
    std::fs::remove_dir_all(&root).ok();
}

// --- v2 cache partitioning -----------------------------------------------------

fn cache_mounts() -> Vec<forge_flowd_protocol::CacheMount> {
    vec![forge_flowd_protocol::CacheMount {
        name: "cargo".to_string(),
        path: "/root/.cargo".to_string(),
    }]
}

/// Run one step of project `name` and return the `-v` host paths of its
/// cache mount.
fn cache_run(root: &Path, cache_root: &Path, name: &str, secrets: bool) -> Vec<PathBuf> {
    let (repo, oid) = init_repo(root, &format!("{name}-repo-{secrets}"));
    let mut p = project(name, repo.to_str().unwrap(), vec![manifest_step("a", "echo ok")]);
    p.mounts = cache_mounts();
    if secrets {
        let src = root.join(format!("{name}-tok"));
        std::fs::write(&src, "fake-s3cret-value\n").unwrap();
        p.secrets = vec![forge_flowd_protocol::SecretSourceEntry { name: "TOKEN".to_string(), file: src }];
    }
    let mut projects = HashMap::new();
    projects.insert(name.to_string(), p);
    let mut h = harness(projects, root.join("repos"), root.join(format!("runs-{name}-{secrets}")));
    h.engine = h.engine.with_cache_root(cache_root.to_path_buf());
    let exec = h
        .engine
        .begin(&begin_intent(name, &oid, vec![]), OperationId::new(), OperationId::new())
        .expect("begin")
        .execution_id;
    submit(&h, exec, "a", 1001).expect("step ran");
    let sandbox = h.runner.last_sandbox().unwrap();
    sandbox
        .docker_args
        .windows(2)
        .filter(|w| w[0] == "-v" && w[1].ends_with(":/root/.cargo"))
        .map(|w| PathBuf::from(w[1].trim_end_matches(":/root/.cargo")))
        .collect()
}

#[test]
fn v2_cache_mounts_are_partitioned_by_project_and_secret_trust() {
    let root = scratch_root("sidw-cache");
    let cache_root = root.join("cache");
    let with = cache_run(&root, &cache_root, "ctl", true);
    let without = cache_run(&root, &cache_root, "ctl", false);
    let other = cache_run(&root, &cache_root, "other", false);
    assert_eq!((with.len(), without.len(), other.len()), (1, 1, 1), "one mount each");
    assert_ne!(with[0], without[0], "secret-holding and secret-free steps must not share");
    assert_ne!(other[0], without[0], "two projects must not share");
    assert_ne!(other[0], with[0]);
    let sd_dir = |project: &str, secrets: bool| {
        sd::partitioned_cache_root(&cache_root, project, &sd::trust_partition("ci-unprivileged", secrets))
    };
    assert!(with[0].starts_with(sd_dir("ctl", true)), "{:?}", with[0]);
    assert!(without[0].starts_with(sd_dir("ctl", false)), "{:?}", without[0]);
    assert!(other[0].starts_with(sd_dir("other", false)), "{:?}", other[0]);
    assert!(with[0].is_dir() && without[0].is_dir());
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn an_uncreatable_cache_directory_skips_the_mount_and_the_step_still_runs() {
    let root = scratch_root("sidw-cache-bad");
    // A regular file where the cache root should be: no directory can be
    // created beneath it.
    let cache_root = root.join("cache-is-a-file");
    std::fs::write(&cache_root, "not a directory").unwrap();
    let mounts = cache_run(&root, &cache_root, "ctl", false);
    assert!(mounts.is_empty(), "the mount must be skipped: {mounts:?}");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn without_a_cache_root_no_cache_is_mounted() {
    let root = scratch_root("sidw-cache-none");
    let (repo, oid) = init_repo(&root, "ctl");
    let mut p = project("ctl", repo.to_str().unwrap(), vec![manifest_step("a", "echo ok")]);
    p.mounts = cache_mounts();
    let mut projects = HashMap::new();
    projects.insert("ctl".to_string(), p);
    let h = harness(projects, root.join("repos"), root.join("runs"));
    let exec = started(&h, &oid);
    submit(&h, exec, "a", 1001).expect("step ran");
    let sandbox = h.runner.last_sandbox().unwrap();
    assert!(sandbox.docker_args.iter().all(|a| !a.contains("/root/.cargo")));
    std::fs::remove_dir_all(&root).ok();
}

/// `ci-cache-target-sweep`: a cargo target a finished step used is sweepable
/// at once. The step's holder file went with the step, so nothing protects a
/// unit idle for longer than the policy allows.
#[test]
fn a_cargo_target_used_by_a_finished_step_is_sweepable_at_once() {
    let root = scratch_root("sidw-sweep");
    let cache_root = root.join("cache");
    let mounts = cache_run(&root, &cache_root, "ctl", false);
    let target = mounts[0].join("debug");
    std::fs::create_dir_all(target.join(".fingerprint")).unwrap();
    std::fs::create_dir_all(target.join("deps")).unwrap();
    let unit = target.join("deps").join("libold-0123456789abcdef.rlib");
    std::fs::write(&unit, "rlib").unwrap();
    // Last used 30 days ago. Both times move, since a fresh atime counts as use.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 30 * 86_400);
    std::fs::File::options()
        .write(true)
        .open(&unit)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_accessed(old).set_modified(old))
        .unwrap();
    let policy = forge_core::target_sweep::Policy { idle_days: 7, keep_runs: 0 };
    let swept = forge_core::target_sweep::sweep(&cache_root, now, policy);
    assert!(
        swept.iter().any(|s| s.unit == "old-0123456789abcdef"),
        "the target a finished step used must be sweepable at once: {swept:?}"
    );
    assert!(!unit.exists(), "the idle unit must be gone");
    std::fs::remove_dir_all(&root).ok();
}
