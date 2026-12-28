//! A flowd for tests that run in another product (`platform/tests/forge_landing.rs`, `platform/tests/forge_tenants.rs`).
//! It is never installed.
//!
//! Usage: `landing_test_flowd --dir <dir> --policy <policy.yaml> --seed-file <file> --key-id <rk-hex> --profile <protected|developer> [--project <id>]`
//!
//! Real here: the policy loader, the durable store, the attempt engine with its private clone and its worktrees, the
//! sessions, the receipt signer, gRPC over TLS, and the v1 gate socket with its policy check.
//!
//! Two things stand in. A step runs as a local process of this user, with no container around it. The install profile
//! is the one `--profile` names, and no installer checked it. So a `protected` receipt from here shows what the readers
//! of a receipt do with one. It does not show that a protected install exists.
//!
//! It writes into `--dir`: `ca.crt`, `executor.token` (a session that runs attempts), `plan.token` (a session that
//! registers workflows and reads attempts) and the socket `gate.sock`. Then it prints `ready <https address>` on
//! stdout. It ends when its stdin closes, so it never outlives the test that started it.
//!
//! With `--project` both sessions are bound to that project. Without it both are parents that delegate one session for
//! each project, as flowd's `hosted_projects` rule wants.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use forge_flowd::attempt_state::{RuntimeProbe, RuntimeSupervisor};
use forge_flowd::config::load_policy_config;
use forge_flowd::execution::{
    validate_registered_projects, AttemptEngine, AttemptStepRuntime, StepRun,
};
use forge_flowd::receipt::ReceiptKey;
use forge_flowd_proto_grpc::{DurableConfig, DurableStore, FlowdService, SessionStore};
use forge_flowd_protocol::{AttemptRecord, InstallProfile};

const INSTALLATION: &str = "inst-landing-test";
/// The fixture certificate names `localhost`.
const CA: &[u8] = include_bytes!("../../flowd-client/tests/fixtures/ca.crt");
const CERT: &[u8] = include_bytes!("../../flowd-client/tests/fixtures/server.crt");
const KEY: &[u8] = include_bytes!("../../flowd-client/tests/fixtures/server.key");

/// No step here makes a container, so none is ever left to find.
struct NoContainers;

impl RuntimeSupervisor for NoContainers {
    fn probe(&self, _record: &AttemptRecord) -> RuntimeProbe {
        RuntimeProbe::Absent
    }
    fn terminate(&self, _record: &AttemptRecord) -> RuntimeProbe {
        RuntimeProbe::Absent
    }
}

