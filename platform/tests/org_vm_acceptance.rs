//! The multi-org VM acceptance drill (feature `platform-org-vm-acceptance`, `platform/docs/architecture.md`,
//! "Org VM acceptance").
//!
//! This test adds no product behaviour. It runs two layers at the same time and judges the record against the
//! contract `acceptance::ORG_VM_ACCEPTANCE`:
//!
//! - the merged two-org Platform journeys, each through the public API against a real Platform binary, a real
//!   Postgres and a real `git` client, on the stateful native provider fixture: deployment, queued tasks, Git,
//!   volumes, credential sessions, telemetry and restore, each with two tenants (two orgs);
//! - fastenv's org VM lifecycle and host/guest channel tests (`crates/fastenv/tests/org_vm.rs`,
//!   `org_vm_per_org.rs`): two orgs, real processes, sockets, locks and `/proc` inventories, with a STAND-IN VMM.
//!
//! Every component is `cargo test --exact` on the named test, so a renamed or deleted test executes zero tests and
//! fails by name. Nothing is skipped. All components start together after one build, so the two orgs' deployment,
//! task, Git and VM work overlap in time on this host. The record carries each component's start and end.
//!
//! EVIDENCE CLASS: ADVISORY (developer uid, fixture tier, host tier). Nothing is labelled protected.
//!
//! THE GATE STAYS CLOSED. No real Firecracker VM ran: both owner decisions of `crates/fastenv/docs/ext-vm-design.md`
//! (the VMM, KVM access) are open, this host's uid cannot open `/dev/kvm`, and no Firecracker binary is installed.
//! No provider lists the `org-vm` profile, so Platform reaches the VM layer only by a direct library call against
//! a stand-in. The journey asserts that the contract refuses for exactly those reasons
//! (`acceptance::ORG_VM_GATE_OPEN_REASONS`) and for nothing else. Multi-org hosting stays refused
//! (`deploy_requests::an_org_vm_tier_or_profile_is_refused_by_name_for_two_orgs_and_reaches_no_provider`).
//!
//! Defeat runs. The component defeats cross-wire one org's volume, identity drive, key, channel or telemetry scope
//! into the other's and assert the check names it, including the volume canary (`ForeignCanary`). The contract
//! defeats below record a cross-wired tenant binding, a skipped case and a missing VM against an otherwise genuine
//! run and assert the contract refuses each.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use superfield_platform::acceptance::{
    AcceptanceRefusal, CaseRole, EvidenceClass, EvidencePolicy, RecordedCase, RecordedRun,
    Substitute, ORG_VM_ACCEPTANCE as CONTRACT, ORG_VM_GATE_OPEN_REASONS, ORG_VM_REAL_VMS,
    PROPOSED_VERSION,
};

/// One merged test that carries part of one or more cases.
struct Component {
    cases: &'static [&'static str],
    package: &'static str,
    target: &'static str,
    test: &'static str,
    /// What this component really starts.
    processes: &'static [&'static str],
}

const P: &str = "superfield-platform";
const F: &str = "fastenv";
/// A Platform journey: its own Platform binary and Postgres, the native provider fixture and `git`.
const PLATFORM: &[&str] = &[
    "platform-server",
    "postgres",
    "melt-runtime",
    "native-provider-fixture",
    "git",
];
const PLATFORM_TELEMETRY: &[&str] = &["platform-server", "postgres", "collector"];
const PLATFORM_GIT: &[&str] = &["platform-server", "postgres", "git"];
/// A fastenv org VM test: the host supervisor and one stand-in VMM process per org. Never a real VMM.
const VM_STANDIN: &[&str] = &["fastenv-org-vm-supervisor", "org-vm-stand-in-vmm"];

const TWO_ORGS: &str = "orgvm-two-orgs-deploy-task-git";
const NO_CROSS: &str = "orgvm-no-cross-org-access";
const RECOVERY: &str = "orgvm-stop-reboot-adopt-restore";
const UNSUPPORTED: &str = "orgvm-unsupported-host-refused";
const DEFEAT: &str = "orgvm-defeat-cross-wired-binding";

