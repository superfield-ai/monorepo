//! Stage 4 CI and task product acceptance (feature `platform-tasks-ci-acceptance`,
//! `platform/docs/architecture.md`, "Tasks and CI product acceptance").
//!
//! This test adds no product behaviour. It assembles the journeys that merged features built and runs each by
//! exact test name through `cargo test`: Platform's CI and task tests (real Platform binary, real Postgres, real
//! `git`), the lib tests that verify the real flowd receipt fixtures, and ctl's `forge-ci` adapter tests over a
//! real flowd v2 service. It judges the record against `acceptance::TASKS_CI_ACCEPTANCE`. A component that fails,
//! or that executes no test, fails its case and the acceptance. A renamed or deleted test executes zero tests and
//! fails by name. Nothing is skipped.
//!
//! EVIDENCE CLASS: ADVISORY (developer uid, fixture tier, host tier). Protected proof is not required (owner
//! decision of 31 October 2026, `docs/engineering-strategy.md` section 4). Nothing is labelled protected, and a
//! receipt that says `protected` is still advisory because its signer is a test key or a developer-uid flowd. The
//! run writes `$CARGO_TARGET_TMPDIR/tasks-ci-acceptance-evidence.json` and prints it, with `not_run`.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use superfield_platform::acceptance::{
    receipt_evidence_class, AcceptanceRefusal, EvidenceClass, EvidencePolicy, RecordedCase,
    RecordedRun, Substitute, TASKS_CI_ACCEPTANCE as CONTRACT,
};

/// One merged test that carries part of a case.
struct Component {
    case: &'static str,
    /// The cargo package.
    package: &'static str,
    /// An integration test target, or `bin` for the Platform binary's unit tests (`ci_runs` is a module of `main.rs`).
    target: &'static str,
    test: &'static str,
    /// What this component really starts, beyond the Platform binary and Postgres.
    processes: &'static [&'static str],
}

const SERVER: &[&str] = &["platform-server", "postgres"];
const P: &str = "superfield-platform";
const CI_EX: &[&str] = &["ci-executor-fixture"];
const TASK: &[&str] = &["melt-runtime", "native-provider-fixture", "git"];

