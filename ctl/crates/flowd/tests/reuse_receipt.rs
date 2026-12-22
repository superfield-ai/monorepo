//! `flowd-reuse-receipt`: protected flowd decides a reuse and signs a new receipt for the new request. A flowd in
//! this process on temp files, driven over gRPC and TLS, with a real repository, store and key.

forge_core::scratch_home_ctor!();

mod forge_host_support;

use forge_flowd::execution::AttemptEngine;
use forge_flowd_client::{FlowdClient, GrpcFlowdClient};
use forge_flowd_protocol::forge_host::{ReuseAnswer, ReuseReceipt};
use forge_flowd_protocol::{ExecutionReceipt, InstallProfile};
use forge_host_support::*;
use std::sync::Arc;

const REUSE: &str =
    "check_reuse:\n  - project_id: acme\n    steps: [pinned]\n    max_age_hours: 24\n";
const STAMP: &str = "0123456789ab";
const HOUR: u64 = 3600;

fn stamped(engine: AttemptEngine) -> AttemptEngine {
    engine.with_build_stamp(STAMP)
}

fn later(hours: u64) -> impl FnOnce(AttemptEngine) -> AttemptEngine {
    move |engine| {
        stamped(engine).with_clock(Arc::new(move || {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
            now.unwrap().as_secs() + hours * HOUR
        }))
    }
}

async fn ask(client: &GrpcFlowdClient, commit: &str, key: &str) -> ReuseAnswer {
    client
        .request_reuse(PROJECT, commit, "", key)
        .await
        .unwrap()
}

fn must_run(answer: &ReuseAnswer, why: &str) {
    assert!(answer.receipt.is_none(), "wanted a rerun: {answer:?}");
    assert!(
        answer.rerun_because.iter().any(|r| r.contains(why)),
        "wanted {why:?}, got {:?}",
        answer.rerun_because
    );
}

