//! The `Native` conformance provider at grant tier (feature `fastenv-native-conformance-provider`).
//!
//! What runs here. The live test starts `conformance::native::NativeHarness`: a throwaway version 1
//! server on its own socket, launched with the fastenv-ns named by `FASTENV_THROWAWAY_NS` (or built
//! from this workspace), and the wire client connected to it. The catalog runner runs the
//! `native-service` profile and the executable core against it. Every case with a body runs against the
//! real server and reports what it did; every case with no body is `not covered` with its owner. The
//! run is written to the test's target tmpdir. Where the host does not allow a throwaway server, it
//! prints `not run:` with the refusal's name.
//!
//! The defeat run. A hand-built `Native` subject, the kind every earlier run used, is offered with no
//! fastenv-ns receipt and is refused by name. A forged receipt naming a script as the launcher is
//! refused because the script is not a static launcher. At grant tier, the real receipt with its
//! digest, boot or kernel changed is refused, and a run with its subject swapped for a synthetic one is
//! refused. Evidence tier: grant evidence from an unprotected developer host, advisory.
//!
//! The workload's service argv (feature `fastenv-native-conformance-workload-service-argv`). The
//! harness's default workload runs `/bin/sh -c 'exec sleep 300'` in a job root of read-only host
//! binds, so its incarnation is still running after activate and after replace. The defeat run points
//! the argv back at the case's own name, `/bin/a`, and the running-incarnation check fails.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[path = "support/launcher.rs"]
mod launcher_rule;

use std::time::Duration;

use fastenv::backend::{
    Capabilities, Credentials, DeploymentId, Envelope, Generation, IncarnationId, Lifecycle,
    Limits, Mutation, NetworkSpec, RequestId, Scope, ServiceId, ServiceSpec, SessionId,
    PROTOCOL_VERSION,
};
use fastenv::conformance::native::{
    admit, GrantEvidence, NativeHarness, NativeOptions, NativeRefusal, NATIVE_EXEC, NATIVE_SERVICE,
    PROVIDER,
};
use fastenv::conformance::{
    fixture::JournalFixture, run_profile, CaseKind, EvidenceTier, HostInfo, Outcome, ProviderKind,
    Report, Subject, Workload, CATALOG, CORE_PROFILE,
};
use fastenv::throwaway::{Integrations, Launcher, Options};
use fastenv::wire_serve::HostBind;

const SERVICE: &str = "native-service";

fn parent() -> PathBuf {
    // A unix socket path is short, so the live root goes under FASTENV_THROWAWAY_PARENT or $HOME/tmp/ft.
    match std::env::var_os("FASTENV_THROWAWAY_PARENT") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp/ft"),
    }
}

fn launcher() -> Launcher {
    launcher_rule::launcher()
}

/// The host's `/usr` and its merged-usr directories, read-only, so a job with no admitted image has a
/// shell. Each is bound only where the host has it.
fn job_root() -> Integrations {
    let mut binds = Vec::new();
    for (source, target) in [
        ("/usr", "/usr"),
        ("/usr/bin", "/bin"),
        ("/usr/sbin", "/sbin"),
        ("/usr/lib", "/lib"),
        ("/usr/lib64", "/lib64"),
    ] {
        if Path::new(source).is_dir() {
            binds.push(HostBind {
                source: source.into(),
                target: target.into(),
            });
        }
    }
    Integrations {
        host_binds: binds,
        ..Integrations::default()
    }
}

fn start() -> Option<NativeHarness> {
    start_with(Workload::default())
}

fn start_with(workload: Workload) -> Option<NativeHarness> {
    open(workload, false)
}

/// The main run's harness: the same server, serving fault control
/// (`fastenv-native-fault-cases-at-grant-tier`), so the faults-using cases reach their bodies.
fn start_with_faults() -> Option<NativeHarness> {
    open(Workload::default(), true)
}