const COMPONENTS: &[Component] = &[
    // CI: submit, retry, cancel, bind, one green per receipt. The executor signs with a test key.
    Component { case: "tasksci-ci-signed-receipt-binding", package: P, target: "ci_runs",
        test: "a_protected_receipt_makes_one_ci_run_green_and_its_replay_is_refused_everywhere", processes: CI_EX },
    Component { case: "tasksci-ci-signed-receipt-binding", package: P, target: "ci_runs",
        test: "canceled_and_lost_ci_runs_end_without_green_or_a_bill", processes: CI_EX },
    // The real flowd receipt fixture verifies against its commit, workflow, project and policy.
    Component { case: "tasksci-ci-signed-receipt-binding", package: P, target: "bin",
        test: "ci_runs::tests::a_receipt_the_real_flowd_signed_verifies_and_every_replay_of_it_is_refused", processes: &[] },
    // The flowd adapter over a real flowd v2 service: submit, retry, cancel, a real receipt and artifact.
    Component { case: "tasksci-ci-signed-receipt-binding", package: "forge-ci", target: "platform_executor",
        test: "a_protected_flowd_signs_a_receipt_the_adapter_returns_untouched", processes: &["flowd"] },
    Component { case: "tasksci-ci-signed-receipt-binding", package: "forge-ci", target: "platform_executor",
        test: "a_cancel_stops_the_attempt_and_reports_it_gone", processes: &["flowd"] },
    Component { case: "tasksci-ci-signed-receipt-binding", package: "forge-ci", target: "platform_executor",
        test: "a_commit_or_workflow_flowd_does_not_hold_ends_failed_with_no_receipt", processes: &["flowd"] },
    // Stale, replayed, developer, untrusted and missing receipts and a caller success string never go green.
    Component { case: "tasksci-stale-replayed-developer-receipt", package: P, target: "ci_runs",
        test: "developer_stale_untrusted_and_missing_receipts_and_a_caller_success_string_never_turn_green", processes: CI_EX },
    Component { case: "tasksci-stale-replayed-developer-receipt", package: P, target: "bin",
        test: "ci_runs::tests::a_developer_flowd_receipt_is_refused_never_green", processes: &[] },
    Component { case: "tasksci-stale-replayed-developer-receipt", package: "forge-ci", target: "platform_executor",
        test: "a_developer_flowd_receipt_is_relayed_as_developer_never_upgraded", processes: &["flowd"] },
    // Tasks on the native provider interface: artifacts, logs, completion, expiry, cancellation, isolation.
    Component { case: "tasksci-isolated-task-artifacts", package: P, target: "task_requests",
        test: "two_projects_run_tasks_through_the_public_api_and_cannot_read_each_other", processes: TASK },
    Component { case: "tasksci-isolated-task-artifacts", package: P, target: "task_requests",
        test: "expiry_cancel_and_unsupported_requests_leave_no_child", processes: TASK },
    // Denied cross-project and secret access.
    Component { case: "tasksci-cross-project-secret-denied", package: P, target: "vision_acceptance",
        test: "another_principal_cannot_reach_the_owners_artifact_endpoint_or_secret", processes: TASK },
    // Quotas, 402 and idempotent usage, with dispatcher and controller failure.
    Component { case: "tasksci-quota-402-idempotent-usage", package: P, target: "billable_service_admission",
        test: "real_prepaid_advance_and_exhausted_balance_for_all_service_kinds", processes: &[] },
    Component { case: "tasksci-quota-402-idempotent-usage", package: P, target: "billable_service_admission",
        test: "operation_crossing_balance_completes_and_later_requests_get_402", processes: &[] },
    Component { case: "tasksci-quota-402-idempotent-usage", package: P, target: "billable_service_admission",
        test: "concurrent_retries_and_a_repeated_completion_bill_once", processes: &[] },
    Component { case: "tasksci-quota-402-idempotent-usage", package: P, target: "billable_service_admission",
        test: "concurrent_work_quota_bounds_and_cancellation_frees_capacity", processes: &[] },
    Component { case: "tasksci-quota-402-idempotent-usage", package: P, target: "usage_redelivery",
        test: "a_dead_workers_usage_is_redelivered_and_billed_once_and_poison_is_surfaced", processes: &[] },
    Component { case: "tasksci-quota-402-idempotent-usage", package: P, target: "task_requests",
        test: "a_restart_during_a_task_finds_the_same_job_and_publishes_once", processes: TASK },
    Component { case: "tasksci-quota-402-idempotent-usage", package: P, target: "vision_acceptance",
        test: "a_lost_start_reply_is_adopted_by_the_retry_and_starts_no_second_job", processes: TASK },
    // Defeat runs: each passes only when the hooked build misbehaved, so the acceptance check is load-bearing.
    Component { case: "tasksci-defeat-substitutes", package: P, target: "ci_runs",
        test: "defeat_run_trusting_a_ci_success_claim_turns_a_missing_and_a_developer_receipt_green", processes: CI_EX },
    Component { case: "tasksci-defeat-substitutes", package: P, target: "task_requests",
        test: "defeat_run_a_child_left_after_cancel_keeps_the_request_open_and_the_child_listed", processes: TASK },
    Component { case: "tasksci-defeat-substitutes", package: P, target: "task_requests",
        test: "defeat_run_a_weakened_task_profile_reaches_the_provider", processes: TASK },
    Component { case: "tasksci-defeat-substitutes", package: P, target: "billable_service_admission",
        test: "defeat_run_skip_payment_gate", processes: &[] },
    Component { case: "tasksci-defeat-substitutes", package: P, target: "vision_acceptance",
        test: "defeat_run_losing_the_start_reply_with_a_fresh_retry_fails_one_business_effect", processes: TASK },
];

