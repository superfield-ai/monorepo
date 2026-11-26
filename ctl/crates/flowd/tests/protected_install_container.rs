//! `clean-vm-install-test`: the protected install, proved in a clean
//! container as root — install, custody, qualification, worker isolation,
//! the real bootstrap command, real TLS, enrolment, execution, cancel,
//! restart recovery and the conditional push through the gate.
//!
//! Every test here first asks `protected_install_support::ContainerEnv` for
//! the container: `/.dockerenv`, root, a reachable (inner) dockerd and the
//! built `flowd-watchdog`. Anywhere else each test prints why and returns —
//! `sudo cargo test` on a real host never creates a system user. Inside the
//! project's own CI (root with `nested_containers`) they all run.
//!
//! Out of scope, as the feature's handoff says: the systemd unit and its
//! hardening flags, and push over real ssh (the image has no sshd; the
//! protected destination is a bare repository owned by `flowd`).

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

mod protected_install_support;

use forge_flowd_client::{
    BeginExecutionOptions, ClientError, FlowdAdminClient, FlowdClient, FlowdClientConfig,
    GrpcFlowdAdminClient, GrpcFlowdClient,
};
use forge_flowd_protocol::{
    BearerToken, Endpoint, ExecutionSpec, GateAction, InstallProfile, ProtocolError,
};
use protected_install_support as sup;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use sup::{gid_of, uid_of, Install};

const STEP_BUILD: (&str, &str) = ("build", "echo building");
const STEP_TEST: (&str, &str) = ("test", "sleep 300");

/// The per-request deadline of the scenario's short control-plane calls
/// (server info, enrolment, child sessions). It bounds a wedged daemon,
/// not a speed: TLS handshakes on a loaded 16-cpu host exceeded the old
/// 10-20 s, and nothing in the scenario asserts how fast they answer.
const RPC_BOUND: Duration = Duration::from_secs(120);
/// The `.forgectl.yaml` the seed commits to trunk. `merge-feature` computes
/// its workflow hash from this file at the expected trunk sha
/// (`gate-hash-from-trunk-config`), so the run and the merge both carry the
/// hash this text computes, never a literal the request could choose.
const TRUNK_CONFIG: &str = "forge_protocol_version: 1\nci:\n  command: 'cargo test --workspace'\n";

fn workflow_hash() -> String {
    forge_core::config::ci_cost_workflow_hash_of(Some(TRUNK_CONFIG)).unwrap()
}

fn steps() -> Vec<(String, String)> {
    vec![
        (STEP_BUILD.0.to_string(), STEP_BUILD.1.to_string()),
        (STEP_TEST.0.to_string(), STEP_TEST.1.to_string()),
    ]
}

/// Where the seed commits the gate flow file, and the pin the policy holds
/// for it (`flowd-gate-steps-from-pinned-flow-file`): the steps live only in
/// the file, and the policy names it by path and digest.
const GATE_FLOW_PATH: &str = ".forgectl/gate.yaml";

fn gate_flow() -> (String, forge_flowd_protocol::GateFlowPin) {
    let steps = steps();
    let pairs: Vec<(&str, &str)> = steps
        .iter()
        .map(|(id, command)| (id.as_str(), command.as_str()))
        .collect();
    forge_flowd_protocol::GateFlowPin::render("gate", GATE_FLOW_PATH, &pairs)
}

/// AC5: every §3 path has its owner and mode, flowd starts as the flowd
/// account without systemd and reports the protected qualification line,
/// and the socket it creates is worker-group only.
#[test]
fn the_protected_install_lays_out_section_3_and_flowd_qualifies_protected_without_systemd() {
    let _serial = sup::serial();
    let Some(_env) = sup::ContainerEnv::require("layout") else {
        return;
    };
    let mut install = Install::protected("layout");
    for (rel, owner, group, mode) in sup::SECTION_3_TABLE {
        let (uid, gid, m) = sup::stat(&install.prefix.join(rel));
        assert_eq!(
            (uid, gid, m),
            (uid_of(owner), gid_of(group), *mode),
            "{rel}: expected {owner}:{group} {mode:04o}"
        );
    }
    install.start_watchdog();
    let mut flowd = install.start_flowd_ready();
    let output = flowd.output();
    assert!(
        output.contains("flowd: install profile: protected (8 protected checks passed)"),
        "{output}"
    );
    let (uid, gid, mode) = sup::stat(&install.socket());
    assert_eq!((uid, gid), (uid_of("flowd"), gid_of("flowd-clients")));
    assert_eq!(
        mode & 0o007,
        0,
        "socket mode {mode:04o} is world-accessible"
    );
    let (uid, gid, mode) = sup::stat(&install.prefix.join("etc/flowd/receipt.key"));
    assert_eq!((uid, gid, mode), (uid_of("flowd"), gid_of("flowd"), 0o600));
    flowd.stop();
}

/// AC5: a config that declares protected with one custody rule broken
/// refuses to start naming the check.
#[test]
fn a_protected_declaration_with_the_push_key_at_0644_refuses_to_start_naming_the_check() {
    let _serial = sup::serial();
    let Some(_env) = sup::ContainerEnv::require("push-key-0644") else {
        return;
    };
    let mut install = Install::protected("key644");
    sup::chmod(&install.prefix.join("etc/flowd/push-key"), 0o644);
    let mut flowd = install.start_flowd();
    let status = flowd.wait_exit(Duration::from_secs(60));
    let output = flowd.output();
    assert!(
        !status.success(),
        "flowd started despite the broken custody rule:\n{output}"
    );
    // The §3 self-check names the path and the required mode before the
    // profile qualification would have named `push_key_custody`; either is
    // a refusal by name of the one rule that was broken.
    assert!(output.contains("refusing to start"), "{output}");
    assert!(output.contains("push-key"), "{output}");
    assert!(
        output.contains("push_key_custody")
            || output.contains("has mode 644, looser than the required 600"),
        "{output}"
    );
    assert!(!install.socket().exists());
}