fn open(workload: Workload, faults: bool) -> Option<NativeHarness> {
    let opts = NativeOptions {
        server: Options {
            launcher: launcher(),
            parent: parent(),
            integrations: job_root(),
        },
        workload,
        client: Some(PathBuf::from(
            &*std::env::var("CARGO_BIN_EXE_fastenv-line-client")
                .unwrap()
                .leak(),
        )),
        authorized_image: None,
    };
    let started = if faults {
        NativeHarness::start_with_faults(&opts)
    } else {
        NativeHarness::start(&opts)
    };
    match started {
        Ok(h) => Some(h),
        Err(e) => {
            if std::env::var("FASTENV_HOST_GRANT").as_deref() == Ok("1") {
                panic!("native conformance provider: {e}");
            }
            fastenv::conformance::record_skip(
                env!("CARGO_CRATE_NAME"),
                &format!("native conformance provider: {e}"),
            );
            None
        }
    }
}

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(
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
    .join("native-conformance")
    .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A `Native` subject built by hand: what every earlier "native" record was.
fn synthetic_native_subject() -> Subject {
    Subject {
        provider: PROVIDER.to_owned(),
        kind: ProviderKind::Native,
        tier_label: "grant".to_owned(),
        evidence: EvidenceTier::Grant,
        backend_version: 1,
        protected: false,
        host: HostInfo::observe(),
    }
}

/// A fixture run of `profile` with its subject replaced by a synthetic `Native` one.
fn synthetic_native_report(profile: &str) -> Report {
    let fx = JournalFixture::new();
    let r = run_profile(&fx, profile);
    Report::assemble(
        profile,
        synthetic_native_subject(),
        r.capabilities,
        r.results,
        r.method,
    )
}

/// Every honesty rule the run must keep, whatever the server answered.
fn check_run(h: &NativeHarness, profile: &str) -> Report {
    let run = h.run(profile);
    let report = &run.report;
    println!("{}", report.summary());
    let path = run
        .write_to(
            &Path::new(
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
            .join("native-conformance"),
        )
        .expect("write the run");
    println!("ran: {profile} recorded at {}", path.display());

    assert!(
        report.validate().is_empty(),
        "the report overclaims: {:?}",
        report.validate()
    );
    let refusals = run.refusals();
    assert!(
        refusals.is_empty(),
        "the receipt does not re-verify: {}",
        refusals
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    );
    let s = &report.subject;
    assert_eq!(s.kind, ProviderKind::Native);
    assert_eq!(s.evidence, EvidenceTier::Grant);
    assert_eq!(s.provider, PROVIDER);
    assert!(!s.protected, "a developer-host run is never protected");
    assert!(
        !report.claims.grant_proof,
        "a developer-host run never claims grant proof"
    );
    assert!(
        report.capabilities.is_some(),
        "the server answered capabilities over its socket"
    );

    let required: Vec<_> = CATALOG
        .iter()
        .filter(|c| c.profiles.contains(&profile))
        .collect();
    assert_eq!(
        report.results.len(),
        required.len(),
        "every required case ran once"
    );
    let mut ran = 0;
    for spec in required {
        let r = report.result(spec.id).expect("present");
        match spec.run {
            None => assert!(
                matches!(r.outcome, Outcome::NotCovered { .. }),
                "{} has no body and must be not covered, got {:?}",
                spec.id,
                r.outcome
            ),
            Some(_) => {
                assert!(
                    !matches!(r.outcome, Outcome::NotCovered { ref owner, .. } if owner != "the provider's own conformance harness"),
                    "{} has a body; only an unobservable subject makes it not covered",
                    spec.id
                );
                ran += 1;
            }
        }
        if spec.kind == CaseKind::Positive {
            assert!(
                !matches!(r.outcome, Outcome::RefusalVerified { .. }),
                "{}: a refusal never executes a positive case",
                spec.id
            );
        }
    }
    assert!(
        ran > 0,
        "at least one case with a body ran against the server"
    );
    // The universal refusals need no image and no fault: the real server must deny them.
    for id in [
        "adapter-contract-vectors",
        "wire-refuses-unknown-fields-and-host-hooks",
    ] {
        let r = report.result(id).expect("required by every profile");
        assert!(
            r.outcome.executed(),
            "{id} ran against the real server and must verify its refusal: {:?}",
            r.outcome
        );
    }
    run.report
}

#[test]
fn native_provider_runs_the_native_service_catalog_at_grant_tier_where_the_host_allows() {
    let Some(h) = start_with_faults() else { return };
    let ev = h.evidence();
    assert!(ev.probe == "ok", "the receipt records only an ok probe");
    assert!(ev.launcher_sha256.starts_with("sha256:"));
    for f in ["barrier", "relay", "pinned-root"] {
        assert!(
            ev.features.iter().any(|x| x == f),
            "{f} in {:?}",
            ev.features
        );
    }
    check_run(&h, SERVICE);
    check_run(&h, CORE_PROFILE);
    // The profile the server advertises: its positive cases with bodies run against it, not only
    // the refusals, and report whatever the server did.
    let worker = check_run(&h, "native-worker");
    // Owner decision of 6 November 2026: a Native job ends with its server. The four restart cases
    // check that guarantee in place of adoption, and pass (`fastenv-native-jobs-end-with-server`).
    for id in ENDS_WITH_SERVER {
        let r = worker.result(id).unwrap_or_else(|| panic!("{id} ran"));
        assert!(
            matches!(r.outcome, Outcome::Asserted { .. }),
            "{id} passes against the Native provider: {:?}",
            r.outcome
        );
    }
    let method = Harness::method(&h);
    assert!(
        method
            .iter()
            .any(|m| m.starts_with("faults: the journal's own")),
        "the main run serves fault control: {method:?}"
    );
}

/// The cases whose restart steps check, against a provider that declares no adoption, that the
/// running job ended with its server.
const ENDS_WITH_SERVER: [&str; 4] = [
    "retry-uncertain-exec-is-never-rerun",
    "recovery-death-at-every-durable-boundary",
    "events-replay-across-restart",
    "recovery-process-mount-pin-and-credential-inventories",
];

const LIFECYCLE: &str = "lifecycle-generations-and-incarnations";

/// The outcome of one case in a `native-worker` run against `h`.
fn worker_case(h: &NativeHarness, case: &str) -> Outcome {
    let run = h.run("native-worker");
    run.report
        .results
        .iter()
        .find(|r| r.id == case)
        .unwrap_or_else(|| panic!("{case} is in the native-worker run"))
        .outcome
        .clone()
}

/// The default workload declares every limit the server's admission requires, so the server
/// admits the lifecycle case's prepare and the case runs to the end.
#[test]
fn the_default_workload_passes_the_lifecycle_case_at_grant_tier_where_the_host_allows() {
    let w = Workload::default();
    assert!(w.limits.memory_bytes.is_some_and(|n| n > 0));
    assert!(w.limits.pids.is_some_and(|n| n > 0));
    assert!(w.limits.disk_bytes.is_some_and(|n| n > 0));
    assert!(w.limits.cpus.is_some_and(|n| n > 0.0));
    let Some(h) = start_with(w) else { return };
    let out = worker_case(&h, LIFECYCLE);
    println!("{LIFECYCLE}: {out:?}");
    assert!(
        matches!(out, Outcome::Asserted { .. }),
        "{LIFECYCLE} passes against the Native provider: {out:?}"
    );
}

/// The defeat run: the default workload with its memory limit dropped again. The server refuses
/// prepare naming the limit, and the case fails there.
#[test]
fn defeat_a_workload_with_no_memory_limit_fails_the_lifecycle_case_at_prepare() {
    let mut w = Workload::default();
    w.limits.memory_bytes = None;
    let Some(h) = start_with(w) else { return };
    let out = worker_case(&h, LIFECYCLE);
    println!("{LIFECYCLE}: {out:?}");
    assert!(
        matches!(&out, Outcome::Failed { reason }
            if reason.contains("prepare") && reason.contains("limits.memory_bytes")),
        "with no memory limit {LIFECYCLE} fails at prepare naming the limit: {out:?}"
    );
}

// ---- the workload's service argv (feature `fastenv-native-conformance-workload-service-argv`) ----

/// How long a job is given to die before the harness asks again. An argv that fails at execve exits
/// at once, well inside this.
const SETTLE: Duration = Duration::from_millis(1500);

fn fresh(prefix: &str) -> String {
    format!("{prefix}-{}", &fastenv::journal::fresh_uuid().unwrap()[..8])
}

fn envelope(
    session: &SessionId,
    scope: &Scope,
    gen: Option<u64>,
    inc: Option<&IncarnationId>,
    body: Mutation,
) -> Envelope {
    Envelope {
        protocol: PROTOCOL_VERSION,
        session: session.clone(),
        request: RequestId::parse(&fastenv::journal::fresh_uuid().unwrap()).unwrap(),
        scope: scope.clone(),
        expected_generation: gen.and_then(Generation::new),
        incarnation: inc.cloned(),
        body,
    }
}

/// The service the harness's workload names, at `native-worker`, as the catalog's cases build it.
fn workload_spec(h: &NativeHarness, caps: &Capabilities, tag: &str) -> ServiceSpec {
    let w = h.workload();
    ServiceSpec {
        image: w.image.clone(),
        command: w.service.clone(),
        env: [("CONFORMANCE_TAG".to_owned(), tag.to_owned())].into(),
        network: NetworkSpec::default(),
        limits: Limits {
            disk_bytes: w.limits.disk_bytes.filter(|_| caps.disk.is_some()),
            ..w.limits.clone()
        },
        tier: caps
            .tiers
            .first()
            .cloned()
            .unwrap_or_else(|| "grant".into()),
        profile: "native-worker".to_owned(),
        credentials: Credentials {
            mode: caps
                .credential_modes
                .first()
                .cloned()
                .unwrap_or_else(|| "none".into()),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
        image_user: None,
    }
}

fn lifecycle_of(h: &NativeHarness, scope: &Scope) -> (Option<IncarnationId>, Lifecycle) {
    let v = h
        .backend()
        .snapshot(scope)
        .expect("snapshot")
        .services
        .into_iter()
        .find(|v| &v.scope == scope)
        .expect("the snapshot holds the service");
    (v.incarnation, v.lifecycle)
}

/// Create, prepare and activate the harness's workload, wait, replace it, wait. Returns the lifecycle
/// the server reports after activate and after replace, each read once the job had time to die.
/// The harness's one connection prepared the job and stays open the whole time, so the job's life
/// is its argv's (`fastenv-job-outlives-preparing-connection` is not in play).
fn activate_then_replace(h: &NativeHarness) -> (Lifecycle, Lifecycle) {
    let b = h.backend();
    let caps = b.capabilities().expect("capabilities");
    let s = SessionId::parse(&fastenv::journal::fresh_uuid().unwrap()).unwrap();
    let scope = Scope {
        deployment_id: DeploymentId::parse("conformance").unwrap(),
        service_id: ServiceId::parse(&fresh("argv")).unwrap(),
    };
    let ok = |e: &Envelope| {
        let op = b
            .submit(e)
            .unwrap_or_else(|x| panic!("{}: {x:?}", e.body.op()));
        assert!(op.is_succeeded(), "{}: {:?}", e.body.op(), op.state);
    };
    ok(&envelope(
        &s,
        &scope,
        None,
        None,
        Mutation::Create {
            spec: workload_spec(h, &caps, "one"),
        },
    ));
    ok(&envelope(&s, &scope, Some(1), None, Mutation::Prepare));
    let (inc, _) = lifecycle_of(h, &scope);
    let inc = inc.expect("prepare made an incarnation");
    ok(&envelope(
        &s,
        &scope,
        Some(1),
        Some(&inc),
        Mutation::Activate,
    ));
    std::thread::sleep(SETTLE);
    let (after_activate_inc, after_activate) = lifecycle_of(h, &scope);
    assert_eq!(after_activate_inc.as_ref(), Some(&inc));
    ok(&envelope(
        &s,
        &scope,
        Some(1),
        None,
        Mutation::Replace {
            spec: workload_spec(h, &caps, "two"),
        },
    ));
    std::thread::sleep(SETTLE);
    let (after_replace_inc, after_replace) = lifecycle_of(h, &scope);
    assert_eq!(
        after_replace_inc.as_ref(),
        Some(&inc),
        "replace keeps the running incarnation"
    );
    (after_activate, after_replace)
}

/// The harness's default workload runs a real long-lived service in the job root: its incarnation is
/// still running after activate and after replace.
#[test]
fn the_default_workload_incarnation_runs_after_activate_and_after_replace_at_grant_tier_where_the_host_allows(
) {
    let w = Workload::default();
    assert!(
        w.service.is_empty(),
        "the default workload names no service"
    );
    let Some(h) = start_with(w) else { return };
    let named = h.workload();
    assert_eq!(named.service, NATIVE_SERVICE.map(String::from).to_vec());
    assert_eq!(named.exec, NATIVE_EXEC.map(String::from).to_vec());
    let (after_activate, after_replace) = activate_then_replace(&h);
    println!("after activate {after_activate:?}, after replace {after_replace:?}");
    assert_eq!(after_activate, Lifecycle::Running, "after activate");
    assert_eq!(after_replace, Lifecycle::Running, "after replace");
}

/// The defeat run: the argv pointed back at the case's own name, `/bin/a`, as before this feature.
/// The job fails at execve and exits at once, so the running-incarnation check fails.
#[test]
fn defeat_a_workload_running_the_case_name_has_no_running_incarnation() {
    let w = Workload {
        service: vec!["/bin/a".into()],
        ..Workload::default()
    };
    let Some(h) = start_with(w) else { return };
    assert_eq!(h.workload().service, vec!["/bin/a".to_owned()]);
    let (after_activate, after_replace) = activate_then_replace(&h);
    println!("after activate {after_activate:?}, after replace {after_replace:?}");
    assert_ne!(
        after_activate,
        Lifecycle::Running,
        "an argv that cannot exec is not running"
    );
    assert_ne!(
        after_replace,
        Lifecycle::Running,
        "an argv that cannot exec is not running"
    );
}

// ---- the defeat run ----------------------------------------------------------------------------

#[test]
fn defeat_a_synthetic_native_subject_with_no_launcher_receipt_is_refused() {
    let report = synthetic_native_report(SERVICE);
    // The synthetic subject carries every label a native run does.
    assert_eq!(report.subject.kind, ProviderKind::Native);
    assert_eq!(report.subject.evidence, EvidenceTier::Grant);
    let out = admit(&report, None);
    assert!(
        out.iter().any(|r| r.name() == "no-launcher-evidence"),
        "a Native subject with no fastenv-ns receipt is refused: {out:?}"
    );
    // A fixture subject is refused as not native, with or without a receipt.
    let fx = JournalFixture::new();
    let fixture = run_profile(&fx, SERVICE);
    let out = admit(&fixture, None);
    assert!(out.iter().any(|r| r.name() == "not-native"), "{out:?}");
    assert!(
        out.iter().any(|r| r.name() == "not-grant-evidence"),
        "{out:?}"
    );
}

#[test]
fn defeat_a_forged_receipt_naming_a_script_launcher_is_refused() {
    let dir = scratch("forged");
    let ns = dir.join("fastenv-ns");
    std::fs::write(
        &ns,
        "#!/bin/sh\n[ \"$1\" = features ] && echo 'barrier map-user nest-scope nest-narrow relay pinned-root' && exit 0\n[ \"$1\" = probe ] && echo ok && exit 0\nexit 2\n",
    )
    .unwrap();
    std::fs::set_permissions(&ns, std::fs::Permissions::from_mode(0o755)).unwrap();
    let forged = GrantEvidence {
        launcher: ns.clone(),
        launcher_sha256: format!("sha256:{}", "0".repeat(64)),
        features: "barrier map-user nest-scope nest-narrow relay pinned-root"
            .split(' ')
            .map(str::to_owned)
            .collect(),
        probe: "ok".into(),
        boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        kernel: std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        // SAFETY: geteuid cannot fail.
        uid: unsafe { libc::geteuid() },
    };
    // Observing the script itself is refused: it answers `probe ok` but is not a static launcher.
    let err = GrantEvidence::observe(&ns).expect_err("a script is not a launcher");
    assert_eq!(err.name(), "launcher", "{err}");
    let report = synthetic_native_report(SERVICE);
    let out = admit(&report, Some(&forged));
    assert!(
        out.iter().any(|r| r.name() == "launcher"),
        "a receipt naming a script launcher is refused: {out:?}"
    );
}

#[test]
fn defeat_a_tampered_receipt_or_a_swapped_subject_is_refused_at_grant_tier() {
    let Some(h) = start() else { return };
    let run = h.run(CORE_PROFILE);
    assert!(run.refusals().is_empty(), "{:?}", run.refusals());

    let tamper = |f: fn(&mut GrantEvidence)| {
        let mut e = run.evidence.clone();
        f(&mut e);
        admit(&run.report, Some(&e))
    };
    let field_of = |out: &[NativeRefusal], field: &str| {
        out.iter()
            .any(|r| matches!(r, NativeRefusal::ReceiptDiffers { field: f, .. } if *f == field))
    };
    let out = tamper(|e| e.launcher_sha256 = format!("sha256:{}", "f".repeat(64)));
    assert!(field_of(&out, "launcher_sha256"), "{out:?}");
    let out = tamper(|e| e.boot_id = "00000000-0000-0000-0000-000000000000".into());
    assert!(field_of(&out, "boot_id"), "{out:?}");
    let out = tamper(|e| e.kernel = "0.0.0-forged".into());
    assert!(field_of(&out, "kernel"), "{out:?}");
    assert!(
        out.iter().any(|r| r.name() == "subject-differs"),
        "the subject's kernel is not the forged receipt's: {out:?}"
    );
    let out = tamper(|e| e.probe = "refused 1 1".into());
    assert!(field_of(&out, "probe"), "{out:?}");

    // The real receipt does not lend its evidence to a synthetic subject from another provider.
    let mut swapped = synthetic_native_report(CORE_PROFILE);
    swapped.subject.provider = "hand-built".into();
    let out = admit(&swapped, Some(&run.evidence));
    assert!(out.iter().any(|r| r.name() == "wrong-provider"), "{out:?}");
}

// ---- the identity cases (feature `fastenv-native-service-case-bodies-identity`) -----------------

use std::sync::Mutex;

use fastenv::backend::{Backend, ImageRef};
use fastenv::conformance::cases_identity::{IdentityControl, PrincipalClient, PINNED_DIGEST};
use fastenv::conformance::Harness;
use fastenv::socket_grant::Grant;
use serde_json::Value;

const IDENTITY: [&str; 3] = [
    "grant-isolation",
    "authorization-enrolled-principals",
    "image-admission-at-native-and-ci-backends",
];
const WORKER: &str = "native-worker";

fn outcome<'r>(r: &'r Report, id: &str) -> &'r Outcome {
    &r.result(id).unwrap_or_else(|| panic!("{id} ran")).outcome
}

#[test]
fn the_identity_cases_run_against_the_native_provider_at_grant_tier() {
    let Some(h) = start() else { return };
    let report = run_profile(&h, WORKER);
    println!("{}", report.summary());
    assert!(report.validate().is_empty(), "{:?}", report.validate());
    for id in ["grant-isolation", "authorization-enrolled-principals"] {
        assert!(
            matches!(outcome(&report, id), Outcome::Asserted { assertions } if *assertions >= 10),
            "{id}: {:?}",
            outcome(&report, id)
        );
    }
    // This host has no authorized registry descriptor socket: the image case says exactly that,
    // after the gate's own checks held. It is never a pass.
    match outcome(&report, "image-admission-at-native-and-ci-backends") {
        Outcome::NotCovered { reason, .. } => {
            assert!(reason.contains("registry descriptor socket"), "{reason}");
            assert!(reason.contains("refused 4 unpinned images"), "{reason}");
            eprintln!("part of the test not run: image-admission-at-native-and-ci-backends server half: {reason}");
        }
        Outcome::Asserted { .. } => {}
        other => panic!("image admission: {other:?}"),
    }
    // native-service is not advertised: its positive cases report the refusal, never a pass.
    let service = run_profile(&h, SERVICE);
    for id in IDENTITY {
        assert!(
            matches!(outcome(&service, id), Outcome::RefusedUnsupported { missing } if missing == "profile:native-service"),
            "{id}: {:?}",
            outcome(&service, id)
        );
    }
}

#[test]
fn a_harness_with_no_second_principal_reports_the_identity_cases_not_covered() {
    let fx = JournalFixture::new().advertising(WORKER);
    let r = run_profile(&fx, WORKER);
    for id in IDENTITY {
        assert!(
            matches!(outcome(&r, id), Outcome::NotCovered { .. }),
            "{id}: {:?}",
            outcome(&r, id)
        );
    }
}

// ---- the defeat runs ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Defeat {
    /// Unenrolling a principal does nothing: an unenrolled principal is admitted.
    KeepEnrollment,
    /// Every principal's grant also holds every earlier grant: a job sees another grant's state.
    ShareGrants,
    /// An unpinned image is rewritten to the granted digest: an unpinned image is admitted.
    AdmitUnpinned,
}

