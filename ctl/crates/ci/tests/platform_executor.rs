// `platform-ci-protected-flowd-dispatch`: the adapter behind Platform's HTTP executor contract, over a real flowd.
//
// The flowd here is real: a `FlowdService` over TLS with a real `AttemptEngine` behind it, a real git repository as
// the registered project, and steps run by a local-process runner (the same stand-in only for the container, as in
// `crates/workflow/src/tests/v2_attempt.rs`). Nothing in a receipt is made by the adapter. The adapter is driven
// through its real HTTP listener, the way Platform's `HttpExecutor` calls it.

forge_core::scratch_home_ctor!();

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use forge_ci::platform_executor::{serve, Adapter};
use forge_flowd::attempt_state::{RuntimeProbe, RuntimeSupervisor};
use forge_flowd::execution::{AttemptEngine, AttemptStepRuntime, StepRun};
use forge_flowd::receipt::ReceiptKey;
use forge_flowd_client::{BeginExecutionOptions, FlowdClient, FlowdClientConfig, GrpcFlowdClient};
use forge_flowd_proto_grpc::{FlowdAdminService, FlowdService, SessionStore};
use forge_flowd_protocol::{
    AttemptRecord, BearerToken, Endpoint, ExecutionSpec, InstallProfile, ManifestDefaults,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const INSTALLATION: &str = "inst-platform-exec";
const PROJECT: &str = "platform-proj";
const POLICY: &str = "ci-policy/1";

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../flowd-client/tests/fixtures")
        .join(name)
}

/// The steps here are local processes, so no container exists to find. Without this the engine asks the host's
/// Docker, and a host with a docker client and no daemon (the CI image) answers "undeterminable", which marks the
/// engine degraded and refuses every begin (`ci-image-platform-executor-needs-no-docker`).
struct NoContainers;

impl RuntimeSupervisor for NoContainers {
    fn probe(&self, _record: &AttemptRecord) -> RuntimeProbe {
        RuntimeProbe::Absent
    }
    fn terminate(&self, _record: &AttemptRecord) -> RuntimeProbe {
        RuntimeProbe::Absent
    }
}

/// Runs `sh -c <command>` in the attempt's workspace, counting runs.
struct LocalRunner {
    runs: Arc<AtomicUsize>,
}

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
        self.runs.fetch_add(1, Ordering::SeqCst);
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

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "platform-executor-{}-{name}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct World {
    root: PathBuf,
    /// The commit flowd can fetch.
    sha: String,
    runs: Arc<AtomicUsize>,
    /// The adapter's loopback address.
    http: String,
    client: Arc<GrpcFlowdClient>,
    key: Arc<ReceiptKey>,
}

/// A flowd of `profile` whose project runs one step `command`, the adapter in front of it, and its listener.
async fn world(
    name: &str,
    profile: InstallProfile,
    command: &str,
    state: Option<PathBuf>,
) -> World {
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
    let root = scratch(name);
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@flowd"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("README.md"), "# p\n").unwrap();
    // The gate's one step lives in a flow file on trunk; the project pins it
    // by path and digest (`flowd-gate-steps-from-pinned-flow-file`).
    let (flow_text, gate_flow) = forge_flowd_protocol::GateFlowPin::render(
        "gate",
        ".forgectl/gate.yaml",
        &[("ci", command)],
    );
    std::fs::create_dir_all(repo.join(".forgectl")).unwrap();
    std::fs::write(repo.join(&gate_flow.path), flow_text).unwrap();
    git(&repo, &["add", "README.md", &gate_flow.path]);
    git(&repo, &["commit", "-m", "initial"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);

    let registered = forge_flowd_protocol::RegisteredProject {
        project_id: PROJECT.to_string(),
        repository: repo.display().to_string(),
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
        defaults: ManifestDefaults {
            max_runtime_seconds: 600,
            lease_seconds: 120,
            max_attempt_duration_seconds: 3600,
        },
        runtime_limits: forge_flowd_protocol::ResourceLimits::default(),
        policy_version: POLICY.to_string(),
        allow_submodules: false,
        trusted_executors: Vec::new(),
        revoked_keys: Vec::new(),
        receipt_freshness_seconds: None,
        ancestry_rule: None,
        pinned_policy: None,
        application: None,
    };
    let mut projects = HashMap::new();
    projects.insert(PROJECT.to_string(), registered);
    let durable = Arc::new(
        forge_flowd_proto_grpc::DurableStore::new_in_memory(
            INSTALLATION,
            forge_flowd_proto_grpc::DurableConfig::default(),
        )
        .unwrap(),
    );
    let key = Arc::new(ReceiptKey::generate("rk-0a1b2c3d4e5f6071", "node-platform").unwrap());
    let runs = Arc::new(AtomicUsize::new(0));
    let engine = Arc::new(
        AttemptEngine::new(projects, durable, root.join("repos"), root.join("runs"))
            .with_step_runner(Arc::new(LocalRunner {
                runs: Arc::clone(&runs),
            }) as Arc<dyn AttemptStepRuntime>)
            // The registered image is not a `dockerfile:` spec, so no builder runs and no docker is needed.
            .with_docker_probe(Arc::new(|| true))
            .with_runtime_supervisor(Arc::new(NoContainers))
            .with_install_profile(profile)
            .with_receipt_key(Arc::clone(&key)),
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
            .expect("tls config")
            .add_service(svc.create_server())
            .add_service(admin.create_server())
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await;
    });

    let client = Arc::new(
        GrpcFlowdClient::connect(&FlowdClientConfig {
            endpoint: Endpoint {
                address: format!("https://127.0.0.1:{port}"),
                installation: INSTALLATION.to_string(),
                trust: "trust-anchor".to_string(),
                session: "session-ref".to_string(),
            },
            ca_cert_pem: Some(std::fs::read(fixture("ca.crt")).unwrap()),
            tls_domain: Some("localhost".to_string()),
            bearer_token: Some(BearerToken::new(admin_token.as_str())),
            request_timeout: Duration::from_secs(120),
            stream_idle_timeout: Duration::from_secs(60),
            tls_config: None,
        })
        .await
        .expect("client"),
    );

    let adapter = Adapter::new(client.clone() as Arc<dyn FlowdClient>, state);
    adapter.resume().unwrap();
    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = format!("127.0.0.1:{}", http_listener.local_addr().unwrap().port());
    tokio::spawn(serve(adapter, http_listener));

    World {
        root,
        sha,
        runs,
        http,
        client,
        key,
    }
}

