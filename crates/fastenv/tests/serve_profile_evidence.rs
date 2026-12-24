//! The shipped `fastenv serve` advertises `native-service` from the profile evidence its operator file
//! names (feature `fastenv-serve-advertises-proven-profiles`).
//!
//! Canonical docs: "The native-service profile gate, as implemented" and the `fastenv serve` operator
//! file paragraph in `crates/fastenv/docs/service-seam.md`.
//!
//! REAL: the shipped `fastenv serve` binary on this host's delegated cgroup subtree, its real version 1
//! socket behind the socket grant gate and its real operator socket; the shipped `fastenv run-enrolled`
//! binary enrolling, by pid, a helper that is this test binary re-executed (the pattern of
//! `enroll_controller_worker_helper` in `enroll_controller.rs`). The helper reads its token file, asks the
//! server for `capabilities` over the version 1 socket (`WireBackend::connect_with_token`), and runs
//! `Capabilities::admit` on a `create` envelope for a native-service `ServiceSpec`: the check
//! `melt deploy plan` runs in its preflight. The evidence is the recorded run
//! `tests/native_service_profile.rs` writes under `FASTENV_PROFILE_EVIDENCE_DIR`, recorded on this host
//! with the launcher the operator file names. The server checks it with the real profile-evidence gate.
//!
//! What prints `not run:`. A host with no delegated cgroup subtree runs no `fastenv serve`. The tests that
//! need a passing run print `not run:` when no recorded run is found, or when the one found does not pass
//! the gate on this host and boot (a run is evidence only for the launcher and boot it was recorded on).
//!
//! - `the_shipped_serve_with_native_service_evidence_admits_a_native_service_spec_through_run_enrolled`
//! - `the_shipped_serve_without_evidence_refuses_a_native_service_spec_as_today`
//! - `defeat_the_shipped_serve_named_a_forged_run_refuses_to_start`
//! - `defeat_the_shipped_serve_named_a_run_of_another_launcher_refuses_to_start`
//! - `defeat_the_shipped_serve_named_a_run_missing_a_case_refuses_to_start`
//! - `defeat_an_unreadable_evidence_path_refuses_serve`
//!
//! Evidence tier: grant evidence from an unprotected developer host, advisory.

#[path = "support/fastenv_bin.rs"]
mod fastenv_bin;

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fastenv::backend::{Backend, Capabilities, Envelope, UnixTransport, WireBackend};
use fastenv::conformance::fixture::JournalFixture;
use fastenv::conformance::native::{GrantEvidence, NativeRun, PROVIDER};
use fastenv::conformance::{run_profile, EvidenceTier, HostInfo, ProviderKind, Report, Subject};
use fastenv::native_foundation::proven_profile;
use serde_json::{json, Value};

const SERVICE: &str = "native-service";
const WORKER: &str = "native-worker";
const DEPLOYER: &str = "melt-deploy";
const DEPLOYMENT: &str = "repro";
const SVC: &str = "s";

/// The tests here each start a `fastenv serve` on its own cgroup root, one at a time.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("fe-spe-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

/// Whether this host can run the shipped `fastenv serve` at all.
fn delegated(test: &str) -> bool {
    match fastenv::wire_serve::delegated_placement() {
        Ok(_) => true,
        Err(e) => {
            fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: {e}"));
            false
        }
    }
}

/// Where `native_service_profile` records its run: `FASTENV_PROFILE_EVIDENCE_DIR`, else its target tmpdir.
fn recorded_dir() -> PathBuf {
    match std::env::var_os("FASTENV_PROFILE_EVIDENCE_DIR") {
        Some(p) => PathBuf::from(p),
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
        .join("native-service-profile"),
    }
}

/// The newest recorded native-service run that passes the gate on this host now, with the launcher it
/// was recorded with. `None` prints `not run:` with the reason.
fn passing_run(test: &str) -> Option<(PathBuf, NativeRun)> {
    let dir = recorded_dir();
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(&format!("-{SERVICE}.native.json")))
        })
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    found.sort();
    let Some((_, path)) = found.pop() else {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: no recorded {SERVICE} run in {} (record one with \
             FASTENV_PROFILE_EVIDENCE_DIR=<dir> cargo test -p fastenv --test native_service_profile)",
            dir.display()));
        return None;
    };
    let run: NativeRun =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).expect("a recorded run");
    if let Err(e) = proven_profile(&run, Some(&run.evidence.launcher)) {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!(
                "{test}: the run at {} does not pass on this host and boot: {}",
                path.display(),
                e.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        );
        return None;
    }
    Some((path, run))
}

