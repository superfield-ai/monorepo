// Confined-builder tests, split out of `execution_tests.rs` to keep it under the
// source line limit. Included into `execution.rs`'s test module beside it, so the
// shared helpers (`init_repo`, `harness`, `project`, ...) resolve unchanged.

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
