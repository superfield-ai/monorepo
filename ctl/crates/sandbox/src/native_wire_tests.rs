//! Tests for the fastenv wire adapter. Advisory evidence: the server is a fixture that speaks the documented
//! version 1 frames over a real unix socket and runs the job's command as a real child process on the host. No
//! containment, namespace, cgroup, registry or toolchain image is involved. The grant-host case runs the installed
//! launcher for real under `FASTENV_HOST_GRANT=1`. What is not observed is listed in
//! `docs/technical/ci-sandbox-backends.md`, "The native fastenv backend".

use super::*;
use crate::native_ci::{
    run_native_ci_job, test_keys, Defeat, EvidenceTier, NativeApproval, NativeCiOutcome,
    NativeCiRequest, NativeGrant, NativeMount, NativeReceipt, RunEnv, DEFEAT, NATIVE_CI_PROFILE,
};
use std::collections::HashMap;
use std::num::NonZeroU64;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";
const TOKEN: &str = "fgt1.test-token";
static NEXT: AtomicU32 = AtomicU32::new(0);

// ---- the fixture server -----------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum FxReceipt {
    Good,
    Forged,
    /// A receipt object with fields missing.
    Partial,
}

struct Svc {
    spec: Value,
    incarnation: Option<String>,
    child: Option<Child>,
    lifecycle: String,
    exit: Value,
}

struct Fx {
    attest: bool,
    volumes: bool,
    wrong_activate_digest: bool,
    receipt: FxReceipt,
    sha: String,
    epoch: u64,
    services: HashMap<String, Svc>,
    replies: HashMap<String, Value>,
    creates: u32,
    activations: u32,
    incarnations: u32,
}