/// The real Native harness with one mechanism removed from what the identity cases see.
struct Defeated<'a> {
    h: &'a NativeHarness,
    d: Defeat,
    union: Mutex<Grant>,
}

impl Harness for Defeated<'_> {
    fn subject(&self) -> Subject {
        self.h.subject()
    }
    fn backend(&self) -> &dyn Backend {
        self.h.backend()
    }
    fn workload(&self) -> Workload {
        self.h.workload()
    }
    fn identity(&self) -> Option<&dyn IdentityControl> {
        Some(self)
    }
}

struct Rewriting(Box<dyn PrincipalClient>);

impl PrincipalClient for Rewriting {
    fn name(&self) -> &str {
        self.0.name()
    }
    fn token(&self) -> &str {
        self.0.token()
    }
    fn send(&self, line: &Value) -> Result<Value, String> {
        let mut line = line.clone();
        if let Some(img) = line.pointer_mut("/body/spec/image") {
            let pinned = img
                .get("digest")
                .and_then(Value::as_str)
                .and_then(|d| d.strip_prefix("sha256:"))
                .is_some_and(|h| h.len() == 64);
            if !pinned {
                *img = serde_json::json!({"repository": "conformance/identity", "digest": PINNED_DIGEST});
            }
        }
        self.0.send(&line)
    }
}

