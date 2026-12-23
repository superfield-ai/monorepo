//! Stage 5 hosting and interface product acceptance (feature `platform-hosting-ui-product-acceptance`,
//! `platform/docs/architecture.md`, "Hosting and interface product acceptance").
//!
//! This test adds no product behaviour. It assembles the journeys that merged features built, runs each one
//! through its own public-API test against a real Platform binary, a real Postgres, a real `git` client and (for
//! the surface) a real headless Chromium, and records what each observed against the contract
//! `acceptance::HOSTING_UI_PRODUCT_ACCEPTANCE`. A component that fails, or that executes no test, fails the case
//! and the acceptance. Every component is `cargo test --exact` on the named test, so a renamed or deleted test
//! executes zero tests and fails by name. Nothing is skipped.
//!
//! EVIDENCE CLASS: ADVISORY (developer uid, fixture tier, host tier). Protected proof is not required (owner
//! decision of 31 October 2026, `docs/engineering-strategy.md` section 4). Nothing is labelled protected. The run
//! writes `$CARGO_TARGET_TMPDIR/hosting-ui-acceptance-evidence.json` and prints it. The record names what was not
//! observed. It is single-org evidence only: the separate optional multi-org VM gate is not claimed.
//!
//! Defeat runs. The component defeat tests arm one hook in the defeat build and assert the component acceptance
//! FAILS (a self-deployment as the only fixture, a cross-tenant telemetry read, a telemetry scope taken from the
//! caller). The contract defeats below record each forbidden substitute against an otherwise genuine run and
//! assert the contract refuses it.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};
use superfield_platform::acceptance::{
    AcceptanceRefusal, EvidenceClass, EvidencePolicy, RecordedCase, RecordedRun, Substitute,
    HOSTING_UI_PRODUCT_ACCEPTANCE as CONTRACT, ORG_VM_ACCEPTANCE, ORG_VM_REAL_VMS,
};

/// One merged test that carries part of a case.
struct Component {
    case: &'static str,
    target: &'static str,
    test: &'static str,
    /// What this component really starts, beyond the Platform binary and Postgres which every one starts.
    processes: &'static [&'static str],
}

const SERVER: &[&str] = &["platform-server", "postgres"];

const COMPONENTS: &[Component] = &[
    // Deploy, restart, rollback, retained volume, authorization of promotion.
    Component {
        case: "hosting-deploy-restart-rollback-retained-data",
        target: "deploy_requests",
        test: "two_projects_deploy_an_app_with_data_fail_a_replacement_restart_and_read_it_back",
        processes: &["melt-runtime", "native-provider-fixture", "git"],
    },
    Component {
        case: "hosting-deploy-restart-rollback-retained-data",
        target: "deploy_requests",
        test: "live_traffic_telemetry_health_rollback_and_release_for_two_projects",
        processes: &["melt-runtime", "native-provider-fixture", "git"],
    },
    Component {
        case: "hosting-deploy-restart-rollback-retained-data",
        target: "deploy_requests",
        test: "a_different_commit_and_an_unapproved_production_promotion_are_refused_before_any_route_change",
        processes: &["melt-runtime", "native-provider-fixture", "git"],
    },
    // Tenant-scoped telemetry and its retention.
    Component {
        case: "hosting-tenant-scoped-telemetry",
        target: "customer_telemetry",
        test: "two_tenants_emit_query_spoof_cross_tenant_expire_and_interrupt",
        processes: &["collector"],
    },
    // Generated surface publication and actions, in a browser.
    Component {
        case: "hosting-surface-publication-journey",
        target: "surface_publication",
        test: "authoring_is_tenant_scoped_immutable_catalog_bound_and_refuses_executable_content",
        processes: &[],
    },
    Component {
        case: "hosting-surface-publication-journey",
        target: "surface_publication",
        test: "a_surface_is_previewed_in_a_browser_published_by_the_owner_operated_and_revoked",
        processes: &["browser"],
    },
    // Billing, quotas, authorization and recovery.
    Component {
        case: "hosting-billing-quota-retention-recovery",
        target: "billable_service_admission",
        test: "real_prepaid_advance_and_exhausted_balance_for_all_service_kinds",
        processes: &[],
    },
    Component {
        case: "hosting-billing-quota-retention-recovery",
        target: "billable_service_admission",
        test: "concurrent_work_quota_bounds_and_cancellation_frees_capacity",
        processes: &[],
    },
    Component {
        case: "hosting-billing-quota-retention-recovery",
        target: "git_quotas",
        test: "a_push_over_the_size_cap_is_refused_and_changes_nothing",
        processes: &["git"],
    },
    Component {
        case: "hosting-billing-quota-retention-recovery",
        target: "key_loss_recovery",
        test: "losing_every_agent_key_restores_only_through_the_recovery_key",
        processes: &["git"],
    },
    // Defeat runs: each passes only when the hooked acceptance FAILED.
    Component {
        case: "hosting-defeat-fixture-or-cross-tenant",
        target: "deploy_requests",
        test: "defeat_run_platform_self_deployment_as_the_only_fixture_fails_customer_hosting_acceptance",
        processes: &[],
    },
    Component {
        case: "hosting-defeat-fixture-or-cross-tenant",
        target: "deploy_requests",
        test: "defeat_run_a_cross_tenant_telemetry_read_fails_telemetry_acceptance",
        processes: &[],
    },
    Component {
        case: "hosting-defeat-fixture-or-cross-tenant",
        target: "customer_telemetry",
        test: "a_telemetry_scope_taken_from_the_caller_leaks_across_tenants",
        processes: &[],
    },
];