struct Server {
    dir: PathBuf,
    path: PathBuf,
    state: Arc<Mutex<Fx>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let mut s = self.state.lock().unwrap();
        for svc in s.services.values_mut() {
            if let Some(c) = svc.child.as_mut() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn unique(tag: &str) -> String {
    format!(
        "{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    )
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(unique(tag));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn ok(result: Value) -> Value {
    json!({"ok": true, "result": result})
}

fn refused(field: &str, reason: &str) -> Value {
    json!({"ok": false, "error": {"kind": "refused", "message": reason,
        "refusal": {"field": field, "reason": reason, "missing": Value::Null}}})
}

fn fx_caps(fx: &Fx) -> Value {
    let mut ops = vec!["create", "prepare", "activate", "stop", "remove"];
    if fx.attest {
        ops.push("attest");
    }
    json!({
        "provider": "fixture", "backend_version": 1, "protocol_versions": [1],
        "tiers": ["grant"], "profiles": [NATIVE_CI_PROFILE], "credential_modes": ["none"],
        "operations": ops, "egress_endpoints": ["registry"], "disk": "hard",
        "durable_operations": true, "generations": true, "events": true, "logs": false,
        "volumes": fx.volumes,
        "bounds": {"max_frame_bytes": MAX_FRAME_BYTES, "max_stream_buffer": 65536},
    })
}

fn exit_of(child: &mut Child) -> Option<Value> {
    child.try_wait().ok().flatten().map(|st| match st.code() {
        Some(c) => json!({"code": c}),
        None => json!({"signal": st.signal().unwrap_or(0)}),
    })
}

fn handle(fx: &mut Fx, line: &str) -> Value {
    let v: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => {
            return json!({"ok": false, "error": {"kind": "bad_request", "message": "not json"}})
        }
    };
    if v.get("token").and_then(Value::as_str) != Some(TOKEN) {
        return refused("token", "token-missing");
    }
    if v.get("hello").is_some() {
        return ok(json!({"version": 1, "capabilities": fx_caps(fx)}));
    }
    match v.get("query").and_then(Value::as_str) {
        Some("snapshot") => {
            let scope = v["scope"].clone();
            let sid = scope["service_id"].as_str().unwrap_or("").to_string();
            let mut services = Vec::new();
            if let Some(svc) = fx.services.get_mut(&sid) {
                if let Some(c) = svc.child.as_mut() {
                    if let Some(e) = exit_of(c) {
                        svc.exit = e;
                        svc.lifecycle = "exited".into();
                    }
                }
                services.push(json!({
                    "scope": scope, "generation": 1, "incarnation": svc.incarnation,
                    "lifecycle": svc.lifecycle, "health": "unobserved",
                    "exit": svc.exit, "note": Value::Null,
                }));
            }
            return ok(json!({"revision": 1, "cursor": 1, "services": services}));
        }
        Some("attest") => {
            let inc = v["incarnation"].as_str().unwrap_or("");
            let Some(svc) = fx
                .services
                .values()
                .find(|s| s.incarnation.as_deref() == Some(inc))
            else {
                return json!({"ok": false, "error": {"kind": "not_found", "message": "no such incarnation"}});
            };
            let Some(code) = svc.exit.get("code").and_then(Value::as_i64) else {
                return ok(json!({"receipt": Value::Null}));
            };
            let profile = svc.spec["profile"].as_str().unwrap_or("");
            let digest = svc.spec["image"]["digest"].as_str().unwrap_or("");
            let r = NativeReceipt::seal(&fx.sha, inc, profile, digest, fx.epoch, code as i32);
            if fx.receipt == FxReceipt::Partial {
                return ok(json!({"receipt": {"version": 1, "exit_code": code}}));
            }
            let r = match fx.receipt {
                FxReceipt::Good => r.signed_by(test_keys::KEY_ID, test_keys::provider_pair()),
                FxReceipt::Forged => r.signed_by(test_keys::KEY_ID, test_keys::stranger_pair()),
                FxReceipt::Partial => unreachable!("answered above"),
            };
            return ok(json!({"receipt": serde_json::from_slice::<Value>(&r.to_bytes()).unwrap()}));
        }
        _ => {}
    }
    // A mutation. The request id names the operation: a repeat is answered from the record.
    let request = v["request"].as_str().unwrap_or("").to_string();
    let digest = body_digest(&v["scope"], &v["incarnation"], &v["body"]);
    if let Some(prev) = fx.replies.get(&request) {
        return prev.clone();
    }
    let sid = v["scope"]["service_id"].as_str().unwrap_or("").to_string();
    let result = match v["body"]["op"].as_str() {
        Some("create") => {
            fx.creates += 1;
            fx.services.insert(
                sid,
                Svc {
                    spec: v["body"]["spec"].clone(),
                    incarnation: None,
                    child: None,
                    lifecycle: "created".into(),
                    exit: Value::Null,
                },
            );
            json!({"generation": 1})
        }
        Some("prepare") => {
            // The real server's rule (`quota::admission::workload_request`): every bound present, finite and
            // above zero, or the workload is refused as `unbounded-limit`, naming the field.
            if let Some(svc) = fx.services.get(&sid) {
                let l = &svc.spec["limits"];
                for key in ["memory_bytes", "cpus", "pids", "disk_bytes"] {
                    if !l[key].as_f64().is_some_and(|n| n.is_finite() && n > 0.0) {
                        return refused(
                            &format!("limits.{key}"),
                            "unbounded-limit: a workload must declare a limit above zero",
                        );
                    }
                }
            }
            fx.incarnations += 1;
            let inc = format!("00000000-0000-0000-0000-{:012}", fx.incarnations);
            let Some(svc) = fx.services.get_mut(&sid) else {
                return refused("scope", "no such service");
            };
            svc.incarnation = Some(inc.clone());
            svc.lifecycle = "prepared".into();
            json!({"incarnation": inc, "generation": 1, "pid": 0})
        }
        Some("activate") => {
            fx.activations += 1;
            let Some(svc) = fx.services.get_mut(&sid) else {
                return refused("scope", "no such service");
            };
            let argv: Vec<String> = svc.spec["command"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap().to_string())
                .collect();
            let child = Command::new(&argv[0])
                .args(&argv[1..])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("the fixture starts the job's command");
            svc.child = Some(child);
            svc.lifecycle = "running".into();
            json!({"incarnation": svc.incarnation, "pid": 0})
        }
        Some("stop") => {
            let Some(svc) = fx.services.get_mut(&sid) else {
                return refused("scope", "no such service");
            };
            if svc.incarnation.as_deref() != v["incarnation"].as_str() {
                return refused("incarnation", "incarnation-state");
            }
            if let Some(c) = svc.child.as_mut() {
                if exit_of(c).is_none() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                svc.exit = exit_of(c).unwrap_or(Value::Null);
            }
            svc.lifecycle = "exited".into();
            json!({"incarnation": svc.incarnation, "exit": svc.exit})
        }
        other => return refused("op", &format!("fixture serves no {other:?}")),
    };
    let shown_digest = if fx.wrong_activate_digest && v["body"]["op"] == "activate" {
        "sha256:deadbeef".to_string()
    } else {
        digest
    };
    let reply = ok(json!({
        "request": request, "digest": shown_digest, "state": "succeeded", "result": result,
    }));
    fx.replies.insert(request, reply.clone());
    reply
}

fn serve(attest: bool, volumes: bool) -> Server {
    let dir = scratch("wire");
    let path = dir.join("fastenv.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let state = Arc::new(Mutex::new(Fx {
        attest,
        volumes,
        wrong_activate_digest: false,
        receipt: FxReceipt::Good,
        sha: "abc123".into(),
        epoch: 1,
        services: HashMap::new(),
        replies: HashMap::new(),
        creates: 0,
        activations: 0,
        incarnations: 0,
    }));
    let shared = state.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { return };
            let shared = shared.clone();
            std::thread::spawn(move || {
                let mut w = conn.try_clone().unwrap();
                for line in BufReader::new(conn).lines() {
                    let Ok(line) = line else { return };
                    let reply = handle(&mut shared.lock().unwrap(), &line);
                    if writeln!(w, "{reply}").is_err() {
                        return;
                    }
                }
            });
        }
    });
    Server { dir, path, state }
}