const COMPONENTS: &[Component] = &[
    // Two orgs deploy, run queued tasks and push Git, each on its own volume, queue and route.
    Component { cases: &[TWO_ORGS, RECOVERY], package: P, target: "deploy_requests",
        test: "two_projects_deploy_an_app_with_data_fail_a_replacement_restart_and_read_it_back", processes: PLATFORM },
    Component { cases: &[TWO_ORGS, NO_CROSS], package: P, target: "task_requests",
        test: "two_projects_run_tasks_through_the_public_api_and_cannot_read_each_other", processes: PLATFORM },
    Component { cases: &[TWO_ORGS], package: P, target: "task_requests",
        test: "source_is_delivered_and_output_files_are_collected_for_two_projects", processes: PLATFORM },
    Component { cases: &[TWO_ORGS, NO_CROSS], package: P, target: "tenants",
        test: "two_tenants_reach_only_their_own_repositories", processes: PLATFORM_GIT },
    // Two org VMs: separate VMM, volume, canary, sockets and authenticated channel.
    Component { cases: &[TWO_ORGS, NO_CROSS], package: F, target: "org_vm",
        test: "two_orgs_boot_with_no_shared_socket_volume_or_writable_image", processes: VM_STANDIN },
    Component { cases: &[TWO_ORGS, NO_CROSS], package: F, target: "org_vm_per_org",
        test: "two_orgs_each_answer_only_on_their_own_authenticated_channel", processes: VM_STANDIN },
    // No endpoint, volume, layer, secret or telemetry crosses orgs. Credential sessions need a consumed receipt.
    Component { cases: &[NO_CROSS], package: P, target: "deploy_requests",
        test: "domains_volumes_and_policy_hold_and_unsupported_is_a_result", processes: PLATFORM },
    Component { cases: &[NO_CROSS], package: P, target: "customer_telemetry",
        test: "two_tenants_emit_query_spoof_cross_tenant_expire_and_interrupt", processes: PLATFORM_TELEMETRY },
    Component { cases: &[NO_CROSS], package: P, target: "vision_acceptance",
        test: "another_principal_cannot_reach_the_owners_artifact_endpoint_or_secret", processes: PLATFORM },
    Component { cases: &[NO_CROSS], package: P, target: "task_requests",
        test: "credential_modes_run_only_with_a_consumed_receipt", processes: PLATFORM },
    Component { cases: &[NO_CROSS], package: P, target: "deploy_requests",
        test: "an_activation_that_consumed_no_receipt_never_runs_the_service", processes: PLATFORM },
    Component { cases: &[NO_CROSS], package: F, target: "org_vm_per_org",
        test: "cleanup_is_refused_while_running_and_keeps_the_volume_and_the_other_org", processes: VM_STANDIN },
    // VM stop, crash, reboot and adoption, a host supervisor restart, and data restore.
    Component { cases: &[RECOVERY], package: F, target: "org_vm",
        test: "a_crash_is_recorded_by_adopt_and_the_next_boot_keeps_the_volume_and_leaves_the_other_org_running", processes: VM_STANDIN },
    Component { cases: &[RECOVERY], package: F, target: "org_vm",
        test: "a_new_supervisor_adopts_a_live_vmm_and_a_stale_generation_cannot_stop_it", processes: VM_STANDIN },
    Component { cases: &[RECOVERY], package: F, target: "org_vm",
        test: "a_recycled_pid_is_neither_adopted_nor_signalled", processes: VM_STANDIN },
    Component { cases: &[RECOVERY], package: F, target: "org_vm_per_org",
        test: "a_host_supervisor_restart_keeps_the_channel_and_a_replayed_frame_is_refused", processes: VM_STANDIN },
    Component { cases: &[RECOVERY], package: F, target: "org_vm_per_org",
        test: "a_guest_crash_is_recorded_the_next_boot_rotates_the_key_and_the_other_org_is_untouched", processes: VM_STANDIN },
    Component { cases: &[RECOVERY], package: P, target: "git_backup",
        test: "a_backup_taken_while_pushes_run_restores_complete_history", processes: &["git"] },
    Component { cases: &[RECOVERY], package: P, target: "tenants",
        test: "recovery_keeps_the_tenant_and_its_repositories", processes: PLATFORM_GIT },
    // A host without the approved prerequisites refuses, in Platform and in fastenv, before any side effect.
    Component { cases: &[UNSUPPORTED], package: P, target: "deploy_requests",
        test: "an_org_vm_tier_or_profile_is_refused_by_name_for_two_orgs_and_reaches_no_provider", processes: PLATFORM },
    Component { cases: &[UNSUPPORTED], package: P, target: "bin",
        test: "deploy_executor::tests::the_org_vm_tier_is_refused_by_name_in_policy_and_manifest_and_nothing_starts", processes: &[] },
    Component { cases: &[UNSUPPORTED], package: F, target: "org_vm",
        test: "boot_is_refused_by_prerequisite_before_any_side_effect", processes: &["fastenv-org-vm-supervisor"] },
    Component { cases: &[UNSUPPORTED], package: F, target: "org_vm_per_org",
        test: "this_host_never_reports_the_guest_transport_as_met_and_the_firecracker_probe_refuses", processes: &["fastenv-org-vm-supervisor"] },
    // Defeat runs: each passes only when the cross-wired binding was caught by name.
    Component { cases: &[DEFEAT], package: P, target: "deploy_requests",
        test: "defeat_run_another_tenants_volume_fails_customer_hosting_acceptance", processes: PLATFORM },
    Component { cases: &[DEFEAT], package: P, target: "vision_acceptance",
        test: "defeat_run_another_principals_artifact_by_digest_fails_the_denial_acceptance", processes: PLATFORM },
    Component { cases: &[DEFEAT], package: P, target: "customer_telemetry",
        test: "a_telemetry_scope_taken_from_the_caller_leaks_across_tenants", processes: PLATFORM_TELEMETRY },
    Component { cases: &[DEFEAT], package: F, target: "org_vm",
        test: "defeat_another_orgs_volume_as_the_data_drive_is_caught", processes: VM_STANDIN },
    Component { cases: &[DEFEAT], package: F, target: "org_vm",
        test: "defeat_a_copy_of_another_orgs_volume_under_the_right_path_is_caught_by_the_canary", processes: VM_STANDIN },
    Component { cases: &[DEFEAT], package: F, target: "org_vm",
        test: "defeat_another_orgs_volume_held_open_by_the_running_vmm_is_caught_and_the_vmm_is_killed", processes: VM_STANDIN },
    Component { cases: &[DEFEAT], package: F, target: "org_vm",
        test: "defeat_the_host_control_socket_named_in_the_config_is_caught", processes: VM_STANDIN },
    Component { cases: &[DEFEAT], package: F, target: "org_vm_per_org",
        test: "defeat_another_orgs_identity_drive_or_key_is_caught_before_boot", processes: VM_STANDIN },
    Component { cases: &[DEFEAT], package: F, target: "org_vm_per_org",
        test: "defeat_a_channel_scoped_to_another_org_is_detected", processes: VM_STANDIN },
];