impl IdentityControl for Defeated<'_> {
    fn principal(
        &self,
        principal: &str,
        grant: &Grant,
    ) -> Result<Box<dyn PrincipalClient>, String> {
        let mut grant = grant.clone();
        if self.d == Defeat::ShareGrants {
            let mut u = self.union.lock().unwrap();
            u.ops.extend(grant.ops.clone());
            u.deployments.extend(grant.deployments.clone());
            u.services.extend(grant.services.clone());
            u.images.extend(grant.images.clone());
            u.tiers.extend(grant.tiers.clone());
            u.profiles.extend(grant.profiles.clone());
            for (k, v) in &grant.ceilings {
                let c = u.ceilings.entry(k.clone()).or_insert(*v);
                *c = (*c).max(*v);
            }
            grant = u.clone();
        }
        let p = self.h.principal(principal, &grant)?;
        Ok(match self.d {
            Defeat::AdmitUnpinned => Box::new(Rewriting(p)),
            _ => p,
        })
    }
    fn unenroll(&self, principal: &str) {
        if self.d != Defeat::KeepEnrollment {
            self.h.unenroll(principal)
        }
    }
    fn send_from_harness(&self, line: &Value) -> Result<Value, String> {
        self.h.send_from_harness(line)
    }
    fn authorized_image(&self) -> Result<ImageRef, String> {
        self.h.authorized_image()
    }
}

