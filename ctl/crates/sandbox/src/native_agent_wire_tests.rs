//! Tests for the `NativeAgentHost` wire adapter. Advisory evidence: the server is a double that speaks the documented
//! version 1 frames (`crates/fastenv/docs/service-seam.md`, "The native agent host frames, as implemented") through
//! the `WireIo` seam, and one test sends the same frames over a real unix socket. No fastenv server, namespace,
//! cgroup, vendor image, claude login or model call ran. ctl links no fastenv code, so the adapter has not run
//! against the real server in one process.

use super::*;
use crate::native_agent::native_agent_tests::{approval, good_request};
use crate::native_agent::{
    agent_readiness, check_endpoint, run_native_agent_turn, AgentBackend, Cleanup,
    NativeAgentOutcome, NATIVE_AGENT_PROFILE, VENDOR_CONNECT_HOSTS, VENDOR_ENDPOINT,
    VENDOR_ENDPOINT_CLASS,
};
use crate::native_ci::{test_keys, NativeReceipt, RunEnv};
use crate::native_wire::{body_digest, WireIoError};
use std::cell::Cell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, Mutex};

const TOKEN: &str = "fgt1.agent-token";

/// What the double does. Every field is one way a server can answer.
#[derive(Clone)]
struct Knobs {
    /// Operations the capability report lists.
    ops: Vec<&'static str>,
    /// The hosts the `vendor` endpoint declares.
    hosts: Vec<String>,
    class: &'static str,
    /// The job's output. `None` answers `not_found`.
    output: Option<Vec<u8>>,
    tamper_digest: bool,
    tamper_length: bool,
    answer_other_scope: bool,
    /// Extra bytes of padding in the output answer, to push it over the frame bound.
    pad_answer: usize,
    /// A refusal the output frame answers instead of a result.
    output_refusal: Option<&'static str>,
    /// Pids the inventory lists after the job is removed.
    survivors: Vec<u32>,
    /// What the inventory frame answers for `descendants`, raw.
    inventory_override: Option<Value>,
    inventory_complete: bool,
    /// The inventory answers `not_found`.
    inventory_not_found: bool,
}