/// AC1–AC3 through the real command: one mint, returned once to a 0600
/// file, verifier-only storage, an audit line without the secret, the
/// certificate fingerprint, refusal of a second mint and of a non-flowd
/// caller, and root-only recovery that kills the old credential.
#[test]
fn bootstrap_mints_once_prints_the_fingerprint_refuses_twice_and_recovers_as_root_only() {
    let _serial = sup::serial();
    let Some(_env) = sup::ContainerEnv::require("bootstrap") else {
        return;
    };
    let mut install = Install::protected("boot");
    let out_file = install.prefix.join("operator.token");
    let first = install.bootstrap(Some(&out_file), false);
    let first_text = sup::text(&first);
    assert!(first.status.success(), "{first_text}");
    let token = std::fs::read_to_string(&out_file)
        .unwrap()
        .trim()
        .to_string();
    assert_eq!(token.len(), 64, "32 random bytes as hex: {token}");
    let (_, _, mode) = sup::stat(&out_file);
    assert_eq!(mode, 0o600);
    assert!(
        !first_text.contains(&token),
        "the secret was printed:\n{first_text}"
    );
    let expected_fp = sup::fingerprint_via_openssl(&install.pki.server_cert);
    assert!(
        first_text.contains(&format!(
            "server certificate fingerprint: sha256:{expected_fp}"
        )),
        "{first_text}"
    );
    // Verifier only, on disk; the audit line names the event and not the secret.
    let mut stored = String::new();
    for entry in walk(&install.durable_root()) {
        stored.push_str(&std::fs::read_to_string(&entry).unwrap_or_default());
    }
    assert!(stored.contains("verifier_sha256"));
    assert!(!stored.contains(&token));
    assert!(
        stored.contains("\"method\":\"session.bootstrap\""),
        "{stored}"
    );
    // The store belongs to flowd afterwards (bootstrap ran as root).
    let (uid, _, _) = sup::stat(&install.durable_root());
    assert_eq!(uid, uid_of("flowd"));

    let second = install.bootstrap(None, false);
    assert!(!second.status.success());
    let second_text = sup::text(&second);
    assert!(
        second_text.contains("an operator credential already exists"),
        "{second_text}"
    );
    assert!(second_text.contains("--recover"), "{second_text}");

    let worker = install.accounts.worker.clone();
    let mut as_worker = sup::as_user(
        &worker,
        &install.worker_home,
        install.installed_flowd().to_str().unwrap(),
    );
    as_worker
        .args(["bootstrap", "operator", "--config"])
        .arg(install.config_path());
    let refused = sup::run(&mut as_worker);
    assert!(!refused.status.success());
    let refused_text = sup::text(&refused);
    assert!(
        refused_text.contains("bootstrap runs only as the flowd account")
            || refused_text.contains("Permission denied"),
        "{refused_text}"
    );

    // Recovery: root only, revokes the old operator, audited, old credential dead.
    let recovered = install.bootstrap(None, true);
    let recovered_text = sup::text(&recovered);
    assert!(recovered.status.success(), "{recovered_text}");
    let new_token = recovered_text.lines().last().unwrap().trim().to_string();
    assert_eq!(new_token.len(), 64, "{recovered_text}");
    assert_ne!(new_token, token);
    assert!(
        recovered_text.contains("recovered: revoked the previous operator"),
        "{recovered_text}"
    );
    let audit = std::fs::read_to_string(find_audit_log(&install.durable_root())).unwrap();
    assert!(audit.contains("\"method\":\"session.revoke\""), "{audit}");
    assert!(audit.contains("\"outcome\":\"emergency\""), "{audit}");
    assert!(!audit.contains(&token) && !audit.contains(&new_token));

    install.start_watchdog();
    let mut flowd = install.start_flowd_ready();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let good = client(
            &install,
            &install.installation,
            &new_token,
            Duration::from_secs(10),
        )
        .await;
        let info = good
            .get_server_info()
            .await
            .expect("the recovered credential serves");
        assert_eq!(info.installation, install.installation);
        assert_eq!(info.profile, InstallProfile::Protected);
        let dead = client(
            &install,
            &install.installation,
            &token,
            Duration::from_secs(10),
        )
        .await;
        let err = dead
            .get_server_info()
            .await
            .expect_err("the lost credential is dead");
        assert!(
            format!("{err:?}").to_lowercase().contains("unauth")
                || format!("{err}").contains("session"),
            "{err:?}"
        );
    });
    flowd.stop();
}