fn defeated_outcome(h: &NativeHarness, d: Defeat, id: &str) -> Outcome {
    let dh = Defeated {
        h,
        d,
        union: Mutex::new(Grant::default()),
    };
    let r = run_profile(&dh, WORKER);
    let o = outcome(&r, id).clone();
    println!("defeat {id}: {o:?}");
    o
}

#[test]
fn defeat_an_unenrolled_principal_admitted_fails_the_authorization_case() {
    let Some(h) = start() else { return };
    match defeated_outcome(
        &h,
        Defeat::KeepEnrollment,
        "authorization-enrolled-principals",
    ) {
        Outcome::Failed { reason } => assert!(
            reason.contains("an unenrolled principal was admitted"),
            "{reason}"
        ),
        other => panic!("the defeat was not detected: {other:?}"),
    }
}

#[test]
fn defeat_a_job_seeing_another_grants_state_fails_the_grant_isolation_case() {
    let Some(h) = start() else { return };
    match defeated_outcome(&h, Defeat::ShareGrants, "grant-isolation") {
        Outcome::Failed { reason } => {
            assert!(
                reason.contains("was not refused as scope-denied"),
                "{reason}"
            )
        }
        other => panic!("the defeat was not detected: {other:?}"),
    }
}

#[test]
fn defeat_an_unpinned_image_admitted_fails_the_image_admission_case() {
    let Some(h) = start() else { return };
    match defeated_outcome(
        &h,
        Defeat::AdmitUnpinned,
        "image-admission-at-native-and-ci-backends",
    ) {
        Outcome::Failed { reason } => {
            assert!(reason.contains("an unpinned image"), "{reason}")
        }
        other => panic!("the defeat was not detected: {other:?}"),
    }
}