/// What was not observed. None of it is a pass.
const NOT_RUN: &[&str] = &[
    "a real Firecracker VM per org, a guest kernel, KVM and the real vsock mapping: the VMM is a stand-in (the test binary started again); the VMM and KVM access owner decisions are open (crates/fastenv/docs/ext-vm-design.md, section 3)",
    "a customer workload inside an org VM: the guest has no workload runner, and no provider lists the org-vm profile, so Platform's deploy and task paths refuse it by name",
    "one Platform serving both orgs' deployment, task and Git work against org VMs: each Platform journey starts its own Platform with two tenants on the native provider fixture, and the VM layer runs beside it, not under it",
    "confinement of each VMM: all VMMs run as one uid, so a VMM escape defeats isolation on this host (ext-vm-design.md, section 5)",
    "the graceful guest shutdown before a kill, a cgroup bound on the VMM, and volume preallocation or quota",
    "a real fastenv container for a customer app, and a database credential delivered to it (platform-task-native-real-run, platform-deploy-database-and-volumes)",
    "protected evidence of any kind: this run is developer uid, fixture tier, host tier (not required, owner decision 31 October 2026)",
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

fn test_args(c: &Component) -> Vec<&str> {
    let mut args: Vec<&str> = vec!["test", "-p", c.package];
    if c.target == "bin" {
        args.push("--bins");
    } else {
        args.extend(["--test", c.target]);
    }
    args
}

/// Build every component's test binary first, so the components then start together rather than one after the
/// other behind cargo's build lock.
fn build_all() {
    for package in [P, F] {
        let mut args: Vec<String> = vec![
            "test".into(),
            "-p".into(),
            package.into(),
            "--no-run".into(),
        ];
        let targets: BTreeSet<&str> = COMPONENTS
            .iter()
            .filter(|c| c.package == package)
            .map(|c| c.target)
            .collect();
        for t in targets {
            if t == "bin" {
                args.push("--bins".into());
            } else {
                args.extend(["--test".into(), t.into()]);
            }
        }
        let out = Command::new(env!("CARGO"))
            .args(&args)
            .current_dir(root())
            .env("CARGO_TARGET_DIR", target_dir())
            .output()
            .expect("start cargo");
        assert!(
            out.status.success(),
            "building the {package} components failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

struct Running {
    child: Child,
    log: PathBuf,
    started: Duration,
}

/// Start one component. Its output goes to a file, so no component waits on a pipe this test is not reading.
fn spawn(i: usize, c: &Component, epoch: Instant) -> Result<Running, String> {
    let mut args = test_args(c);
    args.extend(["--", "--exact", c.test]);
    let dir = Path::new(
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
    .join("org-vm-acceptance-logs");
    std::fs::create_dir_all(&dir).map_err(|e| format!("log dir: {e}"))?;
    let log = dir.join(format!("{i:02}-{}-{}.log", c.package, c.target));
    let out = std::fs::File::create(&log).map_err(|e| format!("log file: {e}"))?;
    let err = out.try_clone().map_err(|e| format!("log file: {e}"))?;
    let child = Command::new(env!("CARGO"))
        .args(&args)
        .current_dir(root())
        .env("CARGO_TARGET_DIR", target_dir())
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
        .map_err(|e| format!("could not start cargo: {e}"))?;
    Ok(Running {
        child,
        log,
        started: epoch.elapsed(),
    })
}

/// Wait for one component. Returns the number of tests that ran and passed, or why it did not.
fn finish(c: &Component, mut r: Running) -> Result<u32, String> {
    let status = r
        .child
        .wait()
        .map_err(|e| format!("could not wait for cargo: {e}"))?;
    let text = std::fs::read_to_string(&r.log).unwrap_or_default();
    if !status.success() {
        let tail: Vec<&str> = text.lines().rev().take(25).collect();
        return Err(format!(
            "{}::{}::{} failed ({}):\n{}",
            c.package,
            c.target,
            c.test,
            r.log.display(),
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
            "{}::{}::{} executed no test: the name matched nothing",
            c.package, c.target, c.test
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
        provider: "native-provider-fixture (melt_runtime::native_job_fixture); fastenv::org_vm with a stand-in VMM"
            .into(),
        profile: "advisory: developer uid, fixture tier, host tier; org-vm profile listed by no provider".into(),
        host,
        class: EvidenceClass::Advisory,
        cases,
    }
}

/// What this host offers the org VM tier, as observed now. Recorded, never relied on.
fn host_probe() -> Value {
    let kvm = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
    {
        Ok(_) => "read-write".to_string(),
        Err(e) => format!("missing: {e}"),
    };
    let firecracker = std::env::var_os("PATH")
        .map(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("firecracker"))
                .find(|f| f.is_file())
                .map(|f| f.display().to_string())
                .unwrap_or_else(|| "missing: not on PATH".into())
        })
        .unwrap_or_else(|| "missing: no PATH".into());
    json!({"dev_kvm": kvm, "firecracker": firecracker})
}

/// A case built from `processes`, as the journey builds one.
fn case_of(id: &str, processes: &[&str], library: bool) -> RecordedCase {
    RecordedCase {
        id: id.into(),
        executed_assertions: 1,
        skipped: None,
        failed: None,
        via_public_api: true,
        observed_processes: processes.iter().map(|p| p.to_string()).collect(),
        substitutes_used: if library {
            vec![Substitute::DirectLibraryCall]
        } else {
            vec![]
        },
    }
}

/// A run in which every required case was observed, real VMs included, used as the base for the contract defeats.
fn full_run() -> RecordedRun {
    record_from(
        CONTRACT
            .cases
            .iter()
            .map(|rc| case_of(rc.id, rc.real_processes, false))
            .collect(),
    )
}

/// Which open reason a refusal stands for, or `None` when it is a reason the canon does not record.
fn open_reason(r: &AcceptanceRefusal) -> Option<usize> {
    match r {
        AcceptanceRefusal::MissingRealProcess { process, .. }
            if ORG_VM_REAL_VMS.contains(process) =>
        {
            Some(0)
        }
        AcceptanceRefusal::SubstituteUsed {
            substitute: Substitute::DirectLibraryCall,
            ..
        } => Some(1),
        _ => None,
    }
}

#[test]
fn the_contract_is_ratified_accepts_advisory_and_needs_a_real_vm_per_org() {
    assert_ne!(CONTRACT.version, PROPOSED_VERSION);
    assert_eq!(CONTRACT.evidence, EvidencePolicy::AdvisoryAccepted);
    assert_eq!(ORG_VM_GATE_OPEN_REASONS.len(), 2);
    let run = full_run();
    assert_eq!(run.class, EvidenceClass::Advisory);
    assert_eq!(
        CONTRACT.refusals(&run),
        vec![],
        "a complete advisory run with a real VM per org would be accepted"
    );
    for rc in CONTRACT.cases {
        if rc.id != UNSUPPORTED {
            for vm in ORG_VM_REAL_VMS {
                assert!(rc.real_processes.contains(vm), "{} needs {vm}", rc.id);
            }
        }
        assert!(
            COMPONENTS.iter().any(|c| c.cases.contains(&rc.id)),
            "{} has a component",
            rc.id
        );
    }
    assert_eq!(
        CONTRACT
            .cases
            .iter()
            .filter(|c| c.role == CaseRole::DefeatRun)
            .count(),
        1
    );
    // No component claims a real VMM.
    for c in COMPONENTS {
        for vm in ORG_VM_REAL_VMS {
            assert!(!c.processes.contains(vm), "{} claims {vm}", c.test);
        }
    }
}

/// Defeat run at the contract: a cross-wired org endpoint, volume or session binding, recorded against an otherwise
/// genuine run, fails acceptance; so do a stand-in in place of a real VMM, a skipped case and a library-only path.
#[test]
fn defeat_run_a_cross_wired_binding_a_stand_in_vmm_or_a_skip_fails_the_org_vm_acceptance() {
    for rc in CONTRACT.cases {
        let mut run = full_run();
        run.cases
            .iter_mut()
            .find(|c| c.id == rc.id)
            .unwrap()
            .substitutes_used
            .push(Substitute::CrossWiredTenantBinding);
        assert!(
            CONTRACT
                .refusals(&run)
                .contains(&AcceptanceRefusal::SubstituteUsed {
                    case: rc.id,
                    substitute: Substitute::CrossWiredTenantBinding
                }),
            "a cross-wired binding in {} must be refused",
            rc.id
        );
        for vm in rc
            .real_processes
            .iter()
            .filter(|p| ORG_VM_REAL_VMS.contains(*p))
        {
            let mut run = full_run();
            let case = run.cases.iter_mut().find(|c| c.id == rc.id).unwrap();
            case.observed_processes.retain(|p| p.as_str() != *vm);
            case.observed_processes.push("org-vm-stand-in-vmm".into());
            assert!(
                CONTRACT
                    .refusals(&run)
                    .contains(&AcceptanceRefusal::MissingRealProcess {
                        case: rc.id,
                        process: vm
                    }),
                "a stand-in in place of {vm} in {} must be refused",
                rc.id
            );
        }
        let mut run = full_run();
        run.cases
            .iter_mut()
            .find(|c| c.id == rc.id)
            .unwrap()
            .skipped = Some("no KVM on this host".into());
        assert!(CONTRACT
            .refusals(&run)
            .iter()
            .any(|r| matches!(r, AcceptanceRefusal::Skipped { case, .. } if *case == rc.id)));
        if rc.public_api {
            let mut run = full_run();
            run.cases
                .iter_mut()
                .find(|c| c.id == rc.id)
                .unwrap()
                .via_public_api = false;
            assert!(CONTRACT
                .refusals(&run)
                .contains(&AcceptanceRefusal::NotThroughPublicApi { case: rc.id }));
        }
    }
    // The open-reason map does not hide a refusal it does not name.
    assert_eq!(
        open_reason(&AcceptanceRefusal::SubstituteUsed {
            case: TWO_ORGS,
            substitute: Substitute::CrossWiredTenantBinding
        }),
        None
    );
    assert_eq!(
        open_reason(&AcceptanceRefusal::MissingRealProcess {
            case: TWO_ORGS,
            process: "postgres"
        }),
        None
    );
}

/// The drill. Runs every component at once and judges the record against the contract. It passes only when every
/// component passed and the contract refuses for exactly the recorded open reasons.
#[test]
fn two_orgs_run_at_once_and_the_org_vm_gate_refuses_for_exactly_the_recorded_reasons() {
    build_all();
    let epoch = Instant::now();
    let running: Vec<Result<Running, String>> = COMPONENTS
        .iter()
        .enumerate()
        .map(|(i, c)| spawn(i, c, epoch))
        .collect();
    let mut results: Vec<(Result<u32, String>, Duration, Duration)> = Vec::new();
    for (c, r) in COMPONENTS.iter().zip(running) {
        match r {
            Ok(r) => {
                let started = r.started;
                let res = finish(c, r);
                results.push((res, started, epoch.elapsed()));
            }
            Err(e) => results.push((Err(e), Duration::ZERO, Duration::ZERO)),
        }
    }
    // `finish` waits in order, so an end time is when this test saw the result, not when the child exited. A
    // component's real exit is at or before it. The overlap below uses the start times and the first result seen.
    let mut component_results = Vec::new();
    let mut cases = Vec::new();
    for rc in CONTRACT.cases {
        let mut case = RecordedCase {
            id: rc.id.into(),
            executed_assertions: 0,
            skipped: None,
            failed: None,
            via_public_api: true,
            observed_processes: vec![],
            substitutes_used: vec![],
        };
        let mut failures = Vec::new();
        let mut library = false;
        for (c, (res, started, seen)) in COMPONENTS.iter().zip(&results) {
            if !c.cases.contains(&rc.id) {
                continue;
            }
            match res {
                Ok(n) => {
                    case.executed_assertions += n;
                    for p in c.processes {
                        if !case.observed_processes.iter().any(|o| o == p) {
                            case.observed_processes.push(p.to_string());
                        }
                    }
                    if c.package == F {
                        library = true;
                    }
                }
                Err(e) => failures.push(e.clone()),
            }
            component_results.push(json!({
                "case": rc.id, "package": c.package, "target": c.target, "test": c.test,
                "passed": res.as_ref().ok(), "failed": res.as_ref().err(),
                "started_ms": started.as_millis() as u64, "result_seen_ms": seen.as_millis() as u64,
            }));
        }
        if library && rc.public_api {
            // Platform has no path to the org VM: the VM layer of this case is a direct library call.
            case.substitutes_used.push(Substitute::DirectLibraryCall);
        }
        if !failures.is_empty() {
            case.failed = Some(failures.join("\n"));
        }
        cases.push(case);
    }
    let run = record_from(cases);
    let refused = CONTRACT.refusals(&run);
    let last_start = results.iter().map(|r| r.1).max().unwrap_or_default();
    let first_seen = results.iter().map(|r| r.2).min().unwrap_or_default();
    let reasons: BTreeSet<usize> = refused.iter().filter_map(open_reason).collect();
    let unexplained: Vec<String> = refused
        .iter()
        .filter(|r| open_reason(r).is_none())
        .map(|r| format!("{r:?}"))
        .collect();
    let evidence = json!({
        "feature": run.feature,
        "evidence_class": "advisory",
        "protected": false,
        "tier": "developer uid, fixture tier, host tier",
        "head": run.head,
        "base": run.base,
        "provider": run.provider,
        "profile": run.profile,
        "host": run.host,
        "host_probe": host_probe(),
        "concurrency": {
            "components": COMPONENTS.len(),
            "last_start_ms": last_start.as_millis() as u64,
            "first_result_seen_ms": first_seen.as_millis() as u64,
            "all_started_before_any_result": last_start <= first_seen,
        },
        "cases": run.cases.iter().map(|c| json!({
            "id": c.id,
            "tests_passed": c.executed_assertions,
            "via_public_api": c.via_public_api,
            "observed_processes": c.observed_processes,
            "substitutes_used": c.substitutes_used.iter().map(|s| format!("{s:?}")).collect::<Vec<_>>(),
            "failed": c.failed,
        })).collect::<Vec<_>>(),
        "components": component_results,
        "gate": "closed",
        "open_reasons": ORG_VM_GATE_OPEN_REASONS,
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
    .join("org-vm-acceptance-evidence.json");
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    std::fs::write(&path, &text).expect("write the evidence record");
    println!("{text}");

    for case in &run.cases {
        assert!(case.failed.is_none(), "{} failed:\n{text}", case.id);
        assert!(case.executed_assertions > 0, "{} ran no test", case.id);
    }
    assert!(
        last_start <= first_seen,
        "every component started before any result was seen:\n{text}"
    );
    assert_eq!(
        unexplained,
        Vec::<String>::new(),
        "the gate refuses for a reason the canon does not record:\n{text}"
    );
    assert_eq!(
        reasons,
        (0..ORG_VM_GATE_OPEN_REASONS.len()).collect::<BTreeSet<_>>(),
        "every recorded open reason is still observed; one that closed must be removed from the canon:\n{text}"
    );
    assert!(!refused.is_empty(), "the org VM gate must stay closed here");
}