/// One HTTP/1.1 call to the adapter. Answers the status and the JSON body.
async fn call(http: &str, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
    let mut s = tokio::net::TcpStream::connect(http).await.unwrap();
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {http}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8(raw).unwrap();
    let status: u16 = text.split(' ').nth(1).unwrap().parse().unwrap();
    let doc = text.split("\r\n\r\n").nth(1).unwrap_or("");
    (status, serde_json::from_str(doc).unwrap_or(Value::Null))
}

/// The manifest digest flowd resolves for the project: what Platform pins as `workflow_digest`.
async fn manifest_digest(w: &World) -> String {
    let (exec, _prep, digest, _steps) = w
        .client
        .begin_execution(
            ExecutionSpec {
                project_id: PROJECT.to_string(),
                source_oid: w.sha.clone(),
                ..ExecutionSpec::default()
            },
            format!("probe-{}", uuid_like()),
            BeginExecutionOptions::default(),
        )
        .await
        .expect("probe begin");
    // Free flowd's one slot for the project.
    let _ = w.client.cancel_execution(exec).await;
    for _ in 0..100 {
        if let Ok(s) = w.client.get_execution(exec).await {
            if s.status == "cancelled" {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    digest
}

fn uuid_like() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

fn operation(id: &str, sha: &str, workflow_digest: &str) -> Value {
    json!({
        "operation_id": id, "dispatch_id": "d1", "request_id": "r1", "tenant_id": "t1",
        "project_id": PROJECT, "kind": "ci", "repository": "repo",
        "commit_sha": sha, "snapshot_id": "snap", "manifest_digest": "sha256:aa",
        "tool_version": "tool/1", "policy_version": POLICY,
        "params": { "operation": "run", "workflow_digest": workflow_digest, "sandbox": "docker" }
    })
}

/// Poll until the report is no longer queued, running, or canceling.
async fn settled(http: &str, id: &str) -> Value {
    for _ in 0..600 {
        let (status, doc) = call(http, "GET", &format!("/operations/{id}"), None).await;
        assert_eq!(status, 200, "{doc}");
        if !matches!(
            doc["status"].as_str(),
            Some("queued" | "running" | "canceling")
        ) {
            return doc;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("operation {id} never settled");
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn decode_b64(s: &str) -> Vec<u8> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => 0,
    };
    let b: Vec<u8> = s.bytes().filter(|c| *c != b'=').collect();
    let mut out = Vec::new();
    for c in b.chunks(4) {
        let n = c.iter().fold(0u32, |a, x| (a << 6) | u32::from(val(*x))) << (6 * (4 - c.len()));
        out.push((n >> 16) as u8);
        if c.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if c.len() > 3 {
            out.push(n as u8);
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_protected_flowd_signs_a_receipt_the_adapter_returns_untouched() {
    let w = world("protected", InstallProfile::Protected, "exit 0", None).await;
    let digest = manifest_digest(&w).await;
    let runs_before = w.runs.load(Ordering::SeqCst);

    let op = operation("op-aaaa-0001", &w.sha, &digest);
    let (status, doc) = call(&w.http, "POST", "/operations", Some(&op)).await;
    assert_eq!(
        (status, doc["operation_id"].as_str()),
        (202, Some("op-aaaa-0001"))
    );
    // A retry of the same ID is held already and starts nothing.
    let (status, _) = call(&w.http, "POST", "/operations", Some(&op)).await;
    assert_eq!(status, 409);

    let report = settled(&w.http, "op-aaaa-0001").await;
    assert_eq!(report["status"], "succeeded", "{report}");
    // The report echoes what the operation pinned.
    assert_eq!(report["commit_sha"], w.sha.as_str());
    assert_eq!(report["policy_version"], POLICY);
    assert_eq!(report["tool_version"], "tool/1");
    assert_eq!(report["manifest_digest"], "sha256:aa");
    // Exactly one attempt ran the one step.
    assert_eq!(w.runs.load(Ordering::SeqCst) - runs_before, 1);
    // The receipt is flowd's, bound to the project, commit, workflow and policy, and protected.
    let p = &report["receipt"]["payload"];
    assert_eq!(p["project_id"], PROJECT);
    assert_eq!(p["source_oid"], w.sha.as_str());
    assert_eq!(p["manifest_digest"], digest.as_str());
    assert_eq!(p["policy_version"], POLICY);
    assert_eq!(p["install_profile"], "protected");
    assert_eq!(p["key_id"], w.key.key_id());
    assert_eq!(p["outcome"], "succeeded");
    assert_eq!(p["cleanup_confirmed"], true);
    assert!(report["receipt"]["signature"].as_str().unwrap().len() == 128);
    // Nothing of the attempt is alive.
    assert_eq!(
        report["inventory"],
        json!({ "children": [], "credential_grants": [] })
    );
    // The artifacts carry their own digests, and the receipt artifact is the receipt.
    let artifacts = report["artifacts"].as_array().unwrap();
    for a in artifacts {
        let bytes = decode_b64(a["content_base64"].as_str().unwrap());
        assert_eq!(a["sha256"], sha256_hex(&bytes).as_str());
    }
    let r = artifacts
        .iter()
        .find(|a| a["name"] == "flowd-receipt.json")
        .expect("a receipt artifact");
    let stored: Value =
        serde_json::from_slice(&decode_b64(r["content_base64"].as_str().unwrap())).unwrap();
    assert_eq!(stored, report["receipt"]);
    assert!(artifacts.iter().any(|a| a["name"] == "attempt.json"));
    assert!(report["logs"]
        .as_str()
        .unwrap()
        .contains("== ci == exit Some(0)"));

    let (status, _) = call(&w.http, "GET", "/operations/op-never-held", None).await;
    assert_eq!(status, 404);
    let _ = std::fs::remove_dir_all(&w.root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_or_workflow_flowd_does_not_hold_ends_failed_with_no_receipt() {
    let w = world("replay", InstallProfile::Protected, "exit 0", None).await;
    let digest = manifest_digest(&w).await;

    // Another workflow digest than the manifest flowd resolves: flowd refuses the attempt.
    let other = format!("sha256:{}", "0".repeat(64));
    let op = operation("op-bbbb-0001", &w.sha, &other);
    assert_eq!(call(&w.http, "POST", "/operations", Some(&op)).await.0, 202);
    let report = settled(&w.http, "op-bbbb-0001").await;
    assert_eq!(report["status"], "failed", "{report}");
    assert!(report.get("receipt").is_none(), "{report}");

    // A commit flowd cannot fetch from the registered project.
    let op = operation("op-bbbb-0002", &"1".repeat(40), &digest);
    assert_eq!(call(&w.http, "POST", "/operations", Some(&op)).await.0, 202);
    let report = settled(&w.http, "op-bbbb-0002").await;
    assert_eq!(report["status"], "failed", "{report}");
    assert!(report.get("receipt").is_none(), "{report}");

    // Neither refusal ran a step.
    assert_eq!(w.runs.load(Ordering::SeqCst), 0);
    let _ = std::fs::remove_dir_all(&w.root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_step_is_failed_and_carries_no_receipt() {
    let w = world("failing", InstallProfile::Protected, "exit 3", None).await;
    let digest = manifest_digest(&w).await;
    let op = operation("op-cccc-0001", &w.sha, &digest);
    assert_eq!(call(&w.http, "POST", "/operations", Some(&op)).await.0, 202);
    let report = settled(&w.http, "op-cccc-0001").await;
    assert_eq!(report["status"], "failed", "{report}");
    assert!(report["error"].as_str().unwrap().contains("ci"), "{report}");
    assert!(report.get("receipt").is_none(), "{report}");
    let _ = std::fs::remove_dir_all(&w.root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_stops_the_attempt_and_reports_it_gone() {
    let w = world("cancel", InstallProfile::Protected, "sleep 3", None).await;
    let digest = manifest_digest(&w).await;
    let op = operation("op-dddd-0001", &w.sha, &digest);
    assert_eq!(call(&w.http, "POST", "/operations", Some(&op)).await.0, 202);
    // Wait for the step to be running.
    for _ in 0..100 {
        if w.runs.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (status, _) = call(&w.http, "POST", "/operations/op-dddd-0001/cancel", None).await;
    assert_eq!(status, 202);
    // A repeat is harmless.
    let (status, _) = call(&w.http, "POST", "/operations/op-dddd-0001/cancel", None).await;
    assert_eq!(status, 202);
    let report = settled(&w.http, "op-dddd-0001").await;
    assert_eq!(report["status"], "canceled", "{report}");
    assert!(report.get("receipt").is_none(), "{report}");
    assert_eq!(
        report["inventory"],
        json!({ "children": [], "credential_grants": [] })
    );
    let (status, _) = call(&w.http, "POST", "/operations/op-never-held/cancel", None).await;
    assert_eq!(status, 404);
    let _ = std::fs::remove_dir_all(&w.root);
}

/// The defeat run. A flowd under the developer's own uid signs a developer-profile receipt. The adapter relays it
/// untouched, so Platform's check (`ci_runs::verify`, step 4) is what ends the request `ci_receipt_refused`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_developer_flowd_receipt_is_relayed_as_developer_never_upgraded() {
    let w = world("developer", InstallProfile::Developer, "exit 0", None).await;
    let digest = manifest_digest(&w).await;
    let op = operation("op-eeee-0001", &w.sha, &digest);
    assert_eq!(call(&w.http, "POST", "/operations", Some(&op)).await.0, 202);
    let report = settled(&w.http, "op-eeee-0001").await;
    assert_eq!(report["status"], "succeeded", "{report}");
    assert_eq!(
        report["receipt"]["payload"]["install_profile"], "developer",
        "the adapter must not rewrite the profile"
    );
    let _ = std::fs::remove_dir_all(&w.root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_that_is_not_a_pinned_docker_ci_run_is_refused_and_starts_nothing() {
    let w = world("refused", InstallProfile::Protected, "exit 0", None).await;
    let digest = manifest_digest(&w).await;
    let mut op = operation("op-ffff-0001", &w.sha, &digest);
    op["kind"] = json!("task");
    assert_eq!(call(&w.http, "POST", "/operations", Some(&op)).await.0, 422);
    let mut op = operation("op-ffff-0002", &w.sha, &digest);
    op["params"] = json!({ "operation": "run", "sandbox": "docker" });
    assert_eq!(call(&w.http, "POST", "/operations", Some(&op)).await.0, 422);
    let (status, _) = call(&w.http, "GET", "/operations/op-ffff-0001", None).await;
    assert_eq!(status, 404);
    assert_eq!(w.runs.load(Ordering::SeqCst), 0);
    let _ = std::fs::remove_dir_all(&w.root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restarted_adapter_still_holds_a_finished_operation() {
    let state = scratch("state");
    let w = world(
        "restart",
        InstallProfile::Protected,
        "exit 0",
        Some(state.clone()),
    )
    .await;
    let digest = manifest_digest(&w).await;
    let op = operation("op-aaab-0001", &w.sha, &digest);
    assert_eq!(call(&w.http, "POST", "/operations", Some(&op)).await.0, 202);
    let first = settled(&w.http, "op-aaab-0001").await;
    assert_eq!(first["status"], "succeeded", "{first}");

    // A second adapter over the same state directory answers the same report and holds the ID.
    let again = Adapter::new(
        w.client.clone() as Arc<dyn FlowdClient>,
        Some(state.clone()),
    );
    assert_eq!(again.resume().unwrap(), 0);
    assert_eq!(again.report("op-aaab-0001").unwrap(), first);
    assert_eq!(again.submit(op.to_string().as_bytes()).0, 409);
    let _ = std::fs::remove_dir_all(&w.root);
    let _ = std::fs::remove_dir_all(&state);
}