/// AC6: the worker reaches the socket and nothing else; the intruder does
/// not reach the socket directory.
#[test]
fn the_worker_reaches_only_the_socket_and_the_intruder_not_even_that() {
    let _serial = sup::serial();
    let Some(_env) = sup::ContainerEnv::require("isolation") else {
        return;
    };
    let mut install = Install::protected("isol");
    install.bootstrap_token();
    install.start_watchdog();
    let mut flowd = install.start_flowd_ready();
    let worker = install.accounts.worker.clone();
    let intruder = install.accounts.intruder.clone();
    let worker_home = install.worker_home.clone();
    let intruder_home = install.intruder_home.clone();

    // The socket answers the worker (a refusal is an answer: no token).
    let request = run_step_request(&install, "", &worker_home, "probe", "echo probe");
    let reply = sup::unix_request_as(&worker, &worker_home, &install.socket(), &request)
        .expect("the worker must reach the socket");
    assert!(
        reply.contains("missing or invalid session token"),
        "{reply}"
    );

    // Nothing else: key, config, policy, secrets, docker, logs.
    let p = &install.prefix;
    for rel in [
        "etc/flowd/push-key",
        "etc/flowd/config.yaml",
        "etc/flowd/policy.yaml",
        "etc/flowd/receipt.key",
    ] {
        let out = sup::run(sup::as_user(&worker, &worker_home, "cat").arg(p.join(rel)));
        assert!(!out.status.success(), "the worker read {rel}");
        assert!(
            sup::text(&out).contains("Permission denied"),
            "{rel}: {}",
            sup::text(&out)
        );
    }
    let out = sup::run(sup::as_user(&worker, &worker_home, "ls").arg(p.join("etc/flowd/secrets")));
    assert!(
        !out.status.success() && sup::text(&out).contains("Permission denied"),
        "{}",
        sup::text(&out)
    );
    let out = sup::run(sup::as_user(&worker, &worker_home, "docker").args(["info"]));
    assert!(
        !out.status.success(),
        "the worker used docker:\n{}",
        sup::text(&out)
    );
    let out = sup::run(
        sup::as_user(&worker, &worker_home, "sh")
            .args(["-c"])
            .arg(format!(
                "echo tamper >> {}",
                p.join("var/log/flowd/runs.jsonl").display()
            )),
    );
    assert!(
        !out.status.success() && sup::text(&out).contains("Permission denied"),
        "{}",
        sup::text(&out)
    );
    let out = sup::run(sup::as_user(&worker, &worker_home, "ls").arg(p.join("var/log/flowd")));
    assert!(
        !out.status.success(),
        "the worker listed the logs:\n{}",
        sup::text(&out)
    );

    // The intruder: outside flowd-clients, the socket directory is closed.
    let out = sup::run(sup::as_user(&intruder, &intruder_home, "ls").arg(p.join("run/flowd")));
    assert!(
        !out.status.success() && sup::text(&out).contains("Permission denied"),
        "{}",
        sup::text(&out)
    );
    let err = sup::unix_request_as(&intruder, &intruder_home, &install.socket(), &request)
        .expect_err("the intruder must not reach the socket");
    assert!(
        err.contains("Permission denied") || err.contains("PermissionError"),
        "{err}"
    );
    flowd.stop();
}

