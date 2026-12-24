//! A flowd service in this process for the hosted-forge calls: a real git repository, a real `policy.yaml` read by
//! the daemon's own loader, a real durable store on disk, the real attempt engine, and gRPC over TLS. Everything
//! lives in one temp dir. Steps run as local processes, which stands in for the container only.
#![allow(dead_code)]

use forge_flowd::attempt_state::{RuntimeProbe, RuntimeSupervisor};
use forge_flowd::config::load_policy_config;
use forge_flowd::execution::{
    validate_registered_projects, AttemptEngine, AttemptStepRuntime, StepRun,
};
use forge_flowd::receipt::ReceiptKey;
use forge_flowd_client::{
    BeginExecutionOptions, ClientError, FlowdClient, FlowdClientConfig, GrpcFlowdClient,
};
use forge_flowd_proto_grpc::{DurableConfig, DurableStore, FlowdService, SessionStore};
use forge_flowd_protocol::{
    AttemptRecord, BearerToken, Endpoint, ExecutionReceipt, ExecutionSpec, GateFlowPin,
    InstallProfile, RegisteredProject,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const INSTALLATION: &str = "inst-forge-host";
pub const PROJECT: &str = "acme";
/// The session the operator's policy names.
pub const FORGE: &str = "forge-platform";
pub const REGISTER: &str = "workflow.register";
pub const SHA_IMAGE: &str =
    "ci@sha256:1111111111111111111111111111111111111111111111111111111111111111";

struct NoContainers;

impl RuntimeSupervisor for NoContainers {
    fn probe(&self, _record: &AttemptRecord) -> RuntimeProbe {
        RuntimeProbe::Absent
    }
    fn terminate(&self, _record: &AttemptRecord) -> RuntimeProbe {
        RuntimeProbe::Absent
    }
}

struct LocalRunner(Arc<AtomicUsize>);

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
        self.0.fetch_add(1, Ordering::SeqCst);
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
            failed_command: (!out.status.success()).then(|| command.to_string()),
            output_exhausted: false,
        })
    }
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("../flowd-client/tests/fixtures")
            .join(name),
    )
    .unwrap()
}

/// The files of one flowd install and the repository its project names. A flowd started on it again finds its own
/// durable store and key.
pub struct Install {
    pub dir: tempfile::TempDir,
    pub repo: PathBuf,
    /// The operator's gate pin.
    pub gate: GateFlowPin,
    pub key: Arc<ReceiptKey>,
}

pub fn install() -> Install {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".forgectl")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let (text, gate) = GateFlowPin::render(
        "gate",
        ".forgectl/gate.yaml",
        &[("pinned", "test -f README.md")],
    );
    std::fs::write(repo.join(&gate.path), text).unwrap();
    std::fs::write(repo.join("README.md"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "one"]);
    let key = Arc::new(ReceiptKey::generate("rk-0a1b2c3d4e5f6071", INSTALLATION).unwrap());
    Install {
        dir,
        repo,
        gate,
        key,
    }
}

impl Install {
    /// Commit `README.md` with `text` on trunk.
    pub fn commit(&self, text: &str) -> String {
        std::fs::write(self.repo.join("README.md"), text).unwrap();
        git(
            &self.repo,
            &["commit", "-q", "-a", "--allow-empty", "-m", text],
        );
        self.head()
    }

    /// Pin a gate of one step, and commit it.
    pub fn gate_step(&mut self, command: &str) -> String {
        let (text, gate) =
            GateFlowPin::render("gate", ".forgectl/gate.yaml", &[("pinned", command)]);
        std::fs::write(self.repo.join(&gate.path), text).unwrap();
        self.gate = gate;
        self.commit("gate\n")
    }

    pub fn head(&self) -> String {
        git(&self.repo, &["rev-parse", "HEAD"])
    }

    /// The project's `policy.yaml`, with `project` lines inside the project entry and `top` after it.
    pub fn policy(&self, project: &str, top: &str) -> String {
        let image = if project.contains("image:") {
            String::new()
        } else {
            format!("    image: {SHA_IMAGE}\n")
        };
        format!(
            "projects:\n  - project_id: {PROJECT}\n    repository: {repo}\n    protected_destination: refs/heads/main\n    \
             gate_flow: {{name: {name}, path: {path}, digest: \"{digest}\"}}\n{image}    builder_image: docker:27\n    \
             policy_version: ci-policy/1\n    trusted_executors:\n      - key_id: {key}\n        public_key: \"{public}\"\n{project}{top}",
            repo = self.repo.display(),
            name = self.gate.name,
            path = self.gate.path,
            digest = self.gate.digest,
            key = self.key.key_id(),
            public = self.key.public_key_hex(),
        )
    }

    pub fn load(&self, policy: &str) -> Result<forge_flowd::config::PolicyConfig, String> {
        let path = self.dir.path().join("policy.yaml");
        std::fs::write(&path, policy).unwrap();
        load_policy_config(&path)
    }

    /// Start flowd on this install with `policy`.
    pub async fn start(&self, policy: &str, profile: InstallProfile) -> Flowd {
        self.start_with(policy, profile, |engine| engine).await
    }