/// What was not observed. Each is owned by a named follow-on feature, is optional, or is not required.
const NOT_RUN: &[&str] = &[
    "protected evidence of any kind: this run is developer uid, fixture tier, host tier (not required, owner decision 31 October 2026)",
    "an installed protected flowd: the flowd observed is an in-process flowd v2 service with a local step runner under the developer's uid, its install profile set by the test",
    "the node's own flowd, workctl or a root-installed launcher: none was used",
    "a Platform CI request made green by a receipt from an installed flowd: Platform's HTTP executor in the CI journey is a test-process executor that signs with a test key",
    "a developer-profile receipt turning a Platform request green: Platform refuses it (receipt_developer_profile); it is recorded as advisory evidence of the adapter relay only",
    "a real task container on the native server, source delivery into the job, output files and credential modes (platform-task-native-real-run): the task provider is the stateful native job fixture",
    "the real fastenv server for tasks",
    "a controller (not dispatcher) failure with a real melt-runtime control plane: restart and lost-reply faults are injected at the fixture provider and the worker",
];

fn root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .parent()
        .unwrap()
        .to_path_buf()
}

fn target_dir() -> PathBuf {
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(d) => PathBuf::from(d),
        None => Path::new(
            &*std::env::current_exe()
                .unwrap()
                .ancestors()
                .nth(3)
                .unwrap()
                .join("tmp")
                .to_str()
                .unwrap()
                .to_owned()
                .leak(),
        )
        .parent()
        .expect("target dir")
        .to_path_buf(),
    }
}

/// Run one merged test by exact name. Returns the number of tests that ran and passed, or why it did not.
fn run_component(c: &Component) -> Result<u32, String> {
    let mut args: Vec<&str> = vec!["test", "-p", c.package];
    if c.target == "bin" {
        args.push("--bins");
    } else {
        args.extend(["--test", c.target]);
    }
    args.extend(["--", "--exact", c.test]);
    let out = Command::new(env!("CARGO"))
        .args(&args)
        .current_dir(root())
        .env("CARGO_TARGET_DIR", target_dir())
        .output()
        .map_err(|e| format!("could not start cargo: {e}"))?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        let tail: Vec<&str> = text.lines().rev().take(25).collect();
        return Err(format!(
            "{}::{} failed:\n{}",
            c.target,
            c.test,
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        ));
    }
    let passed = text
        .lines()
        .filter_map(|l| l.strip_prefix("test result: ok. "))
        .filter_map(|l| l.split_whitespace().next()?.parse::<u32>().ok())
        .sum::<u32>();
    if passed == 0 {
        return Err(format!(
            "{}::{} executed no test: the name matched nothing",
            c.target, c.test
        ));
    }
    Ok(passed)
}