fn host(server: &Server) -> WireHost<UnixLines> {
    WireHost::connect(
        UnixLines::connect(&server.path).unwrap(),
        TOKEN,
        vec!["barrier".into(), "map-user".into()],
        WireScope {
            deployment_id: "monorepo".into(),
        },
    )
    .unwrap()
}

// ---- requests and runs ------------------------------------------------------

fn request(command: &str) -> NativeCiRequest {
    NativeCiRequest {
        sha: "abc123".into(),
        grant: NativeGrant {
            principal: "ci-user".into(),
            domain: "monorepo".into(),
        },
        controller_epoch: NonZeroU64::new(1).unwrap(),
        image_digest: DIGEST.into(),
        image_repository: "registry.example/ci".into(),
        command: vec!["/bin/sh".into(), "-c".into(), command.into()],
        env: vec![("HOME".into(), "/scratch".into())],
        profile: NATIVE_CI_PROFILE.into(),
        mounts: vec![NativeMount {
            volume: "workspace".into(),
            path: "/workspace".into(),
            read_only: false,
        }],
        egress: vec!["registry".into()],
        uid: 1003,
        gid: 1003,
        memory_bytes: 4 << 30,
        storage_bytes: 8 << 30,
        pids: Some(512),
        wall_clock_secs: 30,
        nested_containers: false,
    }
}

fn approval() -> NativeApproval {
    NativeApproval {
        mounts: vec![NativeMount {
            volume: "workspace".into(),
            path: "/workspace".into(),
            read_only: false,
        }],
        endpoints: vec!["registry".into()],
        provider_key: Some(test_keys::provider_key()),
    }
}

/// An approval with no provider key enrolled: the operator asked for no attestation.
fn approval_unattested() -> NativeApproval {
    NativeApproval {
        provider_key: None,
        ..approval()
    }
}