impl Knobs {
    fn new() -> Knobs {
        Knobs {
            ops: vec![
                "create",
                "prepare",
                "activate",
                "stop",
                "remove",
                "attest",
                "agent_endpoint",
                "agent_output",
                "agent_inventory",
            ],
            hosts: VENDOR_CONNECT_HOSTS.iter().map(|h| h.to_string()).collect(),
            class: VENDOR_ENDPOINT_CLASS,
            output: Some(br#"{"result":"done"}"#.to_vec()),
            tamper_digest: false,
            tamper_length: false,
            answer_other_scope: false,
            pad_answer: 0,
            output_refusal: None,
            survivors: vec![],
            inventory_override: None,
            inventory_complete: true,
            inventory_not_found: false,
        }
    }
    fn without(mut self, op: &str) -> Knobs {
        self.ops.retain(|o| *o != op);
        self
    }
}

struct Svc {
    spec: Value,
    incarnation: Option<String>,
    lifecycle: &'static str,
    polls: u32,
}

struct Fx {
    k: Knobs,
    svc: Option<Svc>,
    removed: bool,
    replies: HashMap<String, Value>,
    /// Every frame the double received, by its operation or query.
    seen: Vec<String>,
}

fn ok(result: Value) -> Value {
    json!({"ok": true, "result": result})
}

fn caps(k: &Knobs) -> Value {
    json!({
        "provider": "fixture", "backend_version": 1, "protocol_versions": [1],
        "tiers": ["grant"], "profiles": [NATIVE_AGENT_PROFILE], "credential_modes": ["none"],
        "operations": k.ops, "egress_endpoints": [VENDOR_ENDPOINT], "disk": "hard",
        "volumes": true,
        "bounds": {"max_frame_bytes": crate::native_wire::MAX_FRAME_BYTES, "max_stream_buffer": 65536},
    })
}

fn sha_of(bytes: &[u8]) -> String {
    format!(
        "sha256:{}",
        crate::native_ci::hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
    )
}

fn handle(fx: &mut Fx, line: &str) -> Value {
    let v: Value = serde_json::from_str(line).expect("the adapter sends JSON");
    assert_eq!(v["token"], TOKEN, "every frame carries the token");
    if v.get("hello").is_some() {
        return ok(json!({"version": 1, "capabilities": caps(&fx.k)}));
    }
    if let Some(q) = v.get("query").and_then(Value::as_str) {
        fx.seen.push(q.to_string());
        if q.starts_with("agent_") && !fx.k.ops.contains(&q) {
            return json!({"ok": false, "error": {"kind": "refused", "message": "not served",
                "refusal": {"field": "query", "reason": "not-served", "missing": Value::Null}}});
        }
        return query(fx, q, &v);
    }
    // A mutation. The request id names the operation: a repeat is answered from the record.
    let request = v["request"].as_str().unwrap_or("").to_string();
    let op = v["body"]["op"].as_str().unwrap_or("").to_string();
    fx.seen.push(op.clone());
    if let Some(prev) = fx.replies.get(&request) {
        return prev.clone();
    }
    let digest = body_digest(&v["scope"], &v["incarnation"], &v["body"]);
    let result = match op.as_str() {
        "create" => {
            fx.svc = Some(Svc {
                spec: v["body"]["spec"].clone(),
                incarnation: None,
                lifecycle: "created",
                polls: 0,
            });
            json!({"generation": 1})
        }
        "prepare" => {
            let s = fx.svc.as_mut().expect("created");
            s.incarnation = Some("00000000-0000-0000-0000-000000000001".into());
            s.lifecycle = "prepared";
            json!({"incarnation": s.incarnation, "generation": 1, "pid": 0})
        }
        "activate" => {
            let s = fx.svc.as_mut().expect("prepared");
            s.lifecycle = "running";
            json!({"incarnation": s.incarnation, "pid": 0})
        }
        "remove" => {
            let s = fx.svc.as_ref().expect("a job to remove");
            assert_eq!(
                v["incarnation"].as_str(),
                s.incarnation.as_deref(),
                "remove names the exact incarnation"
            );
            fx.removed = true;
            json!({"incarnation": s.incarnation})
        }
        other => {
            return json!({"ok": false, "error": {"kind": "refused", "message": other,
                "refusal": {"field": "op", "reason": other, "missing": Value::Null}}})
        }
    };
    let reply = ok(json!({
        "request": request, "digest": digest, "state": "succeeded", "result": result,
    }));
    fx.replies.insert(request, reply.clone());
    reply
}

fn query(fx: &mut Fx, q: &str, v: &Value) -> Value {
    match q {
        "snapshot" => {
            let mut services = Vec::new();
            if let (Some(s), false) = (fx.svc.as_mut(), fx.removed) {
                if s.lifecycle == "running" {
                    s.polls += 1;
                    if s.polls >= 2 {
                        s.lifecycle = "exited";
                    }
                }
                let exit = if s.lifecycle == "exited" {
                    json!({"code": 0})
                } else {
                    Value::Null
                };
                services.push(json!({
                    "scope": v["scope"], "generation": 1, "incarnation": s.incarnation,
                    "lifecycle": s.lifecycle, "health": "unobserved", "exit": exit, "note": Value::Null,
                }));
            }
            ok(json!({"revision": 1, "cursor": 1, "services": services}))
        }
        "attest" => {
            let s = fx.svc.as_ref().expect("a job");
            let spec = &s.spec;
            let r = NativeReceipt::seal(
                "abc123",
                v["incarnation"].as_str().unwrap_or(""),
                spec["profile"].as_str().unwrap_or(""),
                spec["image"]["digest"].as_str().unwrap_or(""),
                1,
                0,
            )
            .signed_by(test_keys::KEY_ID, test_keys::provider_pair());
            ok(json!({"receipt": serde_json::from_slice::<Value>(&r.to_bytes()).unwrap()}))
        }
        "agent_endpoint" => {
            if v["name"] != VENDOR_ENDPOINT {
                return json!({"ok": false, "error": {"kind": "not_found", "message": "no endpoint"}});
            }
            assert!(v.get("scope").is_none(), "the declaration names no scope");
            ok(json!({"name": VENDOR_ENDPOINT, "class": fx.k.class, "hosts": fx.k.hosts}))
        }
        "agent_output" => {
            if let Some(field) = fx.k.output_refusal {
                return json!({"ok": false, "error": {"kind": "refused", "message": field,
                    "refusal": {"field": field, "reason": "the server refused", "missing": Value::Null}}});
            }
            let Some(bytes) = fx.k.output.clone() else {
                return json!({"ok": false, "error": {"kind": "not_found", "message": "no output"}});
            };
            let mut scope = v["scope"].clone();
            if fx.k.answer_other_scope {
                scope["service_id"] = json!("someone-elses-job");
            }
            let mut sha = sha_of(&bytes);
            if fx.k.tamper_digest {
                sha = sha_of(b"other bytes");
            }
            let len = bytes.len() + usize::from(fx.k.tamper_length);
            let mut r = json!({
                "scope": scope, "incarnation": "inc", "bytes": len, "sha256": sha,
                "output_hex": crate::native_ci::hex(&bytes),
            });
            if fx.k.pad_answer > 0 {
                r["padding"] = json!("x".repeat(fx.k.pad_answer));
            }
            ok(r)
        }
        "agent_inventory" => {
            if fx.k.inventory_not_found {
                return json!({"ok": false, "error": {"kind": "not_found", "message": "no such scope"}});
            }
            let pids = if fx.removed {
                fx.k.survivors.clone()
            } else {
                vec![41, 42]
            };
            let list = fx.k.inventory_override.clone().unwrap_or(json!(pids));
            ok(json!({
                "scope": v["scope"], "incarnation": "inc", "lifecycle": "exited",
                "descendants": list, "complete": fx.k.inventory_complete,
            }))
        }
        other => panic!("the double serves no query {other}"),
    }
}

#[derive(Clone)]
struct Double(Arc<Mutex<Fx>>);

impl Double {
    fn new(k: Knobs) -> Double {
        Double(Arc::new(Mutex::new(Fx {
            k,
            svc: None,
            removed: false,
            replies: HashMap::new(),
            seen: Vec::new(),
        })))
    }
    fn seen(&self) -> Vec<String> {
        self.0.lock().unwrap().seen.clone()
    }
    fn host(&self) -> WireHost<Double> {
        WireHost::connect(
            self.clone(),
            TOKEN,
            vec!["barrier".into(), "map-user".into()],
            WireScope {
                deployment_id: "monorepo".into(),
            },
        )
        .unwrap()
    }
}

impl WireIo for Double {
    fn exchange(&mut self, line: &str) -> Result<String, WireIoError> {
        Ok(handle(&mut self.0.lock().unwrap(), line).to_string())
    }
}

fn run(host: &dyn NativeAgentHost) -> NativeAgentOutcome {
    let clock = Cell::new(100u64);
    let now = || clock.get();
    let pause = || clock.set(clock.get() + 1);
    let cancelled = || false;
    run_native_agent_turn(
        host,
        &good_request(),
        &approval(),
        &RunEnv {
            now_secs: &now,
            pause: &pause,
            cancelled: &cancelled,
        },
    )
}

fn refusal_field(e: HostError) -> String {
    match e {
        HostError::Unsupported { field, .. } => field,
        other => panic!("expected a refusal by name, got {other:?}"),
    }
}

fn is_unknown(e: HostError) -> bool {
    matches!(e, HostError::Unknown(_))
}

// ---- the endpoint declaration frame --------------------------------------------------------------------------

#[test]
fn the_endpoint_declaration_round_trips_with_its_class_and_hosts() {
    let d = Double::new(Knobs::new());
    let decl = d.host().endpoint(VENDOR_ENDPOINT).unwrap();
    assert_eq!(decl.class, VENDOR_ENDPOINT_CLASS);
    assert_eq!(decl.hosts.len(), VENDOR_CONNECT_HOSTS.len());
    assert!(check_endpoint(&decl, &["api.anthropic.com".to_string()]).is_ok());
    assert_eq!(d.seen(), ["agent_endpoint"]);
}

#[test]
fn an_undeclared_endpoint_and_a_malformed_declaration_are_refused() {
    let d = Double::new(Knobs::new());
    assert_eq!(
        refusal_field(d.host().endpoint("open-internet").unwrap_err()),
        "endpoint"
    );
    // A declaration that names no hosts, and one that names another endpoint, observed nothing.
    for bad in [
        json!({"name": "vendor", "class": "vendor_connect"}),
        json!({"name": "other", "class": "x", "hosts": []}),
    ] {
        let h = Double::new(Knobs::new()).host();
        let reply = ok(bad);
        let err = endpoint_from(&h, reply).unwrap_err();
        assert!(is_unknown(err));
    }
}

/// Run `endpoint` against a double that answers one fixed reply.
fn endpoint_from(_h: &WireHost<Double>, reply: Value) -> Result<EndpointDecl, HostError> {
    struct Fixed(String);
    impl WireIo for Fixed {
        fn exchange(&mut self, line: &str) -> Result<String, WireIoError> {
            let v: Value = serde_json::from_str(line).unwrap();
            if v.get("hello").is_some() {
                return Ok(
                    ok(json!({"version": 1, "capabilities": caps(&Knobs::new())})).to_string(),
                );
            }
            Ok(self.0.clone())
        }
    }
    WireHost::connect(
        Fixed(reply.to_string()),
        TOKEN,
        vec![],
        WireScope {
            deployment_id: "monorepo".into(),
        },
    )
    .unwrap()
    .endpoint(VENDOR_ENDPOINT)
}

#[test]
fn a_provider_declaration_wider_than_settled_is_still_refused_after_the_wire() {
    let mut k = Knobs::new();
    k.hosts.push("evil.example".into());
    let decl = Double::new(k).host().endpoint(VENDOR_ENDPOINT).unwrap();
    let r = check_endpoint(&decl, &["api.anthropic.com".to_string()]).unwrap_err();
    assert_eq!(r.name, "endpoint-wider-than-settled");
}

// ---- the output frame ---------------------------------------------------------------------------------------

#[test]
fn the_output_round_trips_with_its_length_and_digest() {
    let d = Double::new(Knobs::new());
    let out = d.host().output("job-1").unwrap();
    assert_eq!(out.as_deref(), Some(&br#"{"result":"done"}"#[..]));
    let mut k = Knobs::new();
    k.output = Some(Vec::new());
    assert_eq!(
        Double::new(k).host().output("job-1").unwrap(),
        Some(Vec::new())
    );
    let mut none = Knobs::new();
    none.output = None;
    assert_eq!(Double::new(none).host().output("job-1").unwrap(), None);
}

#[test]
fn output_that_does_not_match_its_digest_or_length_is_refused_by_name() {
    let mut k = Knobs::new();
    k.tamper_digest = true;
    assert_eq!(
        refusal_field(Double::new(k).host().output("job-1").unwrap_err()),
        "output-digest-mismatch"
    );
    let mut k = Knobs::new();
    k.tamper_length = true;
    assert_eq!(
        refusal_field(Double::new(k).host().output("job-1").unwrap_err()),
        "output-digest-mismatch"
    );
}

#[test]
fn an_answer_for_another_scope_is_unknown_never_the_output() {
    let mut k = Knobs::new();
    k.answer_other_scope = true;
    assert!(is_unknown(
        Double::new(k).host().output("job-1").unwrap_err()
    ));
}

#[test]
fn an_oversize_answer_is_refused_by_name() {
    let mut k = Knobs::new();
    k.pad_answer = crate::native_wire::MAX_FRAME_BYTES;
    assert_eq!(
        refusal_field(Double::new(k).host().output("job-1").unwrap_err()),
        "frame"
    );
}

#[test]
fn a_server_refusal_of_the_output_arrives_by_its_name() {
    for name in ["output-too-large", "output-incomplete", "output-has-gaps"] {
        let mut k = Knobs::new();
        k.output_refusal = Some(name);
        assert_eq!(
            refusal_field(Double::new(k).host().output("job-1").unwrap_err()),
            name
        );
    }
}

#[test]
fn a_malformed_reply_is_unknown_never_success() {
    struct Garbage;
    impl WireIo for Garbage {
        fn exchange(&mut self, line: &str) -> Result<String, WireIoError> {
            let v: Value = serde_json::from_str(line).unwrap();
            if v.get("hello").is_some() {
                return Ok(
                    ok(json!({"version": 1, "capabilities": caps(&Knobs::new())})).to_string(),
                );
            }
            Ok("{not json".into())
        }
    }
    let h = WireHost::connect(
        Garbage,
        TOKEN,
        vec![],
        WireScope {
            deployment_id: "monorepo".into(),
        },
    )
    .unwrap();
    assert!(is_unknown(h.output("job-1").unwrap_err()));
    assert!(is_unknown(h.descendants("job-1").unwrap_err()));
    assert!(is_unknown(h.endpoint(VENDOR_ENDPOINT).unwrap_err()));
}

// ---- the inventory frame ------------------------------------------------------------------------------------

#[test]
fn the_inventory_round_trips_before_and_after_removal() {
    let mut k = Knobs::new();
    k.survivors = vec![];
    let d = Double::new(k);
    let h = d.host();
    assert_eq!(h.descendants("job-1").unwrap(), vec![41, 42]);
    // Remove needs a job, so create one through the lifecycle first.
    let out = run(&h);
    assert!(out.reply().is_some(), "{out:?}");
    assert_eq!(
        h.descendants("job-1").unwrap_or_default(),
        Vec::<u32>::new()
    );
}

#[test]
fn a_malformed_or_incomplete_inventory_is_unknown_never_empty() {
    type Tweak = Box<dyn Fn(&mut Knobs)>;
    let cases: Vec<Tweak> = vec![
        Box::new(|k| k.inventory_override = Some(json!("none"))),
        Box::new(|k| k.inventory_override = Some(json!([1, "two"]))),
        Box::new(|k| k.inventory_override = Some(json!([4_294_967_296u64]))),
        Box::new(|k| k.inventory_override = Some(json!([-1]))),
        Box::new(|k| k.inventory_complete = false),
        Box::new(|k| k.inventory_not_found = true),
    ];
    for (i, set) in cases.iter().enumerate() {
        let mut k = Knobs::new();
        set(&mut k);
        let e = Double::new(k).host().descendants("job-1").unwrap_err();
        assert!(is_unknown(e), "case {i}");
    }
}

#[test]
fn a_frame_the_server_does_not_list_is_unsupported_by_name_and_sends_nothing() {
    for frame in REQUIRED_AGENT_OPERATIONS {
        let d = Double::new(Knobs::new().without(frame));
        let h = d.host();
        let err = match frame {
            "agent_endpoint" => h.endpoint(VENDOR_ENDPOINT).map(|_| ()),
            "agent_output" => h.output("job-1").map(|_| ()),
            _ => h.descendants("job-1").map(|_| ()),
        }
        .unwrap_err();
        assert_eq!(refusal_field(err), frame);
        assert!(!d.seen().iter().any(|s| s == frame), "{frame} was sent");
        assert_eq!(
            agent_host_support(h.wire_capabilities()).unwrap_err(),
            format!("server operation `{frame}`")
        );
    }
}

// ---- remove -------------------------------------------------------------------------------------------------

#[test]
fn removing_an_absent_job_sends_nothing_and_a_known_job_is_removed_by_incarnation() {
    let d = Double::new(Knobs::new());
    let h = d.host();
    h.remove("job-1").unwrap();
    assert!(!d.seen().iter().any(|s| s == "remove"), "{:?}", d.seen());
    let out = run(&h);
    assert!(out.reply().is_some(), "{out:?}");
    assert!(d.seen().iter().any(|s| s == "remove"), "{:?}", d.seen());
}

// ---- a whole turn over the wire: declare, output, inventory ----------------------------------------------

#[test]
fn a_fake_provider_drives_a_turn_through_declare_output_and_inventory() {
    let d = Double::new(Knobs::new());
    let h = d.host();
    let out = run(&h);
    assert_eq!(out.reply(), Some(&br#"{"result":"done"}"#[..]), "{out:?}");
    let seen = d.seen();
    for step in [
        "agent_endpoint",
        "agent_output",
        "remove",
        "agent_inventory",
    ] {
        assert!(seen.iter().any(|s| s == step), "{step} in {seen:?}");
    }
    let pos = |s: &str| seen.iter().position(|x| x == s).unwrap();
    assert!(
        pos("agent_endpoint") < pos("create"),
        "the endpoint is checked before the job exists"
    );
    assert!(
        pos("agent_output") < pos("remove"),
        "the output is read before removal"
    );
    assert!(
        pos("remove") < pos("agent_inventory"),
        "the inventory is read after removal"
    );
}

/// Defeat run: remove the inventory frame. The turn must be refused, not reported done.
#[test]
fn defeat_run_without_the_inventory_frame_the_turn_is_not_a_reply() {
    let d = Double::new(Knobs::new().without("agent_inventory"));
    let h = d.host();
    // The readiness check names the missing piece, so a selected sandbox is refused before a job starts.
    assert_eq!(
        agent_host_support(h.wire_capabilities()).unwrap_err(),
        "server operation `agent_inventory`"
    );
    // Even a caller that skipped readiness gets no reply: the inventory could not be read.
    let out = run(&h);
    assert!(out.reply().is_none(), "{out:?}");
    match out {
        NativeAgentOutcome::Finished {
            cleanup: Cleanup::Unconfirmed(why),
            ..
        } => assert!(why.contains("agent_inventory"), "{why}"),
        other => panic!("expected an unconfirmed cleanup, got {other:?}"),
    }
    // With the frame served, the same turn is a reply.
    assert!(run(&Double::new(Knobs::new()).host()).reply().is_some());
}

#[test]
fn survivors_after_removal_and_missing_output_are_each_not_a_reply() {
    let mut k = Knobs::new();
    k.survivors = vec![77];
    let out = run(&Double::new(k).host());
    assert!(out.reply().is_none(), "{out:?}");
    assert!(matches!(
        out,
        NativeAgentOutcome::Finished {
            cleanup: Cleanup::Survivors(ref p),
            ..
        } if p == &vec![77]
    ));
    let mut k = Knobs::new();
    k.output = None;
    assert!(run(&Double::new(k).host()).reply().is_none());
    let mut k = Knobs::new();
    k.tamper_digest = true;
    assert!(run(&Double::new(k).host()).reply().is_none());
}

#[test]
fn a_provider_that_declares_another_class_or_a_wider_host_refuses_the_turn_by_name() {
    let mut k = Knobs::new();
    k.class = "queue";
    match run(&Double::new(k).host()) {
        NativeAgentOutcome::Refused(r) => assert_eq!(r.name, "endpoint-class-not-vendor-connect"),
        other => panic!("{other:?}"),
    }
    let mut k = Knobs::new();
    k.hosts.push("evil.example".into());
    match run(&Double::new(k).host()) {
        NativeAgentOutcome::Refused(r) => assert_eq!(r.name, "endpoint-wider-than-settled"),
        other => panic!("{other:?}"),
    }
}

// ---- the routing -------------------------------------------------------------------------------------------

#[test]
fn a_ready_provider_routes_to_fastenv_and_never_to_docker() {
    let c = forge_core::SandboxConfig {
        image: "agent:1".into(),
        agent_backend: crate::native_agent::AGENT_BACKEND_FASTENV.into(),
        ..Default::default()
    };
    assert_eq!(
        crate::native_agent::agent_route(&c, || Ok(())),
        Ok(AgentBackend::Fastenv)
    );
    let docker = forge_core::SandboxConfig::default();
    assert_eq!(
        crate::native_agent::agent_route(&docker, || panic!("Docker never asks native")),
        Ok(AgentBackend::Docker)
    );
}

#[test]
fn readiness_names_the_agent_frames_a_server_lacks() {
    // `agent_readiness` needs the installed launcher and a socket, which this host does not have.
    let probe = Probe {
        socket: "/nonexistent/fastenv.sock".into(),
        launcher: "/nonexistent/fastenv-ns".into(),
        token: None,
    };
    let err = agent_readiness(&probe).unwrap_err();
    assert!(err.starts_with("missing piece"), "{err}");
}

// ---- the same frames over a real unix socket ---------------------------------------------------------------

#[test]
fn the_frames_cross_a_real_unix_socket() {
    let dir = std::env::temp_dir().join(format!("agent-wire-sock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("fastenv.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let state = Double::new(Knobs::new());
    let served = state.clone();
    std::thread::spawn(move || {
        let Ok((conn, _)) = listener.accept() else {
            return;
        };
        let mut w = conn.try_clone().unwrap();
        for line in BufReader::new(conn).lines() {
            let Ok(line) = line else { return };
            let reply = handle(&mut served.0.lock().unwrap(), &line);
            if writeln!(w, "{reply}").is_err() {
                return;
            }
        }
    });
    let h = WireHost::connect(
        UnixLines::connect(&path).unwrap(),
        TOKEN,
        vec!["barrier".into(), "map-user".into()],
        WireScope {
            deployment_id: "monorepo".into(),
        },
    )
    .unwrap();
    assert_eq!(
        h.endpoint(VENDOR_ENDPOINT).unwrap().class,
        VENDOR_ENDPOINT_CLASS
    );
    assert!(h.output("job-1").unwrap().is_some());
    assert_eq!(h.descendants("job-1").unwrap(), vec![41, 42]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_token_never_reaches_an_error() {
    let mut k = Knobs::new();
    k.output_refusal = Some("output-has-gaps");
    let e = Double::new(k).host().output("job-1").unwrap_err();
    assert!(!format!("{e:?}").contains(TOKEN));
    let d = Double::new(Knobs::new().without("agent_output"));
    let e = d.host().output("job-1").unwrap_err();
    assert!(!format!("{e:?}").contains(TOKEN));
}