/// The operator file, as the reproduction wrote it: one deploy controller allowed both profiles.
fn operator_file(dir: &Path, tag: &str, launcher: &Path, evidence: Option<&Path>) -> PathBuf {
    let mut v = json!({
        "state_dir": dir.join("op"),
        "launcher": launcher,
        "cgroup_root": format!("fe-spe-{tag}-{}", std::process::id()),
        "controllers": {DEPLOYER: {
            "ops": ["capabilities", "status", "events", "logs", "operation", "create", "prepare",
                    "activate", "replace", "stop", "remove"],
            "deployments": [DEPLOYMENT], "services": [SVC],
            "profiles": [SERVICE, WORKER], "tiers": ["grant"],
        }},
    });
    if let Some(e) = evidence {
        v["profile_evidence"] = json!(e);
    }
    let f = dir.join("op.json");
    std::fs::write(&f, v.to_string()).unwrap();
    f
}

/// The reserved cgroup root a test's `fastenv serve` made, removed once it has stopped.
fn drop_cgroup_root(cfg: &Path) {
    let parsed =
        fastenv::wire_serve::OperatorConfig::parse(&std::fs::read_to_string(cfg).unwrap()).unwrap();
    if let Ok(p) = fastenv::wire_serve::placement_for(&parsed) {
        let _ = std::fs::remove_dir(&p.root);
    }
}

fn serve_command(cfg: &Path, v1: &Path) -> Command {
    let mut c = Command::new(fastenv_bin::path());
    c.arg("serve")
        .arg("--wire-config")
        .arg(cfg)
        .arg("--wire-socket")
        .arg(v1)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    c
}

/// A running `fastenv serve`, killed on drop.
struct Serve {
    child: Child,
    cfg: PathBuf,
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        drop_cgroup_root(&self.cfg);
    }
}

/// Start the shipped `fastenv serve` and wait for both of its sockets.
fn start_serve(dir: &Path, cfg: &Path) -> (Serve, PathBuf) {
    let v1 = dir.join("v1.sock");
    let child = serve_command(cfg, &v1).spawn().unwrap();
    let mut s = Serve {
        child,
        cfg: cfg.to_path_buf(),
    };
    let operator = dir.join("op").join("operator").join("operator.sock");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !(operator.exists() && v1.exists()) {
        if let Some(st) = s.child.try_wait().unwrap() {
            let mut err = String::new();
            let _ = s.child.stderr.take().unwrap().read_to_string(&mut err);
            panic!("fastenv serve exited {st}: {err}");
        }
        assert!(
            Instant::now() < deadline,
            "fastenv serve did not open its sockets"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Recovery marks the authority ready a moment after the sockets open.
    std::thread::sleep(Duration::from_millis(500));
    (s, v1)
}

/// Run the shipped `fastenv serve` that is expected to refuse to start. Returns its stderr.
fn serve_refuses(dir: &Path, cfg: &Path) -> String {
    let v1 = dir.join("v1.sock");
    let mut child = serve_command(cfg, &v1).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            drop_cgroup_root(cfg);
            panic!("fastenv serve started on refused evidence");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut err = String::new();
    let _ = child.stderr.take().unwrap().read_to_string(&mut err);
    drop_cgroup_root(cfg);
    println!("fastenv serve exited {status}: {err}");
    assert!(!status.success(), "fastenv serve exited 0: {err}");
    assert!(!v1.exists(), "the version 1 socket was bound");
    assert!(
        !dir.join("op")
            .join("operator")
            .join("operator.sock")
            .exists(),
        "the operator socket was bound"
    );
    err
}

// ---- the helper `fastenv run-enrolled` runs -------------------------------------------------

/// A native-service spec the server admits whole once it advertises the profile: no readiness probe,
/// no disk bound, no endpoint, credentials `none`, the grant tier.
fn native_service_create() -> Envelope {
    serde_json::from_value(json!({
        "protocol": 1,
        "session": "00000000-0000-4000-8000-000000000001",
        "request": "00000000-0000-4000-8000-000000000002",
        "scope": {"deployment_id": DEPLOYMENT, "service_id": SVC},
        "body": {"op": "create", "spec": {
            "image": {"repository": "registry.example/s", "digest": format!("sha256:{}", "0".repeat(63) + "1")},
            "command": ["/s"],
            "env": {}, "network": {"egress": [], "ingress": []},
            "limits": {"memory_bytes": 256u64 << 20, "cpus": 0.5, "pids": 64, "disk_bytes": null,
                       "wall_clock_secs": 0},
            "tier": "grant", "profile": SERVICE,
            "credentials": {"mode": "none"}, "volumes": [], "files": [], "readiness": null,
        }},
    }))
    .expect("the create envelope")
}

/// What `melt deploy plan`'s preflight does, as the enrolled command: read the token, ask the server
/// for its capabilities, admit a native-service `create`. The verdict goes to the report file.
#[test]
fn serve_profile_evidence_admit_helper() {
    let (Ok(v1), Ok(token_file), Ok(report)) = (
        std::env::var("FASTENV_SPE_V1"),
        std::env::var("FASTENV_SPE_TOKEN"),
        std::env::var("FASTENV_SPE_REPORT"),
    ) else {
        return;
    };
    let token = std::fs::read_to_string(&token_file).expect("the token file is there");
    let t = UnixTransport::connect(Path::new(&v1)).expect("connect");
    let backend =
        WireBackend::connect_with_token(t, &[1], token.trim()).expect("capabilities hello");
    let caps: Capabilities = backend.capabilities().expect("capabilities");
    let admit = match caps.admit(&native_service_create()) {
        Ok(()) => json!("ok"),
        Err(r) => json!({"field": r.field, "reason": r.reason, "missing": r.missing_capability}),
    };
    std::fs::write(
        &report,
        json!({"profiles": caps.profiles, "admit": admit}).to_string(),
    )
    .unwrap();
}

/// Run the helper under the shipped `fastenv run-enrolled` and read its report.
fn run_enrolled_admit(dir: &Path, cfg: &Path, v1: &Path) -> Value {
    let token = dir.join("token");
    let report = dir.join("report.json");
    let o = Command::new(fastenv_bin::path())
        .arg("run-enrolled")
        .arg("--wire-config")
        .arg(cfg)
        .args(["--principal", DEPLOYER])
        .arg("--out")
        .arg(&token)
        .arg("--")
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "serve_profile_evidence_admit_helper",
            "--nocapture",
        ])
        .env("FASTENV_SPE_V1", v1)
        .env("FASTENV_SPE_TOKEN", &token)
        .env("FASTENV_SPE_REPORT", &report)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "run-enrolled: {}\n{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    let v: Value = serde_json::from_str(
        &std::fs::read_to_string(&report)
            .unwrap_or_else(|e| panic!("the helper wrote no report: {e}")),
    )
    .unwrap();
    println!("run-enrolled helper: {v}");
    v
}