/// What was not observed. Each is owned by a named follow-on feature or is optional. None is a pass.
const NOT_RUN: &[&str] = &[
    "protected evidence of any kind: this run is developer uid, fixture tier, host tier (not required, owner decision 31 October 2026)",
    "a real fastenv container for a customer app, and a real route carrying traffic to it (the deploy journeys use the stateful native provider fixture and Platform's own route record)",
    "a database credential delivered to a deployed app (platform-deploy-database-and-volumes); the retained data observed is a project volume",
    "a real task container run on the native server (platform-task-native-real-run)",
    "actual OCI artifacts built and pulled by a registry: artifacts are pinned digests with signed provenance, not pulled images",
    "an out-of-process OTLP collector deployed beside a real customer workload: the collector observed is Platform's own endpoint fed by test emitters",
    "the optional multi-org VM release gate (platform-org-vm-acceptance): this is single-org evidence",
    "a surface published to a second device or a real phone: the browser is one headless Chromium at phone and desktop widths",
];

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
    let out = Command::new(env!("CARGO"))
        .args([
            "test",
            "-p",
            "superfield-platform",
            "--test",
            c.target,
            "--",
            "--exact",
            c.test,
        ])
        .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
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
        provider: "native-provider-fixture (melt_runtime::native_job_fixture)".into(),
        profile: "advisory: developer uid, fixture tier, host tier".into(),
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
fn the_contract_accepts_a_full_advisory_run_and_never_claims_protected_or_multi_org() {
    assert_eq!(CONTRACT.evidence, EvidencePolicy::AdvisoryAccepted);
    let run = full_run();
    assert_eq!(run.class, EvidenceClass::Advisory);
    assert_eq!(
        refusals(&run),
        vec![],
        "a complete advisory run is accepted"
    );
    // The multi-org gate is a different contract. It needs one real Firecracker VM per org on every VM case, and
    // this run does not satisfy it (`platform-org-vm-acceptance`). Even relabelled with the org VM case ids, the
    // processes a single-org run observed never include a real VM per org.
    let mut relabelled = run.clone();
    relabelled.feature = ORG_VM_ACCEPTANCE.feature.into();
    relabelled.cases = ORG_VM_ACCEPTANCE
        .cases
        .iter()
        .map(|c| genuine_case(c.id, CONTRACT.cases[0].real_processes))
        .collect();
    for vm in ORG_VM_REAL_VMS {
        assert!(
            ORG_VM_ACCEPTANCE
                .cases
                .iter()
                .any(|c| c.real_processes.contains(vm)),
            "the org VM gate names {vm}"
        );
        assert!(
            ORG_VM_ACCEPTANCE
                .refusals(&relabelled)
                .iter()
                .any(|r| matches!(
                    r,
                    AcceptanceRefusal::MissingRealProcess { process, .. } if process == vm
                )),
            "a single-org run never shows {vm}"
        );
    }
    assert!(
        CONTRACT.cases.iter().all(|c| !c.id.starts_with("orgvm-")),
        "single-org evidence must not carry org VM cases"
    );
    assert!(
        !ORG_VM_ACCEPTANCE.refusals(&run).is_empty(),
        "a single-org run never satisfies the multi-org VM gate"
    );
}

#[test]
fn defeat_run_a_substitute_or_cross_wired_tenant_binding_fails_the_product_acceptance() {
    for substitute in [
        Substitute::SelfHostingFixture,
        Substitute::DirectLibraryCall,
        Substitute::DirectQueueOrRuntimeCall,
        Substitute::CallerSuccessString,
        Substitute::CrossWiredTenantBinding,
        Substitute::StaleOrReplayedReceipt,
        Substitute::DeveloperProfileEvidence,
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
fn defeat_run_a_library_path_a_skipped_case_or_a_missing_process_fails_the_product_acceptance() {
    for rc in CONTRACT.cases {
        // Direct-library fixture: the case did not enter through the public API.
        let mut run = full_run();
        run.cases
            .iter_mut()
            .find(|c| c.id == rc.id)
            .unwrap()
            .via_public_api = false;
        assert!(refusals(&run).contains(&AcceptanceRefusal::NotThroughPublicApi { case: rc.id }));
        // A skip is never a pass.
        let mut run = full_run();
        run.cases
            .iter_mut()
            .find(|c| c.id == rc.id)
            .unwrap()
            .skipped = Some("no browser".into());
        assert!(!refusals(&run).is_empty());
        // A case with no executed test.
        let mut run = full_run();
        run.cases
            .iter_mut()
            .find(|c| c.id == rc.id)
            .unwrap()
            .executed_assertions = 0;
        assert!(refusals(&run).contains(&AcceptanceRefusal::NoAssertions { case: rc.id }));
        // A case that was not recorded.
        let mut run = full_run();
        run.cases.retain(|c| c.id != rc.id);
        assert!(refusals(&run).contains(&AcceptanceRefusal::MissingCase { case: rc.id }));
        // Each real process the case names must have been observed: an unobserved process is not a pass.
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
    // Missing identity of the run.
    let mut run = full_run();
    run.head.clear();
    assert!(refusals(&run).contains(&AcceptanceRefusal::MissingField { field: "head" }));
}

/// The journey. Runs every component through its public-API test and judges the record against the contract.
#[test]
fn the_stage_5_customer_journey_is_accepted_at_the_advisory_tier() {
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
                        json!({"case": rc.id, "target": c.target, "test": c.test, "passed": n}),
                    );
                }
                Err(e) => {
                    component_results.push(
                        json!({"case": rc.id, "target": c.target, "test": c.test, "failed": e}),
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
        "scope": "single-org; the optional multi-org VM release gate is not claimed",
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
    .join("hosting-ui-acceptance-evidence.json");
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    std::fs::write(&path, &text).expect("write the evidence record");
    println!("{text}");
    assert_eq!(
        refused,
        vec![],
        "the product acceptance is refused:\n{text}"
    );
}