fn run_with(
    approval: &NativeApproval,
    host: &WireHost<UnixLines>,
    req: &NativeCiRequest,
) -> NativeCiOutcome {
    let now = now_secs;
    let pause = || std::thread::sleep(Duration::from_millis(20));
    run_native_ci_job(
        host,
        req,
        approval,
        &RunEnv {
            now_secs: &now,
            pause: &pause,
            cancelled: &never,
        },
    )
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn run_real(
    host: &WireHost<UnixLines>,
    req: &NativeCiRequest,
    cancel: &dyn Fn() -> bool,
) -> NativeCiOutcome {
    let now = now_secs;
    let pause = || std::thread::sleep(Duration::from_millis(20));
    run_native_ci_job(
        host,
        req,
        &approval(),
        &RunEnv {
            now_secs: &now,
            pause: &pause,
            cancelled: cancel,
        },
    )
}

fn never() -> bool {
    false
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {what}");
}

struct DefeatGuard;
impl DefeatGuard {
    fn set(d: Defeat) -> DefeatGuard {
        DEFEAT.with(|c| c.set(d));
        DefeatGuard
    }
}
impl Drop for DefeatGuard {
    fn drop(&mut self) {
        DEFEAT.with(|c| c.set(Defeat::None));
    }
}

// ---- frames -----------------------------------------------------------------

/// The digest of a known request, computed once by hand with the server's algorithm (sorted keys, no whitespace,
/// SHA-256 over the text below), so the adapter and the fixture cannot agree on a wrong form.
#[test]
fn the_body_digest_matches_a_hand_computed_vector() {
    let text = r#"{"body":{"op":"prepare"},"expected_generation":null,"incarnation":null,"scope":{"deployment_id":"d","service_id":"s"}}"#;
    let want = {
        let d = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
        format!("sha256:{}", crate::native_ci::hex(d.as_ref()))
    };
    let got = body_digest(
        &json!({"service_id": "s", "deployment_id": "d"}),
        &Value::Null,
        &json!({"op": "prepare"}),
    );
    assert_eq!(got, want);
    assert_eq!(
        got, "sha256:73cdd330c999527ec7c1b5211e1601800f20a2aa928bb4091df15acb1c14bd9d",
        "update the literal from `printf %s '{text}' | sha256sum` if the frame changes on purpose"
    );
}

#[test]
fn ids_are_labels_and_uuids_derived_from_the_job() {
    assert_eq!(label("a b/c"), "a_b_c");
    assert_eq!(label(""), "_");
    assert_eq!(label(&"x".repeat(80)).len(), 64);
    let u = derived_uuid(&["x", "y"]);
    assert_eq!(u, derived_uuid(&["x", "y"]));
    assert_ne!(u, derived_uuid(&["x", "z"]));
    let parts: Vec<usize> = u.split('-').map(str::len).collect();
    assert_eq!(parts, vec![8, 4, 4, 4, 12]);
}

#[test]
fn a_wrong_token_is_refused_by_name_and_nothing_is_negotiated() {
    let s = serve(true, true);
    let err = WireHost::connect(
        UnixLines::connect(&s.path).unwrap(),
        "wrong",
        vec![],
        WireScope {
            deployment_id: "d".into(),
        },
    )
    .err()
    .unwrap();
    assert!(
        matches!(&err, HostError::Unsupported { field, .. } if field == "token"),
        "{err:?}"
    );
}

// ---- real jobs through the adapter ------------------------------------------

#[test]
fn a_real_zero_exit_is_green_with_an_authenticated_receipt() {
    let s = serve(true, true);
    let h = host(&s);
    let out = run_real(&h, &request("exit 0 # ok"), &never);
    let NativeCiOutcome::Passed(e) = &out else {
        panic!("{out:?}")
    };
    assert_eq!((e.exit_code, e.sha.as_str()), (0, "abc123"));
    let fx = s.state.lock().unwrap();
    assert_eq!((fx.creates, fx.activations), (1, 1));
}

#[test]
fn a_real_nonzero_exit_is_failed_with_its_code() {
    let s = serve(true, true);
    let out = run_real(&host(&s), &request("exit 3 # fails"), &never);
    assert!(
        matches!(&out, NativeCiOutcome::Failed { code: 3, .. }),
        "{out:?}"
    );
    assert!(!out.is_green());
}

#[test]
fn a_service_killed_from_outside_is_killed_never_green() {
    let s = serve(true, true);
    let marker = unique("killed-service");
    let req = request(&format!("sleep 30 # {marker}"));
    let m = marker.clone();
    let killer = std::thread::spawn(move || {
        wait_for("the job process", || !process_inventory(&m).is_empty());
        for p in process_inventory(&m) {
            let _ = Command::new("kill")
                .args(["-9", &p.pid.to_string()])
                .status();
        }
    });
    let out = run_real(&host(&s), &req, &never);
    killer.join().unwrap();
    assert!(
        matches!(&out, NativeCiOutcome::Killed { signal: 9 }),
        "{out:?}"
    );
    assert!(!out.is_green());
}

/// Cancellation reaches a real process through the wire `stop`. The inventory is real: it reads `/proc` before
/// the run, while the job lives and after the cancel.
#[test]
fn cancel_stops_the_real_process_and_the_inventory_shows_it_gone() {
    let s = serve(true, true);
    let marker = unique("cancelled-job");
    let req = request(&format!("sleep 30 # {marker}"));
    assert!(process_inventory(&marker).is_empty(), "nothing before");
    let during = AtomicBool::new(false);
    let cancel = || {
        if !process_inventory(&marker).is_empty() {
            during.store(true, Ordering::SeqCst);
            return true;
        }
        false
    };
    let out = run_real(&host(&s), &req, &cancel);
    assert_eq!(
        out,
        NativeCiOutcome::Cancelled {
            started: true,
            stopped: true
        }
    );
    assert!(
        during.load(Ordering::SeqCst),
        "the job process was seen alive"
    );
    wait_for("the job process to be gone", || {
        process_inventory(&marker).is_empty()
    });
}

#[test]
fn the_deadline_stops_a_real_process() {
    let s = serve(true, true);
    let marker = unique("deadline-job");
    let mut req = request(&format!("sleep 30 # {marker}"));
    req.wall_clock_secs = 1;
    let out = run_real(&host(&s), &req, &never);
    // The server records the signal exit of the stop, and the runner reports an exit seen while stopping as it
    // happened (`the_deadline_stops_the_exact_incarnation_and_reports_whether_it_ended`). Never green.
    assert_eq!(out, NativeCiOutcome::Killed { signal: 9 });
    assert!(!out.is_green());
    wait_for("the job process to be gone", || {
        process_inventory(&marker).is_empty()
    });
}

#[test]
fn cancel_at_startup_sends_nothing_to_the_server() {
    let s = serve(true, true);
    let out = run_real(&host(&s), &request("exit 0"), &|| true);
    assert_eq!(
        out,
        NativeCiOutcome::Cancelled {
            started: false,
            stopped: true
        }
    );
    assert_eq!(s.state.lock().unwrap().creates, 0);
}

/// A restarted controller opens a new connection and sends the same ids. The server answers from its record.
/// The controller is a dropped connection here, not a killed process (see the design document).
#[test]
fn a_restarted_controller_resends_the_same_ids_and_nothing_starts_twice() {
    let s = serve(true, true);
    let marker = unique("restart-job");
    let req = request(&format!("sleep 30 # {marker}"));
    let id = req.job_id();
    let first = host(&s).start(&id, &req).unwrap();
    let second = host(&s).start(&id, &req).unwrap();
    assert_eq!(first, second);
    {
        let fx = s.state.lock().unwrap();
        assert_eq!((fx.creates, fx.activations, fx.incarnations), (1, 1, 1));
    }
    assert!(!process_inventory(&marker).is_empty());
    host(&s).stop(&id, &first, 1).unwrap();
    wait_for("the job process to be gone", || {
        process_inventory(&marker).is_empty()
    });
}

// ---- receipts over the wire -------------------------------------------------

#[test]
fn a_receipt_forged_by_a_stranger_over_the_wire_is_never_green() {
    let s = serve(true, true);
    s.state.lock().unwrap().receipt = FxReceipt::Forged;
    let out = run_real(&host(&s), &request("exit 0 # forged"), &never);
    assert!(
        matches!(&out, NativeCiOutcome::Unknown(m) if m.contains("signature")),
        "{out:?}"
    );
}

/// Defeat run: with the signature check off the forged receipt is green, which is the false green the
/// authentication exists to catch.
#[test]
fn defeat_run_a_forged_provider_signature_over_the_wire_turns_green_without_the_check() {
    let s = serve(true, true);
    s.state.lock().unwrap().receipt = FxReceipt::Forged;
    assert!(!run_real(&host(&s), &request("exit 0 # d1"), &never).is_green());
    let g = DefeatGuard::set(Defeat::AcceptAnySignature);
    let s2 = serve(true, true);
    s2.state.lock().unwrap().receipt = FxReceipt::Forged;
    let falsely = run_real(&host(&s2), &request("exit 0 # d2"), &never);
    drop(g);
    assert!(falsely.is_green(), "{falsely:?}");
}

#[test]
fn a_server_that_serves_no_attest_can_never_make_a_run_green() {
    let s = serve(false, true);
    let out = run_real(&host(&s), &request("exit 0 # noattest"), &never);
    assert!(matches!(out, NativeCiOutcome::Unknown(_)), "{out:?}");
    assert!(!out.is_green());
}

// ---- limits against the server's bound rule ----------------------------------------------------------------

/// The request the golden spec file `tests/fixtures/native_ci_job_spec.json` is made from. fastenv's
/// `wire_agent_job.rs` reads the same file and drives it through create and prepare on the real in-process server.
fn golden_request() -> NativeCiRequest {
    NativeCiRequest {
        image_digest: format!("sha256:{}", "e".repeat(64)),
        command: vec!["/bin/sh".into(), "-c".into(), "exec sleep 600".into()],
        env: vec![],
        mounts: vec![],
        egress: vec![],
        ..request("unused")
    }
}

#[test]
fn the_job_spec_is_the_golden_file_the_real_server_test_drives() {
    let s = serve(true, true);
    let spec = host(&s).spec(&golden_request());
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/native_ci_job_spec.json");
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        spec, golden,
        "ctl's job spec drifted from the file the real server accepts at prepare; update both on purpose"
    );
}