/// AC7 over real TLS with the real bootstrap command: trust, identity,
/// enrolment, the administrative route closed to workers, a step run with
/// a protected ledger line, cancel with the container gone, and a restart
/// that recovers the same attempt for the same idempotency key.
// The serial guard is meant to span the whole scenario, awaits included:
// one install, one set of daemons and one set of accounts at a time.
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tls_trust_enrolment_execution_cancel_and_restart_recover_over_the_real_endpoint() {
    let _serial = sup::serial();
    let Some(_env) = sup::ContainerEnv::require("tls-execution") else {
        return;
    };
    let mut install = Install::protected("exec");
    let repos = Repos::create(&install);
    install.write_policy(&[sup::ProjectSpec {
        project_id: "ctl".into(),
        repository: repos.bare.clone(),
        gate_flow: gate_flow().1,
        trusted_executor: None,
    }]);
    let operator = install.bootstrap_token();
    install.start_watchdog();
    let mut flowd = install.start_flowd_ready();
    let installation = install.installation.clone();

    // A client trusting the CA connects; the server names the installation.
    let op_client = client(&install, &installation, &operator, RPC_BOUND).await;
    let info = op_client.get_server_info().await.expect("server info");
    assert_eq!(info.installation, installation);
    assert_eq!(info.profile, InstallProfile::Protected);

    // The wrong CA is refused before any method answers.
    let impostor = sup::Pki::generate(&install.prefix.join("impostor"), "impostor-ca");
    let wrong_ca = GrpcFlowdClient::connect(&config(
        &install.endpoint(),
        &installation,
        std::fs::read(&impostor.ca_cert).unwrap(),
        &operator,
        RPC_BOUND,
    ))
    .await;
    let refused = match wrong_ca {
        Err(e) => format!("{e:?}"),
        Ok(c) => format!(
            "{:?}",
            c.get_server_info()
                .await
                .expect_err("an untrusted certificate must not serve")
        ),
    };
    assert!(!refused.is_empty());

    // The wrong installation identity is refused by name.
    let wrong_id = client(&install, "some-other-installation", &operator, RPC_BOUND).await;
    match wrong_id.get_server_info().await {
        Err(ClientError::Protocol(ProtocolError::WrongIdentity { expected, got })) => {
            assert_eq!(expected, "some-other-installation");
            assert_eq!(got, installation);
        }
        other => panic!("expected WrongIdentity, got {other:?}"),
    }

    // The operator enrols a controller; a worker session descends from it.
    let admin = GrpcFlowdAdminClient::connect(&config(
        &install.endpoint(),
        &installation,
        install.ca_pem(),
        &operator,
        RPC_BOUND,
    ))
    .await
    .expect("admin client");
    let (controller_info, _, controller_token) = admin
        .enroll_controller(
            "controller-1".into(),
            vec![
                "server.info".into(),
                "run.submit".into(),
                "operation.read".into(),
                "operation.cancel".into(),
                "session.delegate".into(),
                "gate.perform".into(),
            ],
            None,
            None,
            true,
            3600,
            7200,
        )
        .await
        .expect("enrol controller");
    assert_eq!(controller_info.session_id, "controller-1");
    let controller = client(
        &install,
        &installation,
        controller_token.as_str(),
        RPC_BOUND,
    )
    .await;
    let (_, _, worker_token) = controller
        .create_child_session(
            vec![
                "server.info".into(),
                "run.submit".into(),
                "operation.read".into(),
                "operation.cancel".into(),
            ],
            Some("ctl".into()),
            None,
            false,
            3600,
            None,
        )
        .await
        .expect("worker session");

    // A plain worker session is refused the administrative route.
    let worker_admin = GrpcFlowdAdminClient::connect(&config(
        &install.endpoint(),
        &installation,
        install.ca_pem(),
        worker_token.as_str(),
        RPC_BOUND,
    ))
    .await
    .expect("admin channel");
    let err = worker_admin
        .enroll_controller(
            "rogue".into(),
            vec!["run.submit".into()],
            None,
            None,
            false,
            60,
            60,
        )
        .await
        .expect_err("a worker must not enrol controllers");
    assert!(
        matches!(err, ClientError::Protocol(ProtocolError::PolicyDenied(_)))
            || format!("{err}").contains("permission"),
        "{err:?}"
    );

    // The worker runs a step over the socket: the ledger line says protected.
    let worker_home = install.worker_home.clone();
    let request = run_step_request(
        &install,
        worker_token.as_str(),
        &repos.worker_repo,
        &repos.head_a,
        "echo hello from the worker",
    );
    let reply = sup::unix_request_as(
        &install.accounts.worker,
        &worker_home,
        &install.socket(),
        &request,
    )
    .expect("the worker reaches the socket");
    let reply_json: serde_json::Value =
        serde_json::from_str(&reply).unwrap_or_else(|e| panic!("{e}: {reply}"));
    assert_eq!(reply_json["kind"], "ran", "{reply}");
    assert_eq!(reply_json["exit_code"], 0, "{reply}");
    assert!(
        reply_json["stdout"]
            .as_str()
            .unwrap_or_default()
            .contains("hello from the worker"),
        "{reply}"
    );
    let ledger = sup::jsonl(&install.log_root().join("runs.jsonl"));
    let line = ledger
        .iter()
        .rev()
        .find(|l| l["sha"] == repos.head_a.as_str())
        .unwrap_or_else(|| panic!("no ledger line for {}: {ledger:?}", repos.head_a));
    assert_eq!(line["project"], "ctl");
    assert_eq!(line["profile"], "protected", "{line}");
    assert_eq!(line["exit_code"], 0);
    assert_eq!(line["uid"], uid_of(&install.accounts.worker));

    // A worker session begins an attempt and runs its first step for real.
    let worker = client(
        &install,
        &installation,
        worker_token.as_str(),
        Duration::from_secs(600),
    )
    .await;
    let spec = ExecutionSpec {
        project_id: "ctl".into(),
        source_oid: repos.head_a.clone(),
        ..ExecutionSpec::default()
    };
    let (exec_a, _, _, required) = worker
        .begin_execution(
            spec.clone(),
            "begin-a".into(),
            BeginExecutionOptions::default(),
        )
        .await
        .expect("begin a");
    assert_eq!(required, vec!["build", "test"]);
    let built = worker
        .submit_step(spec.clone(), "step-a-build".into(), exec_a, "build".into())
        .await
        .expect("build step");
    assert_eq!(built.exit_code, Some(0), "{built:?}");
    assert!(!built.attempt_terminal);

    // The second step sleeps; cancel it while its container runs.
    let label = format!("flowd.execution={exec_a}");
    let sleeper = {
        let worker = worker.clone();
        let spec = spec.clone();
        tokio::spawn(async move {
            worker
                .submit_step(spec, "step-a-test".into(), exec_a, "test".into())
                .await
        })
    };
    let label_for_wait = label.clone();
    tokio::task::spawn_blocking(move || {
        sup::wait_until("the step container", Duration::from_secs(120), || {
            !sup::containers_with_label(&label_for_wait).is_empty()
        })
    })
    .await
    .unwrap();
    let cancel = worker.cancel_execution(exec_a).await.expect("cancel");
    assert_ne!(
        cancel.result,
        forge_flowd_protocol::CancellationResult::NotFound
    );
    // Event awaited: the sleeping step's `submit_step` returning once the
    // cancel stopped its container. Returning before the step's own
    // `sleep 300` ends is the property, so the bound stays below 300 s; at
    // 240 s it is generous for a loaded 16-cpu host stopping one container.
    let _ = tokio::time::timeout(Duration::from_secs(240), sleeper)
        .await
        .expect("timed out after 240s waiting for the sleeping step to return after cancel");
    let label_for_wait = label.clone();
    tokio::task::spawn_blocking(move || {
        sup::wait_until(
            "the cancelled step container to be gone",
            Duration::from_secs(240),
            || sup::containers_with_label(&label_for_wait).is_empty(),
        )
    })
    .await
    .unwrap();
    let state = worker
        .get_execution(exec_a)
        .await
        .expect("state after cancel");
    assert_eq!(state.status, "cancelled", "{state:?}");

    // Restart mid-attempt: the same idempotency key returns the same attempt
    // from durable state and nothing runs twice.
    let (exec_b, prep_b, digest_b, _) = worker
        .begin_execution(
            spec.clone(),
            "begin-b".into(),
            BeginExecutionOptions::default(),
        )
        .await
        .expect("begin b");
    assert_ne!(exec_b, exec_a);
    flowd.kill();
    let mut flowd = install.start_flowd_ready();
    assert!(flowd
        .output()
        .contains("install profile: protected (8 protected checks passed)"));
    let worker = client(
        &install,
        &installation,
        worker_token.as_str(),
        Duration::from_secs(600),
    )
    .await;
    let (exec_b_again, prep_again, digest_again, _) = worker
        .begin_execution(
            spec.clone(),
            "begin-b".into(),
            BeginExecutionOptions::default(),
        )
        .await
        .expect("begin b again after the restart");
    assert_eq!(
        exec_b_again, exec_b,
        "a restart must hand back the same attempt"
    );
    assert_eq!(prep_again, prep_b);
    assert_eq!(digest_again, digest_b);
    let state = worker
        .get_execution(exec_b)
        .await
        .expect("state after restart");
    assert!(
        state
            .steps
            .iter()
            .all(|s| s.status != forge_flowd_protocol::OperationStatus::Succeeded),
        "no step may have run yet: {state:?}"
    );
    let built = worker
        .submit_step(spec.clone(), "step-b-build".into(), exec_b, "build".into())
        .await
        .expect("build after restart");
    assert_eq!(built.exit_code, Some(0));
    let state = worker.get_execution(exec_b).await.expect("state");
    let succeeded = state
        .steps
        .iter()
        .filter(|s| s.status == forge_flowd_protocol::OperationStatus::Succeeded)
        .count();
    assert_eq!(succeeded, 1, "the build step ran exactly once: {state:?}");
    let _ = worker.cancel_execution(exec_b).await;
    flowd.stop();
}