fn git(args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .output()
        .expect("run git");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn record_from(cases: Vec<RecordedCase>) -> RecordedRun {
    let host = Command::new("hostname")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    RecordedRun {
        feature: CONTRACT.feature.into(),
        head: git(&["rev-parse", "HEAD"]),
        base: git(&["merge-base", "HEAD", "main"]),
        provider: "native-provider-fixture (melt_runtime::native_job_fixture); flowd v2 service (forge-ci platform_executor)".into(),
        profile: "advisory: developer uid, fixture tier, host tier; ci-policy/1".into(),
        host,
        class: EvidenceClass::Advisory,
        cases,
    }
}

fn genuine_case(id: &str, processes: &[&str]) -> RecordedCase {
    RecordedCase {
        id: id.into(),
        executed_assertions: 1,
        skipped: None,
        failed: None,
        via_public_api: true,
        observed_processes: processes.iter().map(|p| p.to_string()).collect(),
        substitutes_used: vec![],
    }
}

/// A run in which every required case was observed, used as the base for the contract defeats.
fn full_run() -> RecordedRun {
    let mut cases = Vec::new();
    for rc in CONTRACT.cases {
        cases.push(genuine_case(rc.id, rc.real_processes));
    }
    record_from(cases)
}

fn refusals(run: &RecordedRun) -> Vec<AcceptanceRefusal> {
    CONTRACT.refusals(run)
}

#[test]
fn the_contract_accepts_a_full_advisory_run_and_never_labels_it_protected() {
    assert_eq!(CONTRACT.evidence, EvidencePolicy::AdvisoryAccepted);
    let run = full_run();
    assert_eq!(run.class, EvidenceClass::Advisory);
    assert_eq!(
        refusals(&run),
        vec![],
        "a complete advisory run is accepted"
    );
}

/// The receipts are classified by who signed them, not by what they claim. Both real flowd fixtures are advisory
/// here because no installed protected flowd was observed, and the developer one says so itself.
#[test]
fn receipts_are_classified_advisory_and_a_claimed_protected_profile_is_not_protected() {
    let fixtures = [
        ("real_flowd_protected.json", "protected"),
        ("real_flowd_developer.json", "developer"),
    ];
    for (name, profile) in fixtures {
        let text = std::fs::read_to_string(
            Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
                .join("src/ci_runs_fixtures")
                .join(name),
        )
        .expect("read the fixture");
        let v: Value = serde_json::from_str(&text).expect("fixture is json");
        assert_eq!(
            v["receipt"]["payload"]["install_profile"], profile,
            "{name}"
        );
        assert_eq!(
            receipt_evidence_class(
                v["receipt"]["payload"]["install_profile"].as_str().unwrap(),
                false
            ),
            EvidenceClass::Advisory,
            "{name} must be advisory without an observed protected install"
        );
    }
    assert_eq!(
        receipt_evidence_class("developer", true),
        EvidenceClass::Advisory
    );
    assert_eq!(
        receipt_evidence_class("protected", false),
        EvidenceClass::Advisory
    );
    assert_eq!(
        receipt_evidence_class("protected", true),
        EvidenceClass::Protected
    );
}

#[test]
fn defeat_run_a_substitute_fails_the_product_acceptance() {
    for substitute in [
        Substitute::DirectLibraryCall,
        Substitute::DirectQueueOrRuntimeCall,
        Substitute::SelfHostingFixture,
        Substitute::CallerSuccessString,
        Substitute::StaleOrReplayedReceipt,
        Substitute::DeveloperProfileEvidence,
        Substitute::CrossWiredTenantBinding,
    ] {
        for rc in CONTRACT.cases {
            let mut run = full_run();
            run.cases
                .iter_mut()
                .find(|c| c.id == rc.id)
                .unwrap()
                .substitutes_used
                .push(substitute);
            assert!(
                refusals(&run).contains(&AcceptanceRefusal::SubstituteUsed {
                    case: rc.id,
                    substitute
                }),
                "{substitute:?} in {} must be refused",
                rc.id
            );
        }
    }
}

#[test]
fn defeat_run_a_library_path_a_skip_an_orphan_or_a_missing_process_fails_the_product_acceptance() {
    for rc in CONTRACT.cases {
        let mut run = full_run();
        run.cases
            .iter_mut()
            .find(|c| c.id == rc.id)
            .unwrap()
            .via_public_api = false;
        assert!(refusals(&run).contains(&AcceptanceRefusal::NotThroughPublicApi { case: rc.id }));
        let mut run = full_run();
        run.cases
            .iter_mut()
            .find(|c| c.id == rc.id)
            .unwrap()
            .skipped = Some("no flowd".into());
        assert!(!refusals(&run).is_empty());
        let mut run = full_run();
        run.cases.iter_mut().find(|c| c.id == rc.id).unwrap().failed =
            Some("orphan task left".into());
        assert!(refusals(&run)
            .iter()
            .any(|r| matches!(r, AcceptanceRefusal::Failed { case, .. } if *case == rc.id)));
        let mut run = full_run();
        run.cases
            .iter_mut()
            .find(|c| c.id == rc.id)
            .unwrap()
            .executed_assertions = 0;
        assert!(refusals(&run).contains(&AcceptanceRefusal::NoAssertions { case: rc.id }));
        let mut run = full_run();
        run.cases.retain(|c| c.id != rc.id);
        assert!(refusals(&run).contains(&AcceptanceRefusal::MissingCase { case: rc.id }));
        for process in rc.real_processes {
            let mut run = full_run();
            run.cases
                .iter_mut()
                .find(|c| c.id == rc.id)
                .unwrap()
                .observed_processes
                .retain(|p| p != process);
            assert!(
                refusals(&run).contains(&AcceptanceRefusal::MissingRealProcess {
                    case: rc.id,
                    process
                }),
                "{} without {process}",
                rc.id
            );
        }
    }
    let mut run = full_run();
    run.base.clear();
    assert!(refusals(&run).contains(&AcceptanceRefusal::MissingField { field: "base" }));
    // A contract that is still a proposal always refuses.
    let mut proposal = CONTRACT;
    proposal.version = superfield_platform::acceptance::PROPOSED_VERSION;
    assert!(!proposal.refusals(&full_run()).is_empty());
}

/// The journey. Runs every component and judges the record against the contract.
#[test]
fn the_stage_4_ci_and_task_journey_is_accepted_at_the_advisory_tier() {
    let mut cases: Vec<RecordedCase> = Vec::new();
    let mut component_results: Vec<Value> = Vec::new();
    for rc in CONTRACT.cases {
        let mut case = RecordedCase {
            id: rc.id.into(),
            executed_assertions: 0,
            skipped: None,
            failed: None,
            via_public_api: true,
            observed_processes: SERVER.iter().map(|p| p.to_string()).collect(),
            substitutes_used: vec![],
        };
        let mut failures = Vec::new();
        for c in COMPONENTS.iter().filter(|c| c.case == rc.id) {
            match run_component(c) {
                Ok(n) => {
                    case.executed_assertions += n;
                    for p in c.processes {
                        if !case.observed_processes.iter().any(|o| o == p) {
                            case.observed_processes.push(p.to_string());
                        }
                    }
                    component_results.push(
                        json!({"case": rc.id, "package": c.package, "target": c.target, "test": c.test, "passed": n}),
                    );
                }
                Err(e) => {
                    component_results.push(
                        json!({"case": rc.id, "package": c.package, "target": c.target, "test": c.test, "failed": e}),
                    );
                    failures.push(e);
                }
            }
        }
        if COMPONENTS.iter().all(|c| c.case != rc.id) {
            failures.push("no component runs this case".into());
        }
        if !failures.is_empty() {
            // A failed component also withdraws the processes it would have shown.
            case.failed = Some(failures.join("\n"));
        }
        cases.push(case);
    }
    let run = record_from(cases);
    let refused = CONTRACT.refusals(&run);
    let evidence = json!({
        "feature": run.feature,
        "evidence_class": "advisory",
        "protected": false,
        "receipt_classification": "advisory: signers are a test key and a developer-uid flowd",
        "tier": "developer uid, fixture tier, host tier",
        "head": run.head,
        "base": run.base,
        "provider": run.provider,
        "profile": run.profile,
        "host": run.host,
        "cases": run.cases.iter().map(|c| json!({
            "id": c.id,
            "tests_passed": c.executed_assertions,
            "via_public_api": c.via_public_api,
            "observed_processes": c.observed_processes,
            "failed": c.failed,
        })).collect::<Vec<_>>(),
        "components": component_results,
        "refusals": refused.iter().map(|r| format!("{r:?}")).collect::<Vec<_>>(),
        "not_run": NOT_RUN,
    });
    let text = serde_json::to_string_pretty(&evidence).unwrap();
    let path = Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join("tasks-ci-acceptance-evidence.json");
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    std::fs::write(&path, &text).expect("write the evidence record");
    println!("{text}");
    assert_eq!(
        refused,
        vec![],
        "the product acceptance is refused:\n{text}"
    );
}