/// `sh -c <command>` in the attempt's own workspace.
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
            failed_command: (!out.status.success()).then(|| command.to_string()),
            output_exhausted: false,
        })
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("landing_test_flowd: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut given = HashMap::new();
    let mut args = std::env::args().skip(1);
    while let Some(name) = args.next() {
        let value = args.next().ok_or(format!("{name} needs a value"))?;
        given.insert(name, value);
    }
    let arg = |name: &str| {
        given
            .get(name)
            .cloned()
            .ok_or(format!("{name} is required"))
    };
    let dir = PathBuf::from(arg("--dir")?);
    let project = given.get("--project").cloned();
    let profile = match arg("--profile")?.as_str() {
        "protected" => InstallProfile::Protected,
        "developer" => InstallProfile::Developer,
        other => {
            return Err(format!(
                "--profile {other} is neither protected nor developer"
            ))
        }
    };
    let key = ReceiptKey::load(
        Path::new(&arg("--seed-file")?),
        arg("--key-id")?,
        INSTALLATION,
    )?;
    let policy = load_policy_config(Path::new(&arg("--policy")?)).map_err(|e| e.to_string())?;
    let failed = |what: &str, e: &dyn std::fmt::Display| format!("{what}: {e}");

    std::thread::spawn(|| {
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        std::process::exit(0);
    });
    gate_socket(&dir)?;

    let durable = Arc::new(
        DurableStore::create_or_open(dir.join("durable"), INSTALLATION, DurableConfig::default())
            .map_err(|e| format!("durable store: {e:?}"))?,
    );
    let engine = AttemptEngine::new(
        validate_registered_projects(&policy.projects).map_err(|e| failed("projects", &e))?,
        Arc::clone(&durable),
        dir.join("repos"),
        dir.join("runs"),
    )
    .with_step_runner(Arc::new(LocalRunner))
    .with_docker_probe(Arc::new(|| true))
    .with_runtime_supervisor(Arc::new(NoContainers))
    .with_install_profile(profile)
    .with_policy(&policy)
    .with_receipt_key(Arc::new(key));

    let sessions = SessionStore::with_durable(durable);
    let (_, _, admin) = sessions.bootstrap_operator("operator");
    let enroll = |session: &str, actions: &[&str]| -> Result<(), String> {
        let (_, _, token) = sessions
            .enroll_controller(
                admin.as_str(),
                session,
                actions
                    .iter()
                    .chain(project.is_none().then_some(&"session.delegate"))
                    .map(|a| a.to_string())
                    .collect(),
                project.clone(),
                Default::default(),
                true,
                3600,
                7200,
            )
            .map_err(|e| format!("enroll {session}: {e:?}"))?;
        std::fs::write(dir.join(format!("{session}.token")), token.as_str())
            .map_err(|e| failed("token", &e))
    };
    enroll(
        "executor",
        &["run.submit", "operation.read", "operation.cancel"],
    )?;
    enroll(
        "plan",
        &["workflow.register", "operation.read", "server.info"],
    )?;
    std::fs::write(dir.join("ca.crt"), CA).map_err(|e| failed("ca.crt", &e))?;

    let service = FlowdService::new_with_session_store(INSTALLATION, sessions)
        .with_execution_backend(Arc::new(engine))
        .with_install_profile(profile);
    let _ = rustls::crypto::ring::default_provider().install_default();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| failed("tokio runtime", &e))?;
    runtime.block_on(async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| failed("bind", &e))?;
        let address = listener.local_addr().map_err(|e| failed("address", &e))?;
        let identity = tonic::transport::Identity::from_pem(CERT, KEY);
        println!("ready https://{address}");
        tonic::transport::Server::builder()
            .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
            .map_err(|e| failed("tls", &e))?
            .add_service(service.create_server())
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .map_err(|e| failed("serve", &e))
    })
}

/// flowd's v1 socket, whose policy grants this uid `merge-feature` and `force-close`: a landing asks it before trunk moves,
/// and so does the close of a ticket whose work is on trunk.
fn gate_socket(dir: &Path) -> Result<(), String> {
    let socket = dir.join("gate.sock");
    let listener = forge_flowd::server::bind(&socket).map_err(|e| format!("gate socket: {e:?}"))?;
    let roots = forge_flowd::server::ServerRoots {
        run_root: dir.join("gate/run"),
        cache_root: dir.join("gate/cache"),
        log_root: dir.join("gate/log"),
        default_proxy: None,
        egress: None,
        profile: Default::default(),
    };
    let gate = forge_flowd::gate::GateContext {
        policy: vec![forge_flowd::policy::PolicyEntry {
            // SAFETY: getuid cannot fail and touches no memory.
            uid: unsafe { libc::getuid() },
            project: "*".to_string(),
            commands: vec!["merge-feature".to_string(), "force-close".to_string()],
            expires_at: None,
            features: vec!["*".to_string()],
        }],
        repos_root: dir.join("gate/repos"),
        ..forge_flowd::gate::GateContext::default()
    };
    std::thread::spawn(move || {
        forge_flowd::server::serve(
            listener,
            &socket,
            Duration::ZERO,
            &roots,
            forge_flowd::server::NodeGrants::default,
            move || gate.clone(),
        )
    });
    Ok(())
}