/// AC8: a conditional push to a flowd-owned bare repository lands through
/// the protected gate with a receipt stamped protected; a developer receipt
/// is refused; the worker cannot push directly; a trunk that moved between
/// test and push forces a retest and pushes nothing.
// The serial guard is meant to span the whole scenario, awaits included:
// one install, one set of daemons and one set of accounts at a time.
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conditional_push_lands_through_the_protected_gate_and_refuses_developer_evidence_and_a_moved_trunk(
) {
    let _serial = sup::serial();
    let Some(_env) = sup::ContainerEnv::require("gate-push") else {
        return;
    };
    let mut install = Install::protected("gate");
    let repos = Repos::create(&install);
    let peer_key = Arc::new(
        forge_flowd::receipt::ReceiptKey::generate("peer-executor-key", "peer-installation")
            .unwrap(),
    );
    install.write_policy(&[sup::ProjectSpec {
        project_id: "ctl".into(),
        repository: repos.bare.clone(),
        gate_flow: gate_flow().1,
        trusted_executor: Some((peer_key.key_id().to_string(), peer_key.public_key_hex())),
    }]);
    let operator = install.bootstrap_token();
    install.start_watchdog();
    let mut flowd = install.start_flowd_ready();
    let installation = install.installation.clone();
    let op_client = client(&install, &installation, &operator, Duration::from_secs(120)).await;
    let (_, _, worker_token) = op_client
        .create_child_session(
            vec!["run.submit".into(), "operation.read".into()],
            Some("ctl".into()),
            None,
            false,
            3600,
            None,
        )
        .await
        .expect("worker session");

    // The passing run the gate requires, as the worker, over the socket.
    let run_passing = |head: &str| {
        let request = run_step_request(
            &install,
            worker_token.as_str(),
            &repos.worker_repo,
            head,
            "echo tested",
        );
        let reply = sup::unix_request_as(
            &install.accounts.worker,
            &install.worker_home,
            &install.socket(),
            &request,
        )
        .expect("the worker reaches the socket");
        let json: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(json["kind"], "ran", "{reply}");
        assert_eq!(json["exit_code"], 0, "{reply}");
    };
    run_passing(&repos.head_a);

    // Evidence from a trusted peer executor: one protected, one developer.
    let protected_receipt = peer_receipt(
        &install,
        &repos,
        &repos.head_a,
        Arc::clone(&peer_key),
        InstallProfile::Protected,
    )
    .await;
    let developer_receipt = peer_receipt(
        &install,
        &repos,
        &repos.head_a,
        Arc::clone(&peer_key),
        InstallProfile::Developer,
    )
    .await;
    assert!(
        protected_receipt.contains("\"install_profile\":\"protected\""),
        "{protected_receipt}"
    );
    assert!(
        developer_receipt.contains("\"install_profile\":\"developer\""),
        "{developer_receipt}"
    );

    let trunk_before = sup::git(&repos.bare, &["rev-parse", "refs/heads/main"]);
    let merge_args =
        |head: &str, feature: &str, branch: &str, expected_trunk: &str, receipt: &str| {
            GateAction::MergeFeature {
                feature_id: feature.into(),
                args: serde_json::json!({
                    "project": "ctl",
                    "repo": repos.worker_repo.display().to_string(),
                    "head_sha": head,
                    "branch": branch,
                    "workflow_hash": workflow_hash(),
                    "expected_trunk_sha": expected_trunk,
                    "receipt_json": receipt,
                }),
            }
        };

    // A protected gate refuses a receipt stamped developer.
    let err = op_client
        .perform_gate(
            merge_args(
                &repos.head_a,
                "feature-a",
                "feature/a",
                &trunk_before,
                &developer_receipt,
            ),
            "gate-dev".into(),
        )
        .await
        .expect_err("developer evidence must not satisfy a protected gate");
    let err_text = format!("{err}");
    assert!(
        err_text.contains("'developer' install profile") || err_text.contains("developer"),
        "{err_text}"
    );
    assert_eq!(
        sup::git(&repos.bare, &["rev-parse", "refs/heads/main"]),
        trunk_before,
        "nothing may have been pushed"
    );

    // The worker cannot push to the protected repository directly.
    let direct = sup::run(
        sup::as_user(&install.accounts.worker, &install.worker_home, "git")
            .arg("-C")
            .arg(&repos.worker_repo)
            .arg("push")
            .arg(&repos.bare)
            .arg("feature/a:refs/heads/main"),
    );
    assert!(
        !direct.status.success(),
        "the worker pushed directly:\n{}",
        sup::text(&direct)
    );
    assert_eq!(
        sup::git(&repos.bare, &["rev-parse", "refs/heads/main"]),
        trunk_before
    );

    // The conditional push lands with the protected receipt.
    let done = op_client
        .perform_gate(
            merge_args(
                &repos.head_a,
                "feature-a",
                "feature/a",
                &trunk_before,
                &protected_receipt,
            ),
            "gate-a".into(),
        )
        .await
        .unwrap_or_else(|e| panic!("merge-feature refused: {e}"));
    let output = done["output"].as_str().unwrap_or_default().to_string();
    assert!(output.contains("pushed origin/refs/heads/main"), "{done}");
    let trunk_after = sup::git(&repos.bare, &["rev-parse", "refs/heads/main"]);
    assert_ne!(trunk_after, trunk_before);
    let parents = sup::git(
        &repos.bare,
        &["rev-list", "--parents", "-n", "1", &trunk_after],
    );
    assert_eq!(
        parents,
        format!("{trunk_after} {trunk_before} {}", repos.head_a)
    );
    let audit = sup::jsonl(&install.log_root().join("gate-audit.jsonl"));
    assert!(
        audit
            .iter()
            .any(|l| l["command"] == "merge-feature" && l["outcome"] == "done"),
        "{audit:?}"
    );
    let pushes = sup::jsonl(&install.log_root().join("gate-audit.jsonl")).len();
    assert!(pushes >= 2);

    // Trunk moving between test and push forces a retest and pushes nothing.
    let head_b = repos.feature(&install, "feature/b", "b.txt");
    run_passing(&head_b);
    let receipt_b = peer_receipt(
        &install,
        &repos,
        &head_b,
        Arc::clone(&peer_key),
        InstallProfile::Protected,
    )
    .await;
    let tested_against = trunk_after.clone();
    let moved = repos.move_trunk(&install);
    assert_ne!(moved, tested_against);
    let err = op_client
        .perform_gate(
            merge_args(
                &head_b,
                "feature-b",
                "feature/b",
                &tested_against,
                &receipt_b,
            ),
            "gate-b".into(),
        )
        .await
        .expect_err("a moved trunk must force a retest");
    let err_text = format!("{err}");
    assert!(
        err_text.contains(forge_git::RETEST_REQUIRED_MARKER),
        "{err_text}"
    );
    assert!(err_text.contains("nothing was pushed"), "{err_text}");
    assert_eq!(
        sup::git(&repos.bare, &["rev-parse", "refs/heads/main"]),
        moved
    );
    flowd.stop();
}