    pub async fn start_with(
        &self,
        policy: &str,
        profile: InstallProfile,
        adjust: impl FnOnce(AttemptEngine) -> AttemptEngine,
    ) -> Flowd {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let policy = self.load(policy).unwrap();
        let projects = validate_registered_projects(&policy.projects).unwrap();
        let project = projects[PROJECT].clone();
        let durable = Arc::new(
            DurableStore::create_or_open(
                &self.dir.path().join("durable"),
                INSTALLATION,
                DurableConfig::default(),
            )
            .unwrap(),
        );
        let runs = Arc::new(AtomicUsize::new(0));
        let engine = AttemptEngine::new(
            projects,
            Arc::clone(&durable),
            self.dir.path().join("repos"),
            self.dir.path().join("runs"),
        )
        .with_step_runner(Arc::new(LocalRunner(Arc::clone(&runs))))
        .with_docker_probe(Arc::new(|| true))
        .with_runtime_supervisor(Arc::new(NoContainers))
        .with_install_profile(profile)
        .with_policy(&policy)
        .with_receipt_key(Arc::clone(&self.key));
        let engine = adjust(engine);
        let sessions = SessionStore::with_durable(Arc::clone(&durable));
        let operator = format!("operator-{}", uuid());
        let (_, _, admin) = sessions.bootstrap_operator(&operator);
        let service = FlowdService::new_with_session_store(INSTALLATION, sessions.clone())
            .with_execution_backend(Arc::new(engine))
            .with_install_profile(profile);
        let identity =
            tonic::transport::Identity::from_pem(fixture("server.crt"), fixture("server.key"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
                .unwrap()
                .add_service(service.create_server())
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await;
        });
        Flowd {
            port,
            sessions,
            admin,
            project,
            runs,
            server,
            durable_dir: self.dir.path().join("durable"),
        }
    }
}

fn uuid() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!("{}", NEXT.fetch_add(1, Ordering::SeqCst))
}

pub struct Flowd {
    port: u16,
    pub sessions: SessionStore,
    pub admin: BearerToken,
    pub project: RegisteredProject,
    /// How many steps ran.
    pub runs: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
    pub durable_dir: PathBuf,
}

impl Drop for Flowd {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub const RUN: &[&str] = &["run.submit", "operation.read", "operation.cancel"];

impl Flowd {
    /// Enroll a session as the operator, and connect with its credential.
    pub async fn enroll(&self, session: &str, actions: &[&str]) -> Arc<GrpcFlowdClient> {
        let token = self.enroll_token(session, actions, Some(PROJECT));
        self.connect(&token).await
    }

    pub fn enroll_token(
        &self,
        session: &str,
        actions: &[&str],
        project: Option<&str>,
    ) -> BearerToken {
        let actions = actions.iter().map(|a| a.to_string()).collect();
        self.sessions
            .enroll_controller(
                self.admin.as_str(),
                session,
                actions,
                project.map(str::to_string),
                Default::default(),
                true,
                3600,
                7200,
            )
            .unwrap()
            .2
    }

    pub async fn connect(&self, token: &BearerToken) -> Arc<GrpcFlowdClient> {
        Arc::new(
            GrpcFlowdClient::connect(&FlowdClientConfig {
                endpoint: Endpoint {
                    address: format!("https://127.0.0.1:{}", self.port),
                    installation: INSTALLATION.to_string(),
                    trust: "trust-anchor".to_string(),
                    session: "session-ref".to_string(),
                },
                ca_cert_pem: Some(fixture("ca.crt")),
                tls_domain: Some("localhost".to_string()),
                bearer_token: Some(BearerToken::new(token.as_str())),
                request_timeout: Duration::from_secs(120),
                stream_idle_timeout: Duration::from_secs(60),
                tls_config: None,
            })
            .await
            .expect("client"),
        )
    }

    pub fn steps_run(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

pub fn spec(source_oid: &str, workflow_version: &str) -> ExecutionSpec {
    ExecutionSpec {
        project_id: PROJECT.to_string(),
        source_oid: source_oid.to_string(),
        workflow_version: workflow_version.to_string(),
        ..ExecutionSpec::default()
    }
}

/// Run every step of one attempt. Answers its status, the manifest digest it began with, and its receipt.
pub async fn run(
    client: &GrpcFlowdClient,
    spec: ExecutionSpec,
    key: &str,
) -> Result<(String, String, Option<ExecutionReceipt>), ClientError> {
    let (id, _, digest, steps) = client
        .begin_execution(
            spec.clone(),
            key.to_string(),
            BeginExecutionOptions::default(),
        )
        .await?;
    for step in steps {
        let done = client
            .submit_step(spec.clone(), format!("{key}:{step}"), id, step)
            .await?;
        if done.exit_code != Some(0) {
            break;
        }
    }
    let state = client.get_execution(id).await?;
    let receipt = (!state.receipt_json.is_empty())
        .then(|| serde_json::from_str(&state.receipt_json).unwrap());
    Ok((state.status, digest, receipt))
}

pub fn refused<T: std::fmt::Debug>(outcome: Result<T, ClientError>, why: &str) {
    let text = format!("{:?}", outcome.expect_err("this call must be refused"));
    assert!(text.contains(why), "wanted {why:?}, got {text}");
}
