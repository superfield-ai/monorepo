//! `flowd-workflow-registration-by-call`: an authorized call registers a workflow version, and flowd runs exactly
//! that version. A flowd in this process on temp files, driven over gRPC and TLS.

forge_core::scratch_home_ctor!();

mod forge_host_support;

use forge_flowd::receipt::verify_receipt;
use forge_flowd_client::{BeginExecutionOptions, FlowdClient, GrpcFlowdClient};
use forge_flowd_protocol::{GateFlowPin, InstallProfile, ReceiptVerificationError};
use forge_host_support::*;

const GRANT: &str =
    "workflow_registration:\n  - project_id: acme\n    sessions: [forge-platform]\n";
const FORGE_ACTIONS: &[&str] = &[
    REGISTER,
    "run.submit",
    "operation.read",
    "operation.cancel",
    "session.delegate",
];

fn flow(marker: &str) -> (String, GateFlowPin) {
    GateFlowPin::render(
        "customer-ci",
        ".forge/ci.yaml",
        &[("lint", "test -f README.md"), ("test", marker)],
    )
}

async fn register(
    client: &GrpcFlowdClient,
    marker: &str,
) -> Result<forge_flowd_protocol::forge_host::RegisteredWorkflow, forge_flowd_client::ClientError> {
    let (text, pin) = flow(marker);
    client
        .register_workflow(PROJECT, &pin, text.as_bytes())
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_registered_version_runs_and_its_receipt_carries_the_digest_named_before_the_run() {
    let install = install();
    let first = install.head();
    let second = install.commit("two\n");
    let policy = install.policy("", GRANT);
    let flowd = install.start(&policy, InstallProfile::Protected).await;
    let forge = flowd.enroll(FORGE, FORGE_ACTIONS).await;

    let held = register(&forge, "grep -q two README.md").await.unwrap();
    assert!(held.created);
    assert_eq!(held.registered_by, FORGE);
    assert_eq!(held.step_ids, ["lint", "test"]);
    let version = held.flow.digest;
    assert_eq!(version, flow("grep -q two README.md").1.digest);

    let pin = forge
        .resolve_workflow(PROJECT, &version, &second)
        .await
        .unwrap();
    let other = forge
        .resolve_workflow(PROJECT, &version, &first)
        .await
        .unwrap();
    assert_ne!(pin.manifest_digest, other.manifest_digest);
    assert_ne!(pin.manifest_digest, version);
    assert_eq!(pin.policy_version, "ci-policy/1");
    assert_eq!(flowd.steps_run(), 0, "naming a digest ran something");

    let (status, digest, receipt) = run(&forge, spec(&second, &version), "k2").await.unwrap();
    assert_eq!(
        (status.as_str(), &digest),
        ("succeeded", &pin.manifest_digest)
    );
    let receipt = receipt.unwrap();
    assert_eq!(receipt.payload.manifest_digest, pin.manifest_digest);
    assert_eq!(receipt.payload.source_oid, second);
    let manifest = receipt.manifest.unwrap();
    assert_eq!(manifest.flow_digest, version);
    assert_eq!(manifest.steps[1].command, "grep -q two README.md");
    assert_eq!(flowd.steps_run(), 2);
    let left = std::fs::read_dir(install.dir.path().join("runs/attempts")).unwrap();
    assert_eq!(left.count(), 0, "the run left its workspace behind");
    // The steps are the version's own, so they fail on the commit that lacks the line.
    let (status, digest, receipt) = run(&forge, spec(&first, &version), "k1").await.unwrap();
    assert_eq!((status.as_str(), digest), ("failed", other.manifest_digest));
    assert!(receipt.is_none());

    // A flowd started again on the same store holds the version, and names the same digest.
    drop(forge);
    drop(flowd);
    let flowd = install.start(&policy, InstallProfile::Protected).await;
    let runner = flowd.enroll("runner", RUN).await;
    let again = runner
        .resolve_workflow(PROJECT, &version, &second)
        .await
        .unwrap();
    assert_eq!(again, pin);
}

/// Without the operator's entry, flowd refuses as it does today. The pinned gate is the same with and without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_the_operators_entry_no_call_registers_or_runs_a_version() {
    let install = install();
    let head = install.head();
    let granted = install
        .start(&install.policy("", GRANT), InstallProfile::Protected)
        .await;
    let forge = granted.enroll(FORGE, FORGE_ACTIONS).await;
    let version = register(&forge, "true").await.unwrap().flow.digest;
    let (_, pinned_with, _) = run(&forge, spec(&head, ""), "gate-1").await.unwrap();
    drop(forge);
    drop(granted);

    // The operator takes the entry away. The stored version stops running too.
    let flowd = install
        .start(&install.policy("", ""), InstallProfile::Protected)
        .await;
    let forge = flowd.enroll("forge-platform-2", FORGE_ACTIONS).await;
    let why = "no `workflow_registration` entry";
    refused(register(&forge, "true").await, why);
    refused(register(&forge, "false").await, why);
    refused(forge.resolve_workflow(PROJECT, &version, &head).await, why);
    refused(run(&forge, spec(&head, &version), "k").await, why);
    assert_eq!(flowd.steps_run(), 0);
    let (status, pinned_without, receipt) = run(&forge, spec(&head, ""), "gate-2").await.unwrap();
    assert_eq!(
        (status.as_str(), pinned_without),
        ("succeeded", pinned_with)
    );
    assert_eq!(
        receipt.unwrap().manifest.unwrap().flow_digest,
        install.gate.digest
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_session_the_operator_named_may_register() {
    let install = install();
    let flowd = install
        .start(&install.policy("", GRANT), InstallProfile::Protected)
        .await;
    let forge = flowd.enroll(FORGE, FORGE_ACTIONS).await;

    // The action without the name.
    let agent = flowd.enroll("agent", FORGE_ACTIONS).await;
    refused(register(&agent, "true").await, "does not name it");
    // The name's own child, with every action its parent can pass on.
    let actions = vec![REGISTER.to_string(), "run.submit".to_string()];
    let (child, _, token) = forge
        .create_child_session(actions, None, None, false, 600, None)
        .await
        .unwrap();
    assert_ne!(child.session_id, FORGE);
    let child = flowd.connect(&token).await;
    refused(register(&child, "true").await, "does not name it");
    // An agent cannot hand itself the action, and an ordinary runner has none.
    let runner = flowd
        .enroll(
            "runner",
            &["run.submit", "operation.read", "session.delegate"],
        )
        .await;
    refused(
        register(&runner, "true").await,
        "lacks required action: workflow.register",
    );
    let grab = runner
        .create_child_session(vec![REGISTER.to_string()], None, None, false, 600, None)
        .await;
    refused(grab, "privilege expansion");
    // The operator's own root credential holds no such action either.
    let root = flowd.connect(&flowd.admin).await;
    refused(register(&root, "true").await, "lacks required action");
    // A session of another project, and a call with no credential flowd knows.
    let token = flowd.enroll_token("elsewhere", FORGE_ACTIONS, Some("other"));
    let elsewhere = flowd.connect(&token).await;
    refused(register(&elsewhere, "true").await, "restricted to project");
    let stranger = forge_flowd_protocol::BearerToken::new("not-a-credential");
    let stranger = flowd.connect(&stranger).await;
    refused(register(&stranger, "true").await, "nauthenticated");

    let versions = flowd.durable_dir.join("workflow-versions");
    assert!(!versions.exists(), "a refused call stored a version");
    assert!(register(&forge, "true").await.unwrap().created);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_version_never_changes() {
    let install = install();
    let head = install.head();
    let flowd = install
        .start(&install.policy("", GRANT), InstallProfile::Protected)
        .await;
    let forge = flowd.enroll(FORGE, FORGE_ACTIONS).await;
    let (text, pin) = flow("true");
    let put = |pin: GateFlowPin, text: String| {
        let forge = forge.clone();
        async move {
            forge
                .register_workflow(PROJECT, &pin, text.as_bytes())
                .await
        }
    };
    let held = put(pin.clone(), text.clone()).await.unwrap();
    let before = forge
        .resolve_workflow(PROJECT, &pin.digest, &head)
        .await
        .unwrap();
    let again = put(pin.clone(), text.clone()).await.unwrap();
    assert_eq!(
        (again.created, again.registered_at),
        (false, held.registered_at)
    );

    // Other bytes under the held digest, and the held bytes under another name.
    refused(
        put(pin.clone(), flow("false").0).await,
        "does not name these bytes",
    );
    let renamed = GateFlowPin {
        name: "other".into(),
        ..pin.clone()
    };
    refused(put(renamed, text.clone()).await, "a version never changes");
    // Files flowd could not run.
    for (bad, why) in [
        ("name: x\nsteps: []\n", "no run step"),
        (
            "name: x\nsteps:\n  - id: a\n    prompt: hi\n",
            "only run steps",
        ),
    ] {
        let digest = GateFlowPin::digest_of(bad.as_bytes());
        refused(
            put(
                GateFlowPin {
                    digest,
                    ..pin.clone()
                },
                bad.into(),
            )
            .await,
            why,
        );
    }
    for path in ["../ci.yaml", "/ci.yaml", "a//b", ""] {
        let bad = GateFlowPin {
            path: path.into(),
            ..pin.clone()
        };
        refused(put(bad, text.clone()).await, "not a plain path");
    }
    // Another version stands beside the first.
    let next = register(&forge, "exit 0").await.unwrap().flow.digest;
    assert_ne!(next, pin.digest);
    let after = forge
        .resolve_workflow(PROJECT, &pin.digest, &head)
        .await
        .unwrap();
    assert_eq!(after, before);

    // A stored version whose bytes no longer match its name does not run.
    let project_dir = std::fs::read_dir(flowd.durable_dir.join("workflow-versions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let file = project_dir.join(format!("{}.json", &pin.digest[7..]));
    let stored = std::fs::read_to_string(&file).unwrap();
    std::fs::write(
        &file,
        stored.replace("test -f README.md", "test -f README.mX"),
    )
    .unwrap();
    refused(
        run(&forge, spec(&head, &pin.digest), "k").await,
        "is damaged",
    );
    assert_eq!(flowd.steps_run(), 0);
}

/// An agent's own workflow is never this project's gate, whatever it prints.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_registered_run_never_opens_the_projects_own_gate() {
    let install = install();
    let head = install.head();
    let flowd = install
        .start(&install.policy("", GRANT), InstallProfile::Protected)
        .await;
    let forge = flowd.enroll(FORGE, FORGE_ACTIONS).await;
    let version = register(&forge, "true").await.unwrap().flow.digest;
    let check = |receipt| {
        let now = forge_flowd::config::unix_now();
        let trust = Default::default();
        verify_receipt(&receipt, &flowd.project, &head, "sha1", None, now, &trust)
    };
    let (_, _, gate) = run(&forge, spec(&head, ""), "gate").await.unwrap();
    assert!(check(gate.unwrap()).unwrap().satisfies_protected);
    let (_, _, own) = run(&forge, spec(&head, &version), "own").await.unwrap();
    assert_eq!(
        check(own.unwrap()),
        Err(ReceiptVerificationError::NotGateEligible)
    );

    let candidate = BeginExecutionOptions {
        destination_ref: Some("refs/heads/main".into()),
        staging_ref: Some("refs/heads/staging".into()),
        candidate_oid: Some(head.clone()),
        ..BeginExecutionOptions::default()
    };
    let begun = forge
        .begin_execution(spec(&head, &version), "c".into(), candidate)
        .await;
    refused(begun, "no merge candidate");
}

/// The hosted service's executor runs a version when the operation names one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_platform_adapter_runs_the_version_the_operation_names() {
    use serde_json::json;
    let install = install();
    let head = install.head();
    let flowd = install
        .start(&install.policy("", GRANT), InstallProfile::Protected)
        .await;
    let forge = flowd.enroll(FORGE, FORGE_ACTIONS).await;
    let version = register(&forge, "true").await.unwrap().flow.digest;
    let digest = forge
        .resolve_workflow(PROJECT, &version, &head)
        .await
        .unwrap()
        .manifest_digest;
    let adapter = forge_ci::platform_executor::Adapter::new(forge.clone(), None);
    let submit = |id: &str, params: serde_json::Value| {
        adapter.submit(
            &serde_json::to_vec(&json!({
                "operation_id": id, "project_id": PROJECT, "kind": "ci", "commit_sha": head,
                "manifest_digest": "sha256:aa", "tool_version": "t", "policy_version": "ci-policy/1",
                "params": params,
            }))
            .unwrap(),
        )
    };
    let settle = |id: &'static str| {
        let adapter = adapter.clone();
        async move {
            loop {
                let report = adapter.report(id).unwrap();
                if !matches!(report["status"].as_str(), Some("queued" | "running")) {
                    return report;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    };
    let named =
        json!({"workflow_digest": digest, "workflow_version": version, "sandbox": "docker"});
    assert_eq!(submit("op-1", named).0, 202);
    let report = settle("op-1").await;
    assert_eq!(report["status"], "succeeded", "{report}");
    assert_eq!(
        report["receipt"]["payload"]["manifest_digest"],
        digest.as_str()
    );
    assert_eq!(flowd.steps_run(), 2);
    // The same digest with no version named resolves the pinned gate, so nothing runs.
    let unnamed = json!({"workflow_digest": digest, "sandbox": "docker"});
    assert_eq!(submit("op-2", unnamed).0, 202);
    let report = settle("op-2").await;
    assert_eq!(report["status"], "failed");
    assert!(
        report.to_string().contains("workflow_digest_mismatch"),
        "{report}"
    );
    assert_eq!(flowd.steps_run(), 2);
    let bad = json!({"workflow_digest": digest, "workflow_version": "latest", "sandbox": "docker"});
    let (status, body) = submit("op-3", bad);
    assert_eq!(
        (status, body["error"].as_str()),
        (422, Some("invalid_workflow_version"))
    );
}

#[test]
fn a_malformed_entry_stops_the_policy_from_loading() {
    let install = install();
    assert!(install.load(&install.policy("", GRANT)).is_ok());
    let entry = |body: &str| format!("workflow_registration:\n  - {body}\n");
    let twice = format!("{GRANT}  - project_id: acme\n    sessions: [other]\n");
    let secret = "    secrets:\n      - {name: TOKEN, file: /nonexistent}\n";
    for (project, top, why) in [
        (
            "",
            entry("{project_id: nobody, sessions: [a]}"),
            "no `projects:` entry",
        ),
        (
            "",
            entry("{project_id: acme, sessions: []}"),
            "must name each enrolled session",
        ),
        (
            "",
            entry("{project_id: acme, sessions: [\" \"]}"),
            "must name each enrolled session",
        ),
        (
            "",
            entry("{project_id: acme, sessions: [a], uids: [0]}"),
            "unknown field",
        ),
        ("", twice, "two entries"),
        (secret, GRANT.to_string(), "has secrets"),
        (
            "    image: dockerfile:ci/Dockerfile\n",
            GRANT.to_string(),
            "built per run",
        ),
    ] {
        let err = install.load(&install.policy(project, &top)).unwrap_err();
        assert!(err.contains(why), "wanted {why:?}, got {err}");
    }
}