/// AC9: the guard that keeps `sudo cargo test` on a real host from creating
/// system users is a refusal by name, checkable anywhere.
#[test]
fn the_container_scenario_refuses_to_run_outside_a_container() {
    let in_container = Path::new("/.dockerenv").exists();
    match sup::guard() {
        Ok(()) => assert!(in_container, "the guard passed outside a container"),
        Err(reason) => {
            if !in_container {
                assert!(reason.contains("/.dockerenv"), "{reason}");
            }
            eprintln!("guard refuses: {reason}");
        }
    }
}

// --- helpers -----------------------------------------------------------

fn config(
    endpoint: &str,
    installation: &str,
    ca: Vec<u8>,
    token: &str,
    timeout: Duration,
) -> FlowdClientConfig {
    FlowdClientConfig {
        endpoint: Endpoint {
            address: endpoint.to_string(),
            installation: installation.to_string(),
            trust: "itest-ca".to_string(),
            session: "itest".to_string(),
        },
        ca_cert_pem: Some(ca),
        tls_domain: Some("localhost".to_string()),
        bearer_token: Some(BearerToken::new(token)),
        request_timeout: timeout,
        stream_idle_timeout: Duration::from_secs(60),
        tls_config: None,
    }
}

async fn client(
    install: &Install,
    installation: &str,
    token: &str,
    timeout: Duration,
) -> GrpcFlowdClient {
    GrpcFlowdClient::connect_with_budgets(
        &config(
            &install.endpoint(),
            installation,
            install.ca_pem(),
            token,
            timeout,
        ),
        &forge_flowd_client::ControlPlaneBudgets {
            control_rpc_deadline_secs: Install::CONTROL_RPC_DEADLINE_SECS,
            ..Default::default()
        },
    )
    .await
    .expect("client connect")
}

/// A v1 `run_step` request as the worker sends it: one confined command
/// in the worker's checkout, recorded for `ctl`/`head`/the workflow hash.
fn run_step_request(
    install: &Install,
    token: &str,
    workdir: &Path,
    head: &str,
    command: &str,
) -> String {
    let request = forge_core::bound::wire::RunStepRequest {
        protocol: forge_core::bound::wire::PROTOCOL_VERSION,
        kind: "run_step".into(),
        step_id: "test".into(),
        capabilities: Vec::new(),
        secrets: Vec::new(),
        sandbox: Some(forge_core::SandboxConfig {
            image: sup::STEP_IMAGE.into(),
            network: "none".into(),
            ..forge_core::SandboxConfig::default()
        }),
        commands: vec![command.into()],
        workdir: workdir.display().to_string(),
        env: Vec::new(),
        cache: Vec::new(),
        cache_root: None,
        run_id: format!(
            "itest-{}-{}",
            install.tag,
            head.chars().take(8).collect::<String>()
        ),
        project: "ctl".into(),
        sha: head.into(),
        workflow_hash: workflow_hash(),
        workflow_source: String::new(),
        group: String::new(),
        dry_run: false,
        session_token: (!token.is_empty()).then(|| token.to_string()),
        traceparent: None,
    };
    serde_json::to_string(&request).unwrap()
}