#[test]
fn every_limit_ctl_sends_is_bounded_even_when_the_request_names_no_pids() {
    let mut r = request("unused");
    r.pids = None;
    let l = limits_of(&r);
    for key in [
        "memory_bytes",
        "cpus",
        "pids",
        "disk_bytes",
        "wall_clock_secs",
    ] {
        assert!(l[key].as_f64().is_some_and(|n| n > 0.0), "{key}: {l}");
    }
    assert_eq!(l["cpus"], json!(JOB_CPUS));
}

#[test]
fn a_job_with_bounded_limits_is_accepted_at_prepare() {
    let s = serve(true, true);
    let out = run_real(&host(&s), &request("exit 0 # bounded"), &never);
    assert!(out.is_green(), "{out:?}");
}

/// Defeat run: the old spec, `limits.cpus: null`, is refused at prepare by field name.
#[test]
fn defeat_run_limits_cpus_null_is_refused_at_prepare_by_name() {
    let s = serve(true, true);
    let h = host(&s);
    let mut spec = h.spec(&request("exit 0 # nullcpus"));
    spec["limits"]["cpus"] = Value::Null;
    h.submit(
        "nullcpus",
        "create",
        None,
        json!({"op": "create", "spec": spec}),
    )
    .expect("create is recorded");
    let err = h
        .submit("nullcpus", "prepare", None, json!({"op": "prepare"}))
        .unwrap_err();
    assert!(
        matches!(&err, HostError::Unsupported { field, reason }
            if field == "limits.cpus" && reason.contains("unbounded-limit")),
        "{err:?}"
    );
}

