// `forgectl-run-ci-uses-v2-execution-attempts`: `run_ci` on a node that names a
// flowd v2 listener runs the gate as a v2 execution attempt, and the result's
// receipt is the one flowd signed for it. `include!`d into `mod tests`.
//
// The flowd here is real: a `FlowdService` over TLS with a real `AttemptEngine`
// behind it, a real git repository as the registered project, and steps run
// for real by a local runner. Nothing in the receipt is made by this process.

mod v2 {
    use super::*;
    use forge_core::executor_trust::{merge_blockers_at, set_bindings, trust_executor};
    use forge_core::plan::results::{read_step_result, write_step_result, ResultKey, WORKFLOW_NAME};
    use forge_flowd::execution::{AttemptEngine, StepRun, AttemptStepRuntime};
    use forge_flowd::receipt::ReceiptKey;
    use forge_flowd_proto_grpc::{FlowdAdminService, FlowdService, SessionStore};
    use forge_flowd_protocol::{InstallProfile, ManifestDefaults, ManifestStep, TrustedExecutor};
    use std::sync::Arc;

    const INSTALLATION: &str = "inst-v2";

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../flowd-client/tests/fixtures")
            .join(name)
    }

    /// Runs `sh -c <command>` in the attempt's workspace: real processes, no
    /// Docker needed on the flowd side.
    struct LocalRunner;

    impl AttemptStepRuntime for LocalRunner {
        fn run(
            &self,
            command: &str,
            workspace: &Path,
            _sandbox: &forge_core::SandboxConfig,
            env: &[(String, String)],
            _label: &str,
            _max_output_bytes: u64,
        ) -> Result<StepRun, String> {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(command)
                .current_dir(workspace)
                .envs(env.iter().cloned())
                .output()
                .map_err(|e| format!("cannot spawn sh: {e}"))?;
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

    /// A flowd v2 listener on a loopback port. The runtime serving it lives as
    /// long as this value.
    struct Flowd {
        _runtime: tokio::runtime::Runtime,
        port: u16,
        token: String,
        _shutdown: tokio::sync::oneshot::Sender<()>,
        _scratch: PathBuf,
    }

    fn start_flowd(
        repo: &Path,
        project: &str,
        step_command: &str,
        profile: InstallProfile,
        key: Arc<ReceiptKey>,
    ) -> Flowd {
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let scratch = std::env::temp_dir().join(format!(
            "forge-wf-v2-flowd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&scratch).unwrap();
        let registered = forge_flowd_protocol::RegisteredProject {
            project_id: project.to_string(),
            repository: repo.display().to_string(),
            protected_destination: "refs/heads/main".to_string(),
            allowed_staging_refs: vec!["refs/heads/staging/merge".to_string()],
            gate_workflow: forge_flowd_protocol::RegisteredWorkflow {
                name: "gate".to_string(),
                // The gate judges the step named `ci`: a project that
                // registers another id can never satisfy it.
                steps: vec![ManifestStep {
                    id: "ci".to_string(),
                    command: step_command.to_string(),
                    timeout_seconds: None,
                }],
            },
            policy_adoption: None,
            execution_profile: "ci-unprivileged".to_string(),
            image: "ci-image:latest".to_string(),
            builder_image: "docker:27".to_string(),
            builder_platform: "linux/amd64".to_string(),
            secrets: Vec::new(),
            mounts: Vec::new(),
            network_rules: Vec::new(),
            allowed_parameters: Vec::new(),
            defaults: ManifestDefaults {
                max_runtime_seconds: 600,
                lease_seconds: 120,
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
        };
        let mut projects = std::collections::HashMap::new();
        projects.insert(project.to_string(), registered);
        let durable = Arc::new(
            forge_flowd_proto_grpc::DurableStore::new_in_memory(
                INSTALLATION,
                forge_flowd_proto_grpc::DurableConfig::default(),
            )
            .unwrap(),
        );
        let engine = Arc::new(
            AttemptEngine::new(projects, durable, scratch.join("repos"), scratch.join("runs"))
                .with_step_runner(Arc::new(LocalRunner) as Arc<dyn AttemptStepRuntime>)
                .with_install_profile(profile)
                .with_receipt_key(key),
        );
        let sessions = SessionStore::new(INSTALLATION);
        let (_info, _cred, admin_token) = sessions.bootstrap_operator("root-admin");
        let svc = FlowdService::new_with_session_store(INSTALLATION, sessions.clone())
            .with_execution_backend(engine)
            .with_install_profile(profile);
        let admin = FlowdAdminService::new(sessions);
        let identity = tonic::transport::Identity::from_pem(
            std::fs::read_to_string(fixture("server.crt")).unwrap(),
            std::fs::read_to_string(fixture("server.key")).unwrap(),
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (port, shutdown_tx) = runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            tokio::spawn(async move {
                let _ = tonic::transport::Server::builder()
                    .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
                    .expect("tls config")
                    .add_service(svc.create_server())
                    .add_service(admin.create_server())
                    .serve_with_incoming_shutdown(
                        tokio_stream::wrappers::TcpListenerStream::new(listener),
                        async {
                            let _ = rx.await;
                        },
                    )
                    .await;
            });
            (port, tx)
        });
        Flowd {
            _runtime: runtime,
            port,
            token: admin_token.as_str().to_string(),
            _shutdown: shutdown_tx,
            _scratch: scratch,
        }
    }

    fn resolved<T>(value: T) -> forge_core::config::Resolved<T> {
        forge_core::config::Resolved {
            value,
            layer: forge_core::config::Layer::Global,
        }
    }

    /// The node's config: the CI command and image of [`set_ci_command`], the
    /// plan store holding the trust policy, and (when `flowd` is given) the
    /// `flowd.*` keys that name its v2 listener.
    fn configure(db: &mut Database, store: &Path, flowd: Option<&Flowd>) {
        set_ci_command(db, "exit 0");
        let mut config = db.config().clone();
        config.store_path = Some(store.to_path_buf());
        if let Some(flowd) = flowd {
            config.flowd_endpoint = resolved(format!("https://127.0.0.1:{}", flowd.port));
            config.flowd_installation = resolved(INSTALLATION.to_string());
            config.flowd_trust_file = resolved(Some(fixture("ca.crt")));
            config.flowd_tls_domain = resolved(Some("localhost".to_string()));
            config.flowd_token = resolved(Some(flowd.token.clone()));
        }
        db.set_config(config);
    }

    struct World {
        repo: PathBuf,
        store: PathBuf,
        key: Arc<ReceiptKey>,
        project: String,
    }

    /// A repository with `feature/x` one commit ahead, and a plan store whose
    /// trust policy trusts the flowd's receipt key.
    fn world(name: &str) -> World {
        let repo = repo_with_worktree_ahead(name);
        let root = repo.parent().unwrap().to_path_buf();
        let store = root.join("monorepo.plan");
        forge_core::plan::bootstrap(&store).unwrap();
        let key = Arc::new(ReceiptKey::generate("rk-v2", "node-v2").unwrap());
        trust_executor(
            &store,
            "monorepo",
            TrustedExecutor {
                key_id: key.key_id().to_string(),
                public_key: key.public_key_hex(),
                allowed_profiles: Vec::new(),
            },
            &forge_core::node::Signer::default(),
        )
        .unwrap();
        World {
            repo,
            store,
            key,
            project: "monorepo".to_string(),
        }
    }

    fn result_key(db: &Database, sha: &str) -> ResultKey {
        ResultKey {
            sha: sha.to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: db.config().ci_cost_workflow_hash(),
            image: db.effective_ci_image().to_string(),
        }
    }

    fn run(world: &World, flowd: &Flowd) -> (Database, String, String) {
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&world.repo).unwrap();
        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        configure(&mut db, &world.store, Some(flowd));
        let msg = run_ci(&mut db, "x");
        let head = forge_git::git_head_sha("feature/x").unwrap();
        std::env::set_current_dir(&previous).unwrap();
        (db, head, msg.unwrap_or_else(|e| panic!("run_ci refused: {e}")))
    }

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// Criteria 1 and 2: the run is a v2 attempt on a flowd that offers one,
    /// and the recorded receipt is the attempt's own, which the merge gate
    /// accepts for this commit.
    #[test]
    fn run_ci_records_the_receipt_flowd_signed_for_the_attempt() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let w = world("forge-workflow-v2-signed");
        let flowd = start_flowd(
            &w.repo,
            &w.project,
            "exit 0",
            InstallProfile::Protected,
            Arc::clone(&w.key),
        );
        let (db, head, msg) = run(&w, &flowd);
        assert!(msg.contains("ci=PASS"), "{msg}");
        assert!(db.features["x"].ci_checks_green);
        let log = db.features["x"].ci_output.clone().unwrap_or_default();
        assert!(log.contains("flowd v2 attempt"), "not a v2 attempt: {log}");

        let k = result_key(&db, &head);
        let result = read_step_result(&w.store, &k, "ci").expect("result recorded");
        let receipt = result.receipt.expect("the result carries flowd's receipt");
        assert_eq!(receipt.payload.source_oid, head);
        assert_eq!(receipt.payload.install_profile, InstallProfile::Protected);
        assert_eq!(receipt.payload.key_id, w.key.key_id());
        assert_eq!(receipt.payload.project_id, "monorepo");
        assert!(receipt.payload.cleanup_confirmed);
        assert_eq!(
            merge_blockers_at(&w.store, &k, &["ci".to_string()], now()),
            Vec::<&str>::new()
        );
        let _ = std::fs::remove_dir_all(w.repo.parent().unwrap());
    }

    /// Criterion 3, one refusal per replay named by the feature.
    #[test]
    fn a_replayed_receipt_is_refused_against_a_newer_sha_another_digest_or_a_developer_node() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let w = world("forge-workflow-v2-replay");
        let flowd = start_flowd(
            &w.repo,
            &w.project,
            "exit 0",
            InstallProfile::Protected,
            Arc::clone(&w.key),
        );
        let (db, head, _) = run(&w, &flowd);
        let k = result_key(&db, &head);
        let result = read_step_result(&w.store, &k, "ci").expect("result recorded");
        assert!(result.receipt.is_some());
        let steps = ["ci".to_string()];
        assert!(merge_blockers_at(&w.store, &k, &steps, now()).is_empty());

        // Replayed against a newer sha: the same record filed under a commit
        // the attempt never tested.
        let newer = ResultKey {
            sha: "f".repeat(40),
            ..k.clone()
        };
        let mut replay = result.clone();
        replay.sha = newer.sha.clone();
        write_step_result(&w.store, &replay).unwrap();
        assert_eq!(
            merge_blockers_at(&w.store, &newer, &steps, now()),
            vec!["executor-receipt-untrusted"],
            "a receipt for another commit must be refused"
        );

        // Replayed against another workflow digest: the policy pins the
        // manifest digest, and this receipt signs a different one.
        set_bindings(&w.store, "", "sha256:not-this-workflow", 0, &forge_core::node::Signer::default())
            .unwrap();
        assert_eq!(
            merge_blockers_at(&w.store, &k, &steps, now()),
            vec!["executor-receipt-untrusted"],
            "a receipt for another workflow digest must be refused"
        );
        let own = result.receipt.as_ref().unwrap().payload.manifest_digest.clone();
        set_bindings(&w.store, "", &own, 0, &forge_core::node::Signer::default()).unwrap();
        assert!(
            merge_blockers_at(&w.store, &k, &steps, now()).is_empty(),
            "the receipt's own digest, pinned, is accepted"
        );

        // A developer node's receipt, protected gate: a fresh run on a flowd
        // that qualified as developer, same key, same policy.
        let developer = start_flowd(
            &w.repo,
            &w.project,
            "exit 0",
            InstallProfile::Developer,
            Arc::clone(&w.key),
        );
        set_bindings(&w.store, "", "", 0, &forge_core::node::Signer::default()).unwrap();
        let (db2, head2, _) = run(&w, &developer);
        let k2 = result_key(&db2, &head2);
        let r2 = read_step_result(&w.store, &k2, "ci").expect("developer result recorded");
        assert_eq!(
            r2.receipt.as_ref().map(|r| r.payload.install_profile),
            Some(InstallProfile::Developer)
        );
        assert_eq!(
            merge_blockers_at(&w.store, &k2, &steps, now()),
            vec!["executor-receipt-untrusted"],
            "a developer receipt must be refused on a protected gate"
        );
        let _ = std::fs::remove_dir_all(w.repo.parent().unwrap());
    }

    /// A failing step is a red run with no receipt, and the gate stays blocked.
    #[test]
    fn a_failing_v2_attempt_is_red_and_records_no_receipt() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let w = world("forge-workflow-v2-red");
        let flowd = start_flowd(
            &w.repo,
            &w.project,
            "exit 3",
            InstallProfile::Protected,
            Arc::clone(&w.key),
        );
        let (db, head, msg) = run(&w, &flowd);
        assert!(msg.contains("ci=FAIL"), "{msg}");
        assert!(!db.features["x"].ci_checks_green);
        let k = result_key(&db, &head);
        let result = read_step_result(&w.store, &k, "ci").expect("result recorded");
        assert!(result.receipt.is_none());
        assert_eq!(
            merge_blockers_at(&w.store, &k, &["ci".to_string()], now()),
            vec!["executor-receipt-missing"]
        );
        let _ = std::fs::remove_dir_all(w.repo.parent().unwrap());
    }

    /// A node that names a v2 endpoint whose listener is down is not decided
    /// and does not fall back to the v1 socket: the run is interrupted and
    /// records no receipt.
    #[test]
    fn a_configured_but_unreachable_v2_listener_is_interrupted_not_run_over_v1() {
        if skip_without_docker() {
            return;
        }
        let _guard = lock_cwd();
        let w = world("forge-workflow-v2-down");
        let dead = {
            let flowd = start_flowd(
                &w.repo,
                &w.project,
                "exit 0",
                InstallProfile::Protected,
                Arc::clone(&w.key),
            );
            let port = flowd.port;
            let token = flowd.token.clone();
            drop(flowd);
            (port, token)
        };
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(&w.repo).unwrap();
        let mut db = Database::new();
        db.add_feature(feature("x", "feature/x"));
        configure(&mut db, &w.store, None);
        let mut config = db.config().clone();
        config.flowd_endpoint = resolved(format!("https://127.0.0.1:{}", dead.0));
        config.flowd_installation = resolved(INSTALLATION.to_string());
        config.flowd_trust_file = resolved(Some(fixture("ca.crt")));
        config.flowd_tls_domain = resolved(Some("localhost".to_string()));
        config.flowd_token = resolved(Some(dead.1));
        db.set_config(config);
        let msg = run_ci(&mut db, "x").unwrap();
        std::env::set_current_dir(&previous).unwrap();
        assert!(msg.contains("ci=INTERRUPTED"), "{msg}");
        let out = db.features["x"].ci_output.clone().unwrap_or_default();
        assert!(out.contains("unreachable"), "{out}");
        let _ = std::fs::remove_dir_all(w.repo.parent().unwrap());
    }

    /// Only a node with no v2 listener keeps the v1 `run_step` path.
    #[test]
    fn a_node_with_no_v2_endpoint_is_not_a_v2_node() {
        let mut config = forge_core::config::Config::default();
        assert!(!forge_ci::v2_attempt::v2_listener_configured(&config));
        // A node that names only a v1 socket is still a v1 node.
        config.flowd_socket = resolved(PathBuf::from("/nonexistent/flowd.sock"));
        assert!(!forge_ci::v2_attempt::v2_listener_configured(&config));
        config.flowd_endpoint = resolved("https://127.0.0.1:7443".to_string());
        assert!(forge_ci::v2_attempt::v2_listener_configured(&config));
    }
}