fn profiles(v: &Value) -> Vec<String> {
    serde_json::from_value(v["profiles"].clone()).unwrap()
}

// ---- the tests --------------------------------------------------------------------------------

#[test]
fn the_shipped_serve_with_native_service_evidence_admits_a_native_service_spec_through_run_enrolled(
) {
    let test = "the_shipped_serve_with_native_service_evidence_admits_a_native_service_spec_through_run_enrolled";
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    if !delegated(test) {
        return;
    }
    let Some((path, run)) = passing_run(test) else {
        return;
    };
    let dir = private_dir("admit");
    let cfg = operator_file(dir.path(), "admit", &run.evidence.launcher, Some(&path));
    let (_serve, v1) = start_serve(dir.path(), &cfg);
    let v = run_enrolled_admit(dir.path(), &cfg, &v1);
    assert_eq!(
        profiles(&v),
        vec![WORKER.to_owned(), SERVICE.to_owned()],
        "{v}"
    );
    assert_eq!(v["admit"], json!("ok"), "{v}");
    println!("ran: {test} with evidence {}", path.display());
}

#[test]
fn the_shipped_serve_without_evidence_refuses_a_native_service_spec_as_today() {
    let test = "the_shipped_serve_without_evidence_refuses_a_native_service_spec_as_today";
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    if !delegated(test) {
        return;
    }
    let dir = private_dir("plain");
    let cfg = operator_file(
        dir.path(),
        "plain",
        Path::new(fastenv::grant::GRANT_PATH),
        None,
    );
    let (_serve, v1) = start_serve(dir.path(), &cfg);
    let v = run_enrolled_admit(dir.path(), &cfg, &v1);
    assert_eq!(profiles(&v), vec![WORKER.to_owned()], "{v}");
    assert_eq!(v["admit"]["field"], json!("profile"), "{v}");
    assert_eq!(
        v["admit"]["missing"],
        json!(format!("profile:{SERVICE}")),
        "{v}"
    );
    println!("ran: {test}");
}