// ---- an unattested run is advisory ---------------------------------------------------------------------------

fn tier_of(o: &NativeCiOutcome) -> EvidenceTier {
    match o {
        NativeCiOutcome::Passed(e) | NativeCiOutcome::Failed { evidence: e, .. } => e.tier,
        other => panic!("no evidence: {other:?}"),
    }
}

#[test]
fn a_server_with_no_attest_and_no_enrolled_key_gives_advisory_evidence_never_protected() {
    let s = serve(false, true);
    let out = run_with(&approval_unattested(), &host(&s), &request("exit 0 # adv"));
    assert!(out.is_green(), "{out:?}");
    assert_eq!(tier_of(&out), EvidenceTier::Advisory);
    assert_eq!(tier_of(&out).label(), "advisory");
    assert!(!format!("{out:?}").to_lowercase().contains("protected"));
    let failed = run_with(&approval_unattested(), &host(&s), &request("exit 3 # adv"));
    assert!(
        matches!(&failed, NativeCiOutcome::Failed { code: 3, .. }),
        "{failed:?}"
    );
    assert_eq!(tier_of(&failed), EvidenceTier::Advisory);
}

/// Defeat run: with the label forced, an unattested job claims the stronger tier, and the tier assertion above
/// would fail.
#[test]
fn defeat_run_labelling_an_unattested_job_attested_fails_the_tier_test() {
    let g = DefeatGuard::set(Defeat::LabelUnattestedAttested);
    let s = serve(false, true);
    let out = run_with(&approval_unattested(), &host(&s), &request("exit 0 # lab"));
    drop(g);
    assert_ne!(tier_of(&out), EvidenceTier::Advisory, "{out:?}");
}

#[test]
fn a_signed_receipt_is_attested_and_a_missing_one_with_a_key_enrolled_is_unknown() {
    let s = serve(true, true);
    let out = run_real(&host(&s), &request("exit 0 # att"), &never);
    assert_eq!(tier_of(&out), EvidenceTier::Attested);
    let s2 = serve(false, true);
    let out = run_real(&host(&s2), &request("exit 0 # keyed"), &never);
    assert!(matches!(out, NativeCiOutcome::Unknown(_)), "{out:?}");
}