fn signed_by(install: &Install, receipt: &ReuseReceipt) -> bool {
    let message = receipt.payload.signed_message().unwrap();
    let signature = forge_flowd::receipt::hex_decode(&receipt.signature).unwrap();
    forge_flowd::receipt::verify_strict(install.key.public_key_bytes(), &message, &signature)
        .is_ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_identical_tree_gets_a_new_signed_receipt_that_names_the_run() {
    let install = install();
    let first = install.head();
    let same = install.commit("one\n");
    assert_ne!(first, same);
    let policy = install.policy("", REUSE);
    let flowd = install
        .start_with(&policy, InstallProfile::Protected, stamped)
        .await;
    let client = flowd.enroll("runner", RUN).await;

    must_run(
        &ask(&client, &same, "early").await,
        "no run of these inputs",
    );
    let (_, _, source) = run(&client, spec(&first, ""), "k1").await.unwrap();
    let source = source.unwrap().payload;
    let ran = flowd.steps_run();

    let answer = ask(&client, &same, "k2").await;
    let receipt = answer
        .receipt
        .clone()
        .unwrap_or_else(|| panic!("{answer:?}"));
    let p = &receipt.payload;
    assert_eq!(flowd.steps_run(), ran, "a reuse ran a step");
    assert!(signed_by(&install, &receipt));
    assert_eq!(
        (p.schema.as_str(), p.outcome.as_str()),
        ("flowd.reuse-receipt.v1", "reused")
    );
    assert_eq!(p.source_oid, same);
    assert_eq!(p.manifest_digest, answer.manifest_digest);
    assert_eq!(p.install_profile, InstallProfile::Protected);
    assert_eq!(p.required_step_ids, ["pinned"]);
    assert_eq!(p.reused.execution_id, source.execution_id);
    assert_eq!(p.reused.source_oid, first);
    assert_eq!(p.reused.receipt_digest, source.digest().unwrap());
    assert_ne!(p.execution_id, source.execution_id);
    assert!(p.fingerprint.starts_with("sha256:"), "{}", p.fingerprint);

    // One request has one receipt. A repeat gets the same bytes, and another request gets ids of its own.
    assert_eq!(ask(&client, &same, "k2").await, answer);
    let other = ask(&client, &same, "k3").await.receipt.unwrap();
    assert_ne!(other.payload.execution_id, p.execution_id);
    // A reuse is never the source of a reuse.
    assert_eq!(other.payload.reused.execution_id, source.execution_id);
    // The key is bound to its first request.
    refused(client.request_reuse(PROJECT, &first, "", "k2").await, "");

    // A run of that commit pins the digest the reuse named.
    let (_, digest, _) = run(&client, spec(&same, ""), "k4").await.unwrap();
    assert_eq!(digest, answer.manifest_digest);

    // It is no execution receipt, and a changed field breaks the signature.
    let text = serde_json::to_string(&receipt).unwrap();
    assert!(serde_json::from_str::<ExecutionReceipt>(&text).is_err());
    let mut forged = receipt.clone();
    forged.payload.source_oid = first;
    assert!(!signed_by(&install, &forged));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn it_is_off_without_the_operators_entry_and_never_signed_by_a_developer_install() {
    let install = install();
    let head = install.head();
    let on = install.policy("", REUSE);
    let flowd = install
        .start_with(&on, InstallProfile::Protected, stamped)
        .await;
    let client = flowd.enroll("runner", RUN).await;
    run(&client, spec(&head, ""), "k1").await.unwrap();
    assert!(ask(&client, &head, "k2").await.receipt.is_some());
    drop((client, flowd));

    let flowd = install
        .start_with(&install.policy("", ""), InstallProfile::Protected, stamped)
        .await;
    let client = flowd.enroll("runner-off", RUN).await;
    refused(
        client.request_reuse(PROJECT, &head, "", "k3").await,
        "no `check_reuse` entry",
    );
    drop((client, flowd));

    let flowd = install
        .start_with(&on, InstallProfile::Developer, stamped)
        .await;
    let client = flowd.enroll("runner-dev", RUN).await;
    refused(
        client.request_reuse(PROJECT, &head, "", "k4").await,
        "only a protected install",
    );
}

/// A developer install's run stays a developer's, also on a store a protected install opens later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_developer_run_is_never_the_source() {
    let install = install();
    let head = install.head();
    let policy = install.policy("", REUSE);
    let flowd = install
        .start_with(&policy, InstallProfile::Developer, stamped)
        .await;
    let client = flowd.enroll("dev", RUN).await;
    let (status, _, _) = run(&client, spec(&head, ""), "k1").await.unwrap();
    assert_eq!(status, "succeeded");
    drop((client, flowd));
    let flowd = install
        .start_with(&policy, InstallProfile::Protected, stamped)
        .await;
    let client = flowd.enroll("runner", RUN).await;
    let answer = ask(&client, &head, "k2").await;
    assert!(answer.receipt.is_none(), "{answer:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changed_inputs_old_runs_and_later_failures_run_again() {
    let install = install();
    let first = install.head();
    let changed = install.commit("two\n");
    let policy = install.policy("", REUSE);
    let flowd = install
        .start_with(&policy, InstallProfile::Protected, stamped)
        .await;
    let client = flowd.enroll("runner", RUN).await;
    run(&client, spec(&first, ""), "k1").await.unwrap();
    must_run(
        &ask(&client, &changed, "k2").await,
        "no run of these inputs",
    );
    drop((client, flowd));

    // Another flowd build.
    let flowd = install
        .start_with(&policy, InstallProfile::Protected, |e| {
            e.with_build_stamp("ba9876543210")
        })
        .await;
    let client = flowd.enroll("other-build", RUN).await;
    must_run(&ask(&client, &first, "k3").await, "no run of these inputs");
    drop((client, flowd));

    // Too old.
    let flowd = install
        .start_with(&policy, InstallProfile::Protected, later(25))
        .await;
    let client = flowd.enroll("late", RUN).await;
    must_run(&ask(&client, &first, "k4").await, "too old");
    drop((client, flowd));

    // A revoked key.
    let revoked = format!(
        "    revoked_keys:\n      - key_id: {}\n        revoked_at: 1\n        reason: lost\n",
        install.key.key_id()
    );
    let flowd = install
        .start_with(
            &install.policy(&revoked, REUSE),
            InstallProfile::Protected,
            stamped,
        )
        .await;
    let client = flowd.enroll("revoked", RUN).await;
    must_run(&ask(&client, &first, "k5").await, "revoked");
}

/// The step passes once and fails after that, on the same tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_after_the_pass_ends_the_reuse() {
    let mut install = install();
    let flag = install.dir.path().join("fail-now");
    let head = install.gate_step(&format!("test ! -e {}", flag.display()));
    let policy = install.policy("", REUSE);
    let flowd = install
        .start_with(&policy, InstallProfile::Protected, stamped)
        .await;
    let client = flowd.enroll("runner", RUN).await;
    let (status, _, _) = run(&client, spec(&head, ""), "k1").await.unwrap();
    assert_eq!(status, "succeeded");
    assert!(ask(&client, &head, "k2").await.receipt.is_some());
    drop((client, flowd));
    std::fs::write(&flag, "").unwrap();
    let flowd = install
        .start_with(&policy, InstallProfile::Protected, later(1))
        .await;
    let client = flowd.enroll("runner-2", RUN).await;
    let (status, _, _) = run(&client, spec(&head, ""), "k3").await.unwrap();
    assert_eq!(status, "failed");
    must_run(&ask(&client, &head, "k4").await, "did not pass");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unknown_input_runs_again() {
    let cases = [
        ("    image: ci:latest\n", STAMP, "by a tag"),
        ("    allow_submodules: true\n", STAMP, "submodules"),
        ("    network_rules: [bridge]\n", STAMP, "a network"),
        ("", "0123456789ab-dirty", "no exact commit"),
        ("", "unknown", "no exact commit"),
    ];
    for (project, stamp, why) in cases {
        let install = install();
        let head = install.head();
        let policy = install.policy(project, REUSE);
        let flowd = install
            .start_with(&policy, InstallProfile::Protected, |e| {
                e.with_build_stamp(stamp)
            })
            .await;
        let client = flowd.enroll("runner", RUN).await;
        let (status, _, _) = run(&client, spec(&head, ""), "k1").await.unwrap();
        assert_eq!(status, "succeeded", "{why}");
        must_run(&ask(&client, &head, "k2").await, why);
    }
    // A step the operator did not list.
    let install = install();
    let head = install.head();
    let policy = install.policy("", &REUSE.replace("[pinned]", "[lint]"));
    let flowd = install
        .start_with(&policy, InstallProfile::Protected, stamped)
        .await;
    let client = flowd.enroll("runner", RUN).await;
    run(&client, spec(&head, ""), "k1").await.unwrap();
    must_run(
        &ask(&client, &head, "k2").await,
        "does not list step pinned",
    );
}

/// The stored record is not trusted for more than its receipt signed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changed_record_is_not_reused() {
    let install = install();
    let first = install.head();
    let changed = install.commit("two\n");
    let policy = install.policy("", REUSE);
    let flowd = install
        .start_with(&policy, InstallProfile::Protected, stamped)
        .await;
    let client = flowd.enroll("runner", RUN).await;
    let (_, _, ran) = run(&client, spec(&first, ""), "k1").await.unwrap();
    let id = ran.unwrap().payload.execution_id;
    let (_, _, other) = run(&client, spec(&changed, ""), "k2").await.unwrap();
    let other = other.unwrap().payload.execution_id;
    let marks = flowd.durable_dir.join("reuse-fingerprints");
    // The first run's fingerprint, written beside the second run.
    let real = std::fs::read(marks.join(other.to_string())).unwrap();
    std::fs::copy(marks.join(id.to_string()), marks.join(other.to_string())).unwrap();
    std::fs::remove_file(marks.join(id.to_string())).unwrap();
    must_run(&ask(&client, &first, "k3").await, "covers other inputs");
    std::fs::copy(marks.join(other.to_string()), marks.join(id.to_string())).unwrap();
    std::fs::write(marks.join(other.to_string()), real).unwrap();
    assert!(ask(&client, &changed, "k4").await.receipt.is_some());
    // The receipt itself, changed in the record.
    let record = flowd.durable_dir.join(format!("attempts/{other}.json"));
    let text = std::fs::read_to_string(&record).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    value["receipt"]["payload"]["finished_at"] = serde_json::json!(1);
    std::fs::write(&record, value.to_string()).unwrap();
    must_run(
        &ask(&client, &changed, "k5").await,
        "not signed by this flowd's key",
    );
}

#[test]
fn a_policy_that_grants_too_much_does_not_load() {
    let install = install();
    let entry = |id: &str, steps: &str, hours: u64| {
        format!(
            "check_reuse:\n  - project_id: {id}\n    steps: {steps}\n    max_age_hours: {hours}\n"
        )
    };
    let cases = [
        (entry("other", "[pinned]", 1), "no `projects:` entry"),
        (entry("acme", "[]", 1), "names no step"),
        (entry("acme", "[pinned]", 0), "max_age_hours"),
        (entry("acme", "[pinned]", 721), "max_age_hours"),
        (
            format!("{REUSE}{}", REUSE.replace("check_reuse:\n", "")),
            "two entries",
        ),
        (format!("{REUSE}    always: true\n"), "always"),
    ];
    for (top, why) in cases {
        let refusal = install.load(&install.policy("", &top)).unwrap_err();
        assert!(refusal.contains(why), "wanted {why:?}, got {refusal}");
    }
    assert!(install
        .load(&install.policy("", ""))
        .unwrap()
        .check_reuse
        .is_empty());
}