/// The protected destination (a bare repository owned by `flowd`, readable
/// by the worker group, writable by nobody else) and the worker's checkout
/// with its feature branch, whose candidate is published to a staging ref
/// by the flowd account.
struct Repos {
    bare: PathBuf,
    worker_repo: PathBuf,
    head_a: String,
}

impl Repos {
    fn create(install: &Install) -> Self {
        let bare = install.prefix.join("var/lib/flowd/remote.git");
        std::fs::create_dir_all(&bare).unwrap();
        sup::run_ok(sup::git_cmd().args(["init", "-q", "--bare"]).arg(&bare));
        sup::git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        let seed = install.prefix.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        sup::git(&seed, &["init", "-q", "-b", "main"]);
        sup::write_file(&seed.join("README.md"), "# ctl\n");
        sup::write_file(&seed.join(".forgectl.yaml"), TRUNK_CONFIG);
        std::fs::create_dir_all(seed.join(".forgectl")).unwrap();
        sup::write_file(&seed.join(GATE_FLOW_PATH), &gate_flow().0);
        sup::git(
            &seed,
            &["add", "README.md", ".forgectl.yaml", GATE_FLOW_PATH],
        );
        sup::git(&seed, &["commit", "-q", "-m", "initial"]);
        sup::git(
            &seed,
            &["push", "-q", bare.to_str().unwrap(), "main:refs/heads/main"],
        );
        sup::chown_recursive(&bare, uid_of("flowd"), gid_of("flowd-clients"));
        sup::run_ok(Command::new("sh").arg("-c").arg(format!(
            "find {b} -type d -exec chmod 0750 {{}} + && find {b} -type f -exec chmod 0640 {{}} +",
            b = bare.display()
        )));
        let worker_repo = install.worker_home.join("ctl");
        sup::run_ok(
            sup::git_cmd()
                .args(["clone", "-q", "--upload-pack", sup::UPLOAD_PACK_ANY_OWNER])
                .arg(&bare)
                .arg(&worker_repo),
        );
        sup::git(
            &worker_repo,
            &["remote", "set-url", "origin", bare.to_str().unwrap()],
        );
        let mut repos = Repos {
            bare,
            worker_repo,
            head_a: String::new(),
        };
        repos.head_a = repos.feature(install, "feature/a", "a.txt");
        repos
    }

    /// A feature commit in the worker's checkout, published to the allowed
    /// staging ref by the flowd account (the worker cannot write there).
    fn feature(&self, install: &Install, branch: &str, file: &str) -> String {
        sup::git(&self.worker_repo, &["checkout", "-q", "-B", branch, "main"]);
        sup::write_file(&self.worker_repo.join(file), &format!("{branch} work\n"));
        sup::git(&self.worker_repo, &["add", file]);
        sup::git(&self.worker_repo, &["commit", "-q", "-m", branch]);
        let head = sup::git(&self.worker_repo, &["rev-parse", "HEAD"]);
        sup::git(&self.worker_repo, &["checkout", "-q", "main"]);
        let (wuid, wgid) = (
            uid_of(&install.accounts.worker),
            gid_of(&install.accounts.worker),
        );
        sup::chown_recursive(&self.worker_repo, wuid, wgid);
        sup::run_ok(Command::new("sh").arg("-c").arg(format!(
            "find {r} -type d -exec chmod 0755 {{}} + && find {r} -type f -exec chmod 0644 {{}} +",
            r = self.worker_repo.display()
        )));
        let staging = format!("{head}:refs/heads/staging/{}", branch.replace('/', "-"));
        sup::run_ok(
            sup::as_user_git("flowd", &install.flowd_home())
                .arg("-C")
                .arg(&self.worker_repo)
                .args(["push", "-q"])
                .arg(&self.bare)
                .arg(&staging),
        );
        head
    }

    /// Someone else lands on trunk: a commit pushed to `main` by flowd.
    fn move_trunk(&self, install: &Install) -> String {
        let scratch = install.prefix.join(format!("mover-{}", std::process::id()));
        sup::run_ok(
            sup::git_cmd()
                .args(["clone", "-q", "--upload-pack", sup::UPLOAD_PACK_ANY_OWNER])
                .arg(&self.bare)
                .arg(&scratch),
        );
        sup::write_file(&scratch.join("racer.txt"), "someone else landed\n");
        sup::git(&scratch, &["add", "racer.txt"]);
        sup::git(&scratch, &["commit", "-q", "-m", "racer"]);
        let sha = sup::git(&scratch, &["rev-parse", "HEAD"]);
        sup::run_ok(
            sup::as_user_git("flowd", &install.flowd_home())
                .arg("-C")
                .arg(&scratch)
                .args(["push", "-q"])
                .arg(&self.bare)
                .arg(format!("{sha}:refs/heads/main")),
        );
        sha
    }
}

/// A step runner standing in for a trusted peer executor's runtime: every
/// step reports success without running (the receipt is what the gate
/// verifies; the commands belong to the peer).
struct PeerRunner;

impl forge_flowd::execution::AttemptStepRuntime for PeerRunner {
    fn run(
        &self,
        _command: &str,
        _workspace: &Path,
        _sandbox: &forge_core::SandboxConfig,
        _env: &[(String, String)],
        _label: &str,
        _max_output_bytes: u64,
    ) -> Result<forge_flowd::execution::StepRun, String> {
        Ok(forge_flowd::execution::StepRun {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            failed_command: None,
            output_exhausted: false,
        })
    }
}