#[test]
fn a_forged_or_partial_receipt_is_still_refused_by_name_with_no_key_enrolled() {
    let s = serve(true, true);
    s.state.lock().unwrap().receipt = FxReceipt::Forged;
    let out = run_with(&approval_unattested(), &host(&s), &request("exit 0 # f"));
    assert!(
        matches!(&out, NativeCiOutcome::Unknown(m) if m.contains("not authenticated")),
        "{out:?}"
    );
    let s = serve(true, true);
    s.state.lock().unwrap().receipt = FxReceipt::Partial;
    for a in [approval_unattested(), approval()] {
        let out = run_with(&a, &host(&s), &request("exit 0 # p"));
        assert!(
            matches!(&out, NativeCiOutcome::Unknown(m) if m.contains("receipt lacks")),
            "{out:?}"
        );
    }
}

#[test]
fn a_reply_that_does_not_answer_the_request_sent_is_unknown() {
    let s = serve(true, true);
    s.state.lock().unwrap().wrong_activate_digest = true;
    let out = run_real(&host(&s), &request("exit 0 # digest"), &never);
    assert!(
        matches!(&out, NativeCiOutcome::Unknown(m) if m.contains("does not answer")),
        "{out:?}"
    );
}

#[test]
fn a_server_without_volume_proof_refuses_a_job_with_mounts_by_field() {
    let s = serve(true, false);
    let out = run_real(&host(&s), &request("exit 0 # mounts"), &never);
    assert!(
        matches!(&out, NativeCiOutcome::Refused { field, .. } if field == "mounts"),
        "{out:?}"
    );
    assert_eq!(s.state.lock().unwrap().creates, 0);
}

// ---- readiness --------------------------------------------------------------