/// A hand-built native-service run: a fixture's results under a synthetic `Native` subject and a receipt
/// naming the real launcher path that it never came from.
fn forged_run(launcher: &Path) -> NativeRun {
    let r = run_profile(&JournalFixture::new(), SERVICE);
    let subject = Subject {
        provider: PROVIDER.to_owned(),
        kind: ProviderKind::Native,
        tier_label: "grant".to_owned(),
        evidence: EvidenceTier::Grant,
        backend_version: 1,
        protected: false,
        host: HostInfo::observe(),
    };
    NativeRun {
        report: Report::assemble(SERVICE, subject, r.capabilities, r.results, r.method),
        evidence: GrantEvidence {
            launcher: launcher.to_path_buf(),
            launcher_sha256: format!("sha256:{}", "0".repeat(64)),
            features: vec!["barrier".into(), "relay".into(), "pinned-root".into()],
            probe: "ok".into(),
            boot_id: "forged".into(),
            kernel: HostInfo::observe().kernel,
            uid: HostInfo::observe().uid,
        },
    }
}

#[test]
fn defeat_the_shipped_serve_named_a_forged_run_refuses_to_start() {
    let test = "defeat_the_shipped_serve_named_a_forged_run_refuses_to_start";
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    if !delegated(test) {
        return;
    }
    let dir = private_dir("forged");
    let launcher = PathBuf::from(fastenv::grant::GRANT_PATH);
    let evidence = dir.path().join("forged.native.json");
    std::fs::write(
        &evidence,
        serde_json::to_string(&forged_run(&launcher)).unwrap(),
    )
    .unwrap();
    let cfg = operator_file(dir.path(), "forged", &launcher, Some(&evidence));
    let err = serve_refuses(dir.path(), &cfg);
    for want in ["profile-evidence", SERVICE, "receipt"] {
        assert!(err.contains(want), "stderr names {want}: {err}");
    }
    println!("ran: {test}");
}

#[test]
fn defeat_the_shipped_serve_named_a_run_of_another_launcher_refuses_to_start() {
    let test = "defeat_the_shipped_serve_named_a_run_of_another_launcher_refuses_to_start";
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    if !delegated(test) {
        return;
    }
    let Some((path, run)) = passing_run(test) else {
        return;
    };
    let dir = private_dir("other");
    // The same launcher binary at another path: the receipt is for the path the run was recorded with.
    let other = dir.path().join("fastenv-ns");
    std::fs::copy(&run.evidence.launcher, &other).unwrap();
    let cfg = operator_file(dir.path(), "other", &other, Some(&path));
    let err = serve_refuses(dir.path(), &cfg);
    for want in ["profile-evidence", "launcher-differs"] {
        assert!(err.contains(want), "stderr names {want}: {err}");
    }
    println!("ran: {test}");
}

#[test]
fn defeat_the_shipped_serve_named_a_run_missing_a_case_refuses_to_start() {
    let test = "defeat_the_shipped_serve_named_a_run_missing_a_case_refuses_to_start";
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    if !delegated(test) {
        return;
    }
    let Some((_, run)) = passing_run(test) else {
        return;
    };
    let dropped = "readiness-health-and-ingress";
    let r = &run.report;
    let short = NativeRun {
        report: Report::assemble(
            &r.profile,
            r.subject.clone(),
            r.capabilities.clone(),
            r.results
                .iter()
                .filter(|c| c.id != dropped)
                .cloned()
                .collect(),
            r.method.clone(),
        ),
        evidence: run.evidence.clone(),
    };
    let dir = private_dir("short");
    let evidence = dir.path().join("short.native.json");
    std::fs::write(&evidence, serde_json::to_string(&short).unwrap()).unwrap();
    let cfg = operator_file(dir.path(), "short", &run.evidence.launcher, Some(&evidence));
    let err = serve_refuses(dir.path(), &cfg);
    for want in ["profile-evidence", "case-not-executed", dropped] {
        assert!(err.contains(want), "stderr names {want}: {err}");
    }
    println!("ran: {test}");
}

#[test]
fn defeat_an_unreadable_evidence_path_refuses_serve() {
    let test = "defeat_an_unreadable_evidence_path_refuses_serve";
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner());
    if !delegated(test) {
        return;
    }
    let dir = private_dir("absent");
    let cfg = operator_file(
        dir.path(),
        "absent",
        Path::new(fastenv::grant::GRANT_PATH),
        Some(&dir.path().join("absent.native.json")),
    );
    let err = serve_refuses(dir.path(), &cfg);
    for want in ["profile-evidence", "unreadable"] {
        assert!(err.contains(want), "stderr names {want}: {err}");
    }
    println!("ran: {test}");
}