/// A signed receipt for `head` from an in-process peer executor that
/// qualified as `profile`, over the same registered project, signed with
/// the key the protected node's policy trusts. Returned as the receipt JSON
/// the gate accepts in `receipt_json`.
async fn peer_receipt(
    install: &Install,
    repos: &Repos,
    head: &str,
    key: Arc<forge_flowd::receipt::ReceiptKey>,
    profile: InstallProfile,
) -> String {
    use forge_flowd_proto_grpc::{
        DurableConfig, DurableStore, FlowdAdminService, FlowdService, SessionStore,
    };
    let root = install.prefix.join(format!(
        "peer-{}-{}",
        profile.as_str(),
        head.chars().take(8).collect::<String>()
    ));
    std::fs::create_dir_all(&root).unwrap();
    // A peer executor works from its own copy of the project repository
    // (here root-owned, mirrored from flowd's bare repository), exactly as
    // a second node would; git would refuse the peer direct reads of a
    // repository owned by another account.
    let mirror = root.join("mirror.git");
    sup::run_ok(
        sup::git_cmd()
            .args([
                "clone",
                "-q",
                "--bare",
                "--upload-pack",
                sup::UPLOAD_PACK_ANY_OWNER,
            ])
            .arg(&repos.bare)
            .arg(&mirror),
    );
    let project = forge_flowd_protocol::RegisteredProject {
        project_id: "ctl".into(),
        repository: mirror.display().to_string(),
        protected_destination: "refs/heads/main".into(),
        allowed_staging_refs: vec!["refs/heads/staging/*".into()],
        gate_flow: gate_flow().1,
        execution_profile: forge_flowd::profile_limits::DEFAULT_PROFILE_NAME.into(),
        image: sup::STEP_IMAGE.into(),
        builder_image: sup::STEP_IMAGE.into(),
        builder_platform: "linux/amd64".into(),
        image_contexts: Vec::new(),
        secrets: Vec::new(),
        mounts: Vec::new(),
        network_rules: Vec::new(),
        allowed_parameters: Vec::new(),
        defaults: forge_flowd_protocol::ManifestDefaults {
            max_runtime_seconds: 600,
            lease_seconds: 120,
            max_attempt_duration_seconds: 3600,
        },
        runtime_limits: forge_flowd_protocol::ResourceLimits::default(),
        policy_version: "1".into(),
        allow_submodules: false,
        trusted_executors: Vec::new(),
        revoked_keys: Vec::new(),
        receipt_freshness_seconds: None,
        ancestry_rule: None,
        pinned_policy: None,
        application: None,
    };
    let mut projects = std::collections::HashMap::new();
    projects.insert("ctl".to_string(), project);
    let durable = Arc::new(
        DurableStore::create_or_open(
            root.join("durable"),
            "peer-installation",
            DurableConfig::default(),
        )
        .unwrap(),
    );
    let engine = Arc::new(
        forge_flowd::execution::AttemptEngine::new(
            projects,
            durable,
            root.join("repos"),
            root.join("runs"),
        )
        .with_step_runner(Arc::new(PeerRunner))
        .with_install_profile(profile)
        .with_receipt_key(key),
    );
    let sessions = SessionStore::new("peer-installation");
    let (_, _, admin_token) = sessions.bootstrap_operator("peer-operator");
    let svc = FlowdService::new_with_session_store("peer-installation", sessions.clone())
        .with_execution_backend(engine)
        .with_install_profile(profile);
    let admin_svc = FlowdAdminService::new(sessions);
    let pki = sup::Pki::generate(&root.join("pki"), "peer-ca");
    let identity = tonic::transport::Identity::from_pem(
        std::fs::read_to_string(&pki.server_cert).unwrap(),
        std::fs::read_to_string(&pki.server_key).unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
            .expect("tls config")
            .add_service(svc.create_server())
            .add_service(admin_svc.create_server())
            .serve_with_incoming_shutdown(
                tokio_stream::wrappers::TcpListenerStream::new(listener),
                async {
                    let _ = shutdown_rx.await;
                },
            )
            .await;
    });
    let peer = GrpcFlowdClient::connect(&config(
        &format!("https://127.0.0.1:{port}"),
        "peer-installation",
        std::fs::read(&pki.ca_cert).unwrap(),
        admin_token.as_str(),
        Duration::from_secs(60),
    ))
    .await
    .expect("peer client");
    let spec = ExecutionSpec {
        project_id: "ctl".into(),
        source_oid: head.into(),
        ..ExecutionSpec::default()
    };
    let (exec, _, _, required) = peer
        .begin_execution(
            spec.clone(),
            format!("peer-begin-{head}"),
            BeginExecutionOptions::default(),
        )
        .await
        .expect("peer begin");
    for step in required {
        let outcome = peer
            .submit_step(
                spec.clone(),
                format!("peer-{step}-{head}"),
                exec,
                step.clone(),
            )
            .await
            .unwrap_or_else(|e| panic!("peer step {step}: {e}"));
        assert_eq!(outcome.exit_code, Some(0));
    }
    let state = peer.get_execution(exec).await.expect("peer state");
    assert_eq!(state.status, "succeeded", "{state:?}");
    assert!(
        !state.receipt_json.is_empty(),
        "the peer attempt carries no receipt: {state:?}"
    );
    let _ = shutdown_tx.send(());
    state.receipt_json
}

fn walk(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

fn find_audit_log(root: &Path) -> PathBuf {
    walk(root)
        .into_iter()
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains("audit"))
        })
        .unwrap_or_else(|| panic!("no audit log under {}", root.display()))
}