fn launcher(features: &str) -> (PathBuf, PathBuf) {
    let dir = scratch("launcher");
    let p = dir.join("fastenv-ns");
    std::fs::write(&p, format!("#!/bin/sh\necho '{features}'\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    (dir, p)
}

#[test]
fn readiness_is_ok_only_with_every_piece_and_names_the_missing_one_otherwise() {
    let s = serve(true, true);
    let (dir, l) = launcher("barrier map-user nest-scope");
    let probe = Probe {
        socket: s.path.clone(),
        launcher: l.clone(),
        token: Some(TOKEN.into()),
    };
    let ready = readiness(&probe).expect("every piece present");
    assert!(ready.capabilities.lists("attest"));

    let miss = |p: &Probe, piece: &str| {
        let why = readiness(p).unwrap_err();
        assert!(why.contains("missing piece"), "{why}");
        assert!(why.contains(piece), "{why} should name {piece}");
    };
    miss(
        &Probe {
            token: None,
            ..probe.clone()
        },
        "grant token",
    );
    miss(
        &Probe {
            socket: dir.join("nothing.sock"),
            ..probe.clone()
        },
        "fastenv server",
    );
    miss(
        &Probe {
            launcher: dir.join("absent"),
            ..probe.clone()
        },
        "installed launcher",
    );
    let (d2, l2) = launcher("barrier");
    miss(
        &Probe {
            launcher: l2,
            ..probe.clone()
        },
        "`map-user`",
    );
    // `attest` is not required (owner decision, 31 October 2026): the backend is ready and advisory only.
    let no_attest = serve(false, true);
    let advisory = readiness(&Probe {
        socket: no_attest.path.clone(),
        ..probe.clone()
    })
    .expect("a server with no attest is ready for advisory evidence");
    assert!(!advisory.attested);
    assert!(ready.attested);
    let no_volumes = serve(true, false);
    miss(
        &Probe {
            socket: no_volumes.path.clone(),
            ..probe.clone()
        },
        "volume mounts",
    );
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(d2);
}

#[test]
fn a_ready_native_backend_does_not_become_an_argv() {
    let msg = crate::backend::native_is_not_an_argv_message();
    assert!(msg.contains("run_native_ci_job"), "{msg}");
    assert!(msg.contains("no fallback"), "{msg}");
}

/// On the shared development host nothing serves version 1 with a token, so the real probe stays false and names
/// the piece. It passes on a host that is set up, where readiness is the intended answer.
#[test]
fn the_real_probe_agrees_with_readiness_on_this_host() {
    let ready = readiness(&Probe::from_env());
    assert_eq!(
        crate::backend::backend_available(crate::backend::CiBackend::Fastenv),
        ready.is_ok()
    );
    if let Err(why) = ready {
        assert!(why.starts_with("missing piece"), "{why}");
    }
}

// ---- dependency names stay out of the manifests ------------------------------

const FORBIDDEN: [&str; 3] = ["fastenv", "melt-runtime", "melt"];

/// Dependency names in a manifest text that link fastenv or melt: a dependency key, a `[dependencies.<name>]`
/// table or a `path` into either product.
fn forbidden_links(manifest: &str) -> Vec<String> {
    let mut hits = Vec::new();
    for line in manifest.lines() {
        let l = line.trim();
        if l.starts_with('#') {
            continue;
        }
        let key = l
            .strip_prefix('[')
            .and_then(|r| r.strip_suffix(']'))
            .and_then(|r| r.rsplit('.').next())
            .or_else(|| l.split('=').next().map(str::trim))
            .unwrap_or("");
        let key = key.trim_matches('"');
        let named = FORBIDDEN
            .iter()
            .any(|f| key == *f || key.starts_with(&format!("{f}-")));
        let pathed = l.contains("path") && (l.contains("crates/fastenv") || l.contains("melt/"));
        if named || pathed {
            hits.push(l.to_string());
        }
    }
    hits
}

fn ctl_manifests() -> Vec<PathBuf> {
    let ctl = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut out = vec![ctl.join("Cargo.toml")];
    for e in std::fs::read_dir(ctl.join("crates")).unwrap().flatten() {
        let m = e.path().join("Cargo.toml");
        if m.exists() {
            out.push(m);
        }
    }
    out
}

#[test]
fn ctl_manifests_do_not_link_fastenv_or_melt() {
    let manifests = ctl_manifests();
    assert!(manifests.len() > 10, "found {} manifests", manifests.len());
    for m in manifests {
        let text = std::fs::read_to_string(&m).unwrap();
        let hits = forbidden_links(&text);
        assert!(hits.is_empty(), "{} links {hits:?}", m.display());
    }
}

/// Defeat run: the checker flags a manifest that does link fastenv or melt, so the test above cannot pass by
/// looking at nothing.
#[test]
fn defeat_run_the_manifest_check_flags_a_fastenv_or_melt_link() {
    for bad in [
        "[dependencies]\nfastenv = { path = \"../../../crates/fastenv\" }\n",
        "[dependencies]\nmelt-runtime = \"0.1\"\n",
        "[dependencies.fastenv]\nversion = \"1\"\n",
        "[dependencies]\nx = { path = \"../../melt/crates/melt-runtime\" }\n",
    ] {
        assert!(!forbidden_links(bad).is_empty(), "missed: {bad}");
    }
    assert!(forbidden_links("[dependencies]\nring = \"0.17\"\n# fastenv = 1\n").is_empty());
}

// ---- grant host -------------------------------------------------------------

/// Runs the installed launcher for real as the invoking user under `FASTENV_HOST_GRANT=1`. Cases that need
/// launcher features newer than the installed one report `not run: reinstall` by name.
#[test]
fn grant_host_the_installed_launcher_lists_what_the_adapter_needs() {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        forge_test_skip::skipping!(
            "FASTENV_HOST_GRANT=1 is not set, so the installed fastenv-ns is not run"
        );
        return;
    }
    let features =
        launcher_features(Path::new(LAUNCHER_PATH)).expect("the installed launcher runs");
    for need in REQUIRED_LAUNCHER_FEATURES {
        assert!(
            features.iter().any(|f| f == need),
            "{features:?} lacks {need}"
        );
    }
    for newer in ["pinned-root", "relay", "nest-narrow"] {
        if !features.iter().any(|f| f == newer) {
            eprintln!(
                "part of the test not run: grant_host_launcher_{newer}: the fastenv-ns installed at {LAUNCHER_PATH} does not list `{newer}`: reinstall"
            );
        }
    }
    // The real host has no version 1 server and no token issuer: the probe names that and does not flip.
    if let Err(why) = readiness(&Probe::from_env()) {
        assert!(why.starts_with("missing piece"), "{why}");
    }
}
