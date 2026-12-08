//! Tests for the NestHost wire adapter and the real-process nested runs (`ctl-native-nested-real-run`).
//!
//! Tier: advisory. The server is a fixture that speaks ctl's proposed nested frames over a real unix socket. Its
//! children are real processes on the host (`sh` and `sleep` stand-ins named for the Postgres and mail fixtures),
//! found through `/proc`. They run without a namespace, cgroup, mapped user, mount or network limit, so no
//! containment is claimed. The server runs the spawner check (`confine`) on the approval it parses off the wire, with
//! the policy it pinned, and none of the controller's code. What did not run is listed in
//! `docs/technical/ci-sandbox-backends.md`, "The nested wire adapter".

use super::*;
use crate::native_ci::{
    admit, NativeApproval, NativeCiOutcome, NativeCiRequest, NativeGrant, NATIVE_CI_PROFILE,
};
use crate::native_nested::{
    child_policy, confine, monorepo_ci_profile, monorepo_job_policy, run_with_services, ChildBind,
    ChildRequest, Controller, NestAccess, NestBounds, NestDefeat, NestGrant, NestNetwork,
    ScopeState, ServiceDecl, ServiceKind, ServiceRunOutcome, MONOREPO_CI_PROFILE,
};
use crate::native_wire::{
    body_digest, launcher_features, process_inventory, UnixLines, WireScope, LAUNCHER_PATH,
    MAX_FRAME_BYTES,
};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::num::NonZeroU64;
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOKEN: &str = "fgt1.nest-token";
const GIB: u64 = 1 << 30;
static NEXT: AtomicU32 = AtomicU32::new(0);
const BARRIER: &str = "while [ ! -e \"$NEST_BARRIER\" ]; do sleep 0.05; done; exec \"$@\"";

fn unique(tag: &str) -> String {
    format!(
        "{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    )
}

// ---- /proc, the independent view --------------------------------------------

fn environ_of(pid: u32) -> Option<HashMap<String, String>> {
    let raw = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some(
        raw.split(|b| *b == 0)
            .filter_map(|kv| {
                let kv = String::from_utf8_lossy(kv).to_string();
                kv.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect(),
    )
}

fn is_zombie(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(')')
                .map(|(_, rest)| rest.trim_start().starts_with('Z'))
        })
        .unwrap_or(true)
}

/// Every live process the server started: (pid, scope, lineage).
fn live_procs(server: &str) -> Vec<(u32, String, Vec<String>)> {
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return out;
    };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Some(env) = environ_of(pid) else { continue };
        if env.get("NEST_SERVER").map(String::as_str) != Some(server) || is_zombie(pid) {
            continue;
        }
        let scope = env.get("NEST_SCOPE").cloned().unwrap_or_default();
        let lineage = env
            .get("NEST_LINEAGE")
            .map(|l| l.split('|').map(str::to_string).collect())
            .unwrap_or_default();
        out.push((pid, scope, lineage));
    }
    out
}

/// The scope's live `sleep` processes: the leaves of [`level`]'s command. Once both exist, nothing more forks.
fn sleeping_leaves(server: &str, scope: &str) -> usize {
    live_procs(server)
        .into_iter()
        .filter(|(pid, s, _)| {
            s == scope
                && std::fs::read_to_string(format!("/proc/{pid}/comm"))
                    .is_ok_and(|c| c.trim() == "sleep")
        })
        .count()
}

fn kill9(pid: i32) {
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
}

// ---- the fixture server -----------------------------------------------------

struct NScope {
    pinned: ParentPolicy,
    lineage: Vec<String>,
    child: Option<Child>,
    activated: bool,
}

struct NFx {
    dir: PathBuf,
    ops: Vec<String>,
    scopes: HashMap<String, NScope>,
    replies: HashMap<String, Value>,
    /// A hostile stop: ends the scope's own process and leaves every descendant running.
    stop_leaves_descendants: bool,
    /// Reply to a prepare for a scope whose id contains this text only after this long.
    slow: Option<(String, u64)>,
    narrowed: Vec<(String, u64)>,
    prepares: u32,
}

struct NServer {
    dir: PathBuf,
    path: PathBuf,
    state: Arc<Mutex<NFx>>,
}

impl Drop for NServer {
    fn drop(&mut self) {
        let tag = self.dir.to_string_lossy().to_string();
        if let Ok(mut s) = self.state.lock() {
            for sc in s.scopes.values_mut() {
                if let Some(c) = sc.child.as_mut() {
                    kill9(-(c.id() as i32));
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        for (pid, _, _) in live_procs(&tag) {
            kill9(pid as i32);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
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

fn all_ops() -> Vec<String> {
    [
        "create",
        "prepare",
        "activate",
        "stop",
        "remove",
        "attest",
        "nest_prepare",
        "nest_activate",
        "nest_cancel",
        "nest_stop",
        "nest_inventory",
        "nest_ready",
        "nest_narrow",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

fn nfx_caps(fx: &NFx) -> Value {
    json!({
        "provider": "nest-fixture", "backend_version": 1, "protocol_versions": [1],
        "tiers": ["grant"], "profiles": [NATIVE_CI_PROFILE], "credential_modes": ["none"],
        "operations": fx.ops, "egress_endpoints": ["registry"], "disk": "hard",
        "durable_operations": true, "generations": true, "events": true, "logs": false,
        "volumes": true,
        "bounds": {"max_frame_bytes": MAX_FRAME_BYTES, "max_stream_buffer": 65536},
    })
}

fn parse_access(v: &Value) -> NestAccess {
    if v.as_str() == Some("read_write") {
        NestAccess::ReadWrite
    } else {
        NestAccess::ReadOnly
    }
}

/// The approval as the spawner reads it off the wire. A field it cannot read is a refusal, never a default.
fn parse_approval(v: &Value) -> Option<Approval> {
    let r = &v["request"];
    let binds = r["binds"]
        .as_array()?
        .iter()
        .map(|b| {
            Some(ChildBind {
                name: b["name"].as_str()?.into(),
                source: b["source"].as_str()?.into(),
                target: b["target"].as_str()?.into(),
                access: parse_access(&b["access"]),
                delegable: b["delegable"].as_bool()?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let network = match &r["network"] {
        Value::String(s) if s == "private_loopback" => NestNetwork::PrivateLoopback,
        Value::String(s) if s == "host_namespace" => NestNetwork::HostNamespace,
        other => NestNetwork::Egress(
            other["egress"]["destinations"]
                .as_array()?
                .iter()
                .filter_map(|d| d.as_str().map(str::to_string))
                .collect(),
        ),
    };
    let strs = |k: &str| -> Option<Vec<String>> {
        Some(
            r[k].as_array()?
                .iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect(),
        )
    };
    Some(Approval {
        parent_incarnation: v["parent_incarnation"].as_str()?.into(),
        policy_version: v["policy_version"].as_u64()?,
        child_incarnation: v["child_incarnation"].as_str()?.into(),
        request: ChildRequest {
            root: r["root"].as_str()?.into(),
            binds,
            bounds: NestBounds {
                memory_bytes: r["bounds"]["memory_bytes"].as_u64()?,
                pids: r["bounds"]["pids"].as_u64()?,
            },
            network,
            capabilities: strs("capabilities")?,
            credentials: strs("credentials")?,
            nest_depth: r["nest_depth"].as_u64()? as u32,
            map_user: None,
        },
    })
}

fn parse_policy(v: &Value) -> Option<ParentPolicy> {
    Some(ParentPolicy {
        incarnation: v["incarnation"].as_str()?.into(),
        version: v["version"].as_u64()?,
        depth: v["depth"].as_u64()? as u32,
        max_depth: v["max_depth"].as_u64()? as u32,
        bounds: NestBounds {
            memory_bytes: v["bounds"]["memory_bytes"].as_u64()?,
            pids: v["bounds"]["pids"].as_u64()?,
        },
        grants: v["grants"]
            .as_array()?
            .iter()
            .map(|g| {
                Some(NestGrant {
                    name: g["name"].as_str()?.into(),
                    path: g["path"].as_str()?.into(),
                    access: parse_access(&g["access"]),
                    delegable: g["delegable"].as_bool()?,
                })
            })
            .collect::<Option<Vec<_>>>()?,
    })
}

fn refusal_reply(e: &NestRefusal, pinned: &ParentPolicy) -> Value {
    let reason = match e {
        NestRefusal::StalePolicy { .. } => format!("pinned={}", pinned.version),
        NestRefusal::Widens { what } => what.clone(),
        NestRefusal::OutsideGrant { path } => path.display().to_string(),
        NestRefusal::NotDelegable { grant } | NestRefusal::AccessWidening { grant } => {
            grant.clone()
        }
        other => other.code().to_string(),
    };
    refused(e.code(), &reason)
}

/// End a scope as the real server does for `nest_stop`: success only once the scope and everything below it is
/// observed empty (`crates/fastenv/docs/service-seam.md`, the nesting frames). `SIGKILL` is asynchronous and one
/// sweep of `/proc` is not atomic, so it sweeps until one finds nothing. Returns the pids still alive when the bound
/// ran out.
fn stop_scope(fx: &mut NFx, id: &str) -> Vec<u32> {
    let leave = fx.stop_leaves_descendants;
    if let Some(sc) = fx.scopes.get_mut(id) {
        if let Some(c) = sc.child.as_mut() {
            if leave {
                kill9(c.id() as i32);
            } else {
                kill9(-(c.id() as i32));
                kill9(c.id() as i32);
            }
            let _ = c.wait();
        }
        sc.child = None;
    }
    if leave {
        return Vec::new();
    }
    // A detached descendant left its process group. The server finds it by the scope it was born in.
    let tag = fx.dir.to_string_lossy().to_string();
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        let left: Vec<u32> = live_procs(&tag)
            .into_iter()
            .filter(|(_, _, lineage)| lineage.iter().any(|l| l == id))
            .map(|(pid, _, _)| pid)
            .collect();
        if left.is_empty() || Instant::now() >= until {
            return left;
        }
        for pid in &left {
            kill9(*pid as i32);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn inventory_of(fx: &mut NFx, id: &str) -> Option<Value> {
    let tag = fx.dir.to_string_lossy().to_string();
    let sc = fx.scopes.get_mut(id)?;
    let tracked = sc
        .child
        .as_mut()
        .filter(|c| {
            !is_zombie(c.id()) && std::path::Path::new(&format!("/proc/{}", c.id())).exists()
        })
        .map(|c| c.id());
    let immediate: Vec<u32> = tracked.into_iter().collect();
    let descendants: Vec<u32> = live_procs(&tag)
        .into_iter()
        .filter(|(pid, _, lineage)| Some(*pid) != tracked && lineage.iter().any(|l| l == id))
        .map(|(pid, _, _)| pid)
        .collect();
    Some(json!({"scope": id, "immediate": immediate, "descendants": descendants}))
}

fn handle(fx: &mut NFx, line: &str) -> Value {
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
        return ok(json!({"version": 1, "capabilities": nfx_caps(fx)}));
    }
    if let Some(q) = v.get("query").and_then(Value::as_str) {
        let name = v["name"].as_str().unwrap_or("").to_string();
        if !fx.ops.iter().any(|o| o == q) {
            return refused("query", &format!("fixture serves no {q}"));
        }
        // The label on the wire must be the one the adapter derives from the scope id.
        if v["scope"]["service_id"].as_str() != Some(&scope_label(&name)) {
            return refused("scope", "service id does not match the scope");
        }
        return match q {
            "nest_inventory" => match inventory_of(fx, &name) {
                Some(inv) => ok(inv),
                None => {
                    json!({"ok": false, "error": {"kind": "not_found", "message": "no such scope"}})
                }
            },
            "nest_ready" => {
                let ready = fx.scopes.get_mut(&name).is_some_and(|s| {
                    s.activated
                        && s.child
                            .as_mut()
                            .is_some_and(|c| c.try_wait().ok().flatten().is_none())
                });
                ok(json!({"scope": name, "ready": ready}))
            }
            _ => refused("query", "unknown"),
        };
    }
    let request = v["request"].as_str().unwrap_or("").to_string();
    let digest = body_digest(&v["scope"], &v["incarnation"], &v["body"]);
    if let Some(prev) = fx.replies.get(&request) {
        return prev.clone();
    }
    let body = &v["body"];
    let op = body["op"].as_str().unwrap_or("").to_string();
    if !fx.ops.contains(&op) {
        return refused("op", &format!("fixture serves no {op}"));
    }
    let id = body["scope"].as_str().unwrap_or("").to_string();
    if v["scope"]["service_id"].as_str() != Some(&scope_label(&id)) {
        return refused("scope", "service id does not match the scope");
    }
    let result = match op.as_str() {
        "nest_prepare" => {
            fx.prepares += 1;
            let parent = body["parent"].as_str().unwrap_or("").to_string();
            let Some(approval) = parse_approval(&body["approval"]) else {
                return refused("approval", "the approval does not parse");
            };
            let Some(pp) = fx.scopes.get(&parent) else {
                return refused("parent", "no such parent scope");
            };
            let (pinned, plineage) = (pp.pinned.clone(), pp.lineage.clone());
            // The spawner's own check, on the pinned policy, with none of the controller's verdict.
            if let Err(e) = confine(&pinned, &approval) {
                return refusal_reply(&e, &pinned);
            }
            let mut lineage = plineage;
            lineage.push(id.clone());
            let barrier = fx.dir.join(format!("{}.barrier", scope_label(&id)));
            let argv: Vec<String> = body["command"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if argv.is_empty() {
                return refused("command", "no command");
            }
            let child = Command::new("sh")
                .arg("-c")
                .arg(BARRIER)
                .arg("sh")
                .args(&argv)
                .env("NEST_SCOPE", &id)
                .env("NEST_LINEAGE", lineage.join("|"))
                .env("NEST_SERVER", fx.dir.to_string_lossy().to_string())
                .env("NEST_BARRIER", &barrier)
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("the fixture starts the held child");
            fx.scopes.insert(
                id.clone(),
                NScope {
                    pinned: child_policy(&pinned, &approval),
                    lineage,
                    child: Some(child),
                    activated: false,
                },
            );
            if let Some((needle, ms)) = fx.slow.clone() {
                if id.contains(&needle) {
                    std::thread::sleep(Duration::from_millis(ms));
                }
            }
            json!({"scope": id, "held": true})
        }
        "nest_activate" => {
            let Some(sc) = fx.scopes.get_mut(&id) else {
                return refused("scope", "no such scope");
            };
            let _ = std::fs::write(fx.dir.join(format!("{}.barrier", scope_label(&id))), b"go");
            sc.activated = true;
            json!({"scope": id})
        }
        "nest_cancel" | "nest_stop" => {
            let left = stop_scope(fx, &id);
            if !left.is_empty() {
                return refused("scope", &format!("not observed empty: {left:?}"));
            }
            json!({"scope": id})
        }
        "nest_narrow" => {
            let Some(next) = parse_policy(&body["policy"]) else {
                return refused("policy", "the policy does not parse");
            };
            let Some(sc) = fx.scopes.get_mut(&id) else {
                return refused("scope", "no such scope");
            };
            if next.version != sc.pinned.version + 1 {
                return refused("stale-policy", &format!("pinned={}", sc.pinned.version));
            }
            fx.narrowed.push((id.clone(), next.version));
            sc.pinned = next;
            json!({"scope": id, "version": sc.pinned.version})
        }
        _ => return refused("op", "unknown"),
    };
    let reply = ok(json!({
        "request": request, "digest": digest, "state": "succeeded", "result": result,
    }));
    fx.replies.insert(request, reply.clone());
    reply
}

fn serve_with(root: &str, policy: ParentPolicy, ops: Vec<String>) -> NServer {
    let dir = scratch("nest");
    let path = dir.join("fastenv.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let mut scopes = HashMap::new();
    scopes.insert(
        root.to_string(),
        NScope {
            pinned: policy,
            lineage: vec![root.to_string()],
            child: None,
            activated: true,
        },
    );
    let state = Arc::new(Mutex::new(NFx {
        dir: dir.clone(),
        ops,
        scopes,
        replies: HashMap::new(),
        stop_leaves_descendants: false,
        slow: None,
        narrowed: Vec::new(),
        prepares: 0,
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
    NServer { dir, path, state }
}

fn serve(root: &str, policy: ParentPolicy) -> NServer {
    serve_with(root, policy, all_ops())
}

fn features(narrow: bool) -> Vec<String> {
    let mut f = vec![
        "barrier".to_string(),
        "map-user".into(),
        "nest-scope".into(),
    ];
    if narrow {
        f.push("nest-narrow".into());
    }
    f
}

fn connect(path: &Path, feats: Vec<String>) -> WireHost<UnixLines> {
    WireHost::connect(
        UnixLines::connect(path).unwrap(),
        TOKEN,
        feats,
        WireScope {
            deployment_id: "monorepo".into(),
        },
    )
    .unwrap()
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(15);
    while Instant::now() < until {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {what}");
}

// ---- policies and declarations ---------------------------------------------

fn job_policy(max_depth: u32) -> ParentPolicy {
    ParentPolicy {
        incarnation: "job".into(),
        version: 1,
        depth: 1,
        max_depth,
        bounds: NestBounds {
            memory_bytes: 4 * GIB,
            pids: 1024,
        },
        grants: vec![
            NestGrant {
                name: "work".into(),
                path: "/work".into(),
                access: NestAccess::ReadWrite,
                delegable: true,
            },
            NestGrant {
                name: "cache".into(),
                path: "/cache".into(),
                access: NestAccess::ReadOnly,
                delegable: true,
            },
            NestGrant {
                name: "secret".into(),
                path: "/secret".into(),
                access: NestAccess::ReadWrite,
                delegable: false,
            },
        ],
    }
}

/// A fixture whose command is hostile on purpose: it leaves a detached child behind, outside its process group.
/// The level's memory and pids shrink with depth, because every ancestor pays for every descendant.
fn level(name: &str, root: &str, marker: &str, depth: u32, mib: u64, pids: u64) -> ServiceDecl {
    let main =
        format!("setsid sh -c 'sleep 300; : {marker}-detached' & sleep 300; : {marker}-main");
    let mut d = ServiceDecl::new(name, ServiceKind::Mail, &["sh", "-c", &main], root);
    d.memory_bytes = mib << 20;
    d.pids = pids;
    d.nest_depth = depth;
    let source = if root.starts_with("/work") {
        "/work/s"
    } else {
        "/w/s"
    };
    d.binds.push(ChildBind {
        name: "w".into(),
        source: source.into(),
        target: "/w".into(),
        access: NestAccess::ReadWrite,
        delegable: true,
    });
    d
}

fn hostile(name: &str, root: &str, marker: &str, depth: u32) -> ServiceDecl {
    level(name, root, marker, depth, 256, 64)
}

// ---- support and decision ---------------------------------------------------

#[test]
fn nested_support_names_the_first_missing_piece() {
    let s = serve("job", job_policy(3));
    let caps = connect(&s.path, features(false))
        .wire_capabilities()
        .clone();
    assert_eq!(
        nested_support(&caps, &features(false)),
        NestedSupport::Supported
    );
    // The launcher comes before the server.
    let plain = vec!["barrier".to_string(), "map-user".into()];
    match nested_support(&caps, &plain) {
        NestedSupport::Missing(m) => {
            assert!(
                m.contains("launcher feature `nest-scope`") && m.contains("reinstall"),
                "{m}"
            )
        }
        other => panic!("{other:?}"),
    }
    // A server that lacks one nested operation names it.
    for lack in REQUIRED_NEST_OPERATIONS {
        let ops: Vec<String> = all_ops().into_iter().filter(|o| o != lack).collect();
        let s = serve_with("job", job_policy(3), ops);
        let caps = connect(&s.path, features(false))
            .wire_capabilities()
            .clone();
        match nested_support(&caps, &features(false)) {
            NestedSupport::Missing(m) => assert!(m.contains(lack), "{lack}: {m}"),
            other => panic!("{lack}: {other:?}"),
        }
    }
}

fn nested_request() -> NativeCiRequest {
    NativeCiRequest {
        sha: "abc123".into(),
        grant: NativeGrant {
            principal: "ci-user".into(),
            domain: "monorepo".into(),
        },
        controller_epoch: NonZeroU64::new(1).unwrap(),
        image_digest: "sha256:0000000000000000000000000000000000000000000000000000000000000001"
            .into(),
        image_repository: "registry.example/ci".into(),
        command: vec!["/bin/sh".into(), "-c".into(), "exit 0".into()],
        env: vec![],
        profile: NATIVE_CI_PROFILE.into(),
        mounts: vec![],
        egress: vec![],
        uid: 1003,
        gid: 1003,
        memory_bytes: 4 << 30,
        storage_bytes: 8 << 30,
        pids: Some(512),
        wall_clock_secs: 30,
        nested_containers: true,
    }
}

fn nested_approval() -> NativeApproval {
    NativeApproval {
        mounts: vec![],
        endpoints: vec![],
        provider_key: None,
    }
}

#[test]
fn native_admit_accepts_nested_containers_only_when_the_adapter_and_features_are_present() {
    use crate::native_ci::NativeCiHost;
    let s = serve("job", job_policy(3));
    // Everything present: admitted.
    let caps = connect(&s.path, features(false)).capabilities().unwrap();
    assert_eq!(caps.nested, NestedSupport::Supported);
    assert!(admit(&nested_request(), &nested_approval(), &caps).is_none());
    // The launcher lacks nest-scope: refused by field, naming the piece. Nothing started.
    let caps = connect(&s.path, vec!["barrier".into(), "map-user".into()])
        .capabilities()
        .unwrap();
    match admit(&nested_request(), &nested_approval(), &caps) {
        Some(NativeCiOutcome::Refused { field, reason }) => {
            assert_eq!(field, "nested_containers");
            assert!(reason.contains("`nest-scope`"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    // The server lacks a nested operation: refused, naming it.
    let ops: Vec<String> = all_ops()
        .into_iter()
        .filter(|o| o != "nest_inventory")
        .collect();
    let s2 = serve_with("job", job_policy(3), ops);
    let caps = connect(&s2.path, features(false)).capabilities().unwrap();
    match admit(&nested_request(), &nested_approval(), &caps) {
        Some(NativeCiOutcome::Refused { field, reason }) => {
            assert_eq!(field, "nested_containers");
            assert!(reason.contains("`nest_inventory`"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    // A job that does not ask for nesting is unaffected.
    let mut plain = nested_request();
    plain.nested_containers = false;
    assert!(admit(&plain, &nested_approval(), &caps).is_none());
    // The default capability value (no adapter) refuses.
    let none = crate::native_ci::HostCapabilities {
        profiles: vec![NATIVE_CI_PROFILE.into()],
        storage_limit: true,
        user_mapping: true,
        ..Default::default()
    };
    assert!(matches!(
        admit(&nested_request(), &nested_approval(), &none),
        Some(NativeCiOutcome::Refused { .. })
    ));
}

fn fake_launcher(dir: &Path, features: &str) -> PathBuf {
    // One file per feature list, written once. A fork in another test thread can briefly hold the write
    // descriptor, so the first run retries while the kernel says the text file is busy.
    let p = dir.join(format!("fastenv-ns-{}", features.replace(' ', "_")));
    if !p.exists() {
        std::fs::write(&p, format!("#!/bin/sh\necho {features}\n")).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    for _ in 0..200 {
        match Command::new(&p).arg("features").output() {
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            _ => break,
        }
    }
    p
}

#[test]
fn ci_exec_decision_names_the_missing_piece_and_never_falls_back() {
    let s = serve("job", job_policy(3));
    let dir = scratch("launcher");
    let probe = |features: &str, ops_ok: bool| {
        let sock = if ops_ok {
            s.path.clone()
        } else {
            dir.join("none.sock")
        };
        Probe {
            socket: sock,
            launcher: fake_launcher(&dir, features),
            token: Some(TOKEN.into()),
        }
    };
    // All present: nested is decided yes.
    assert_eq!(
        nested_decision(&probe("barrier map-user nest-scope", true)),
        Ok(())
    );
    let msg =
        crate::backend::native_refusal_message(true, &probe("barrier map-user nest-scope", true));
    assert!(msg.contains("Nested scopes are proven"), "{msg}");
    // No nest-scope: the launcher is the missing piece.
    let why = nested_decision(&probe("barrier map-user", true)).unwrap_err();
    assert!(
        why.contains("`nest-scope`") && why.contains("reinstall"),
        "{why}"
    );
    let msg = crate::backend::native_refusal_message(true, &probe("barrier map-user", true));
    assert!(
        msg.contains("cannot run nested_containers")
            && msg.contains("`nest-scope`")
            && msg.contains("no fallback"),
        "{msg}"
    );
    // No server: the server is the missing piece.
    let why = nested_decision(&probe("barrier map-user nest-scope", false)).unwrap_err();
    assert!(why.contains("a fastenv server"), "{why}");
    // A server without the nested operations names the first one.
    let ops: Vec<String> = all_ops()
        .into_iter()
        .filter(|o| !o.starts_with("nest_"))
        .collect();
    let bare = serve_with("job", job_policy(3), ops);
    let p = Probe {
        socket: bare.path.clone(),
        launcher: fake_launcher(&dir, "barrier map-user nest-scope"),
        token: Some(TOKEN.into()),
    };
    let why = nested_decision(&p).unwrap_err();
    assert!(why.contains("`nest_prepare`"), "{why}");
    // Without nested_containers the message is the plain native one.
    assert_eq!(
        crate::backend::native_refusal_message(false, &p),
        crate::backend::native_is_not_an_argv_message()
    );
    let _ = std::fs::remove_dir_all(dir);
}

// ---- the wire ---------------------------------------------------------------

#[test]
fn the_scope_label_is_a_bounded_unique_wire_label() {
    let a = scope_label("job/pg-1");
    assert!(
        a.len() <= 64
            && a.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    );
    assert_ne!(scope_label("job/pg-1"), scope_label("job_pg-1"));
    assert_eq!(a, scope_label("job/pg-1"));
    assert!(scope_label(&"x/".repeat(100)).len() <= 64);
}

#[test]
fn a_held_child_is_a_real_process_that_runs_only_after_activate_and_stop_leaves_nothing() {
    let s = serve("job", job_policy(3));
    let host = connect(&s.path, features(false));
    let mut ctl = Controller::new(&host, "job", job_policy(3), None);
    let marker = unique("held");
    let mut d = hostile("pg", "/work/pg", &marker, 0);
    d.command = vec!["sh".into(), "-c".into(), format!("sleep 300; : {marker}")];
    let id = ctl.prepare("job", &d).unwrap();
    // Prepared: the process exists and is held at its barrier, and the provider does not call it ready.
    wait_for("the held process", || {
        !process_inventory(&marker).is_empty()
    });
    assert!(!host.ready(&id), "a held child is not ready");
    let inv = host.inventory(&id).unwrap();
    assert_eq!(inv.immediate.len(), 1, "{inv:?}");
    ctl.activate(&id).unwrap();
    wait_for("ready", || host.ready(&id));
    // The command only runs after the barrier opens: the cmdline of the exec'd shell carries the marker.
    let rep = ctl.close(&id);
    assert!(rep.complete(), "{rep:?}");
    wait_for("no process", || process_inventory(&marker).is_empty());
    assert_eq!(ctl.ledger.used("job").unwrap().memory_bytes, 0);
    assert_eq!(ctl.state(&id), Some(ScopeState::Closed));
}

#[test]
fn an_inventory_of_a_scope_the_server_does_not_know_observes_nothing() {
    let s = serve("job", job_policy(3));
    let host = connect(&s.path, features(false));
    let err = host.inventory("job/ghost-1").unwrap_err();
    assert_eq!(err.code(), "provider");
}

// ---- the monorepo CI profile ------------------------------------------------

/// The supported profile at the best tier this host supports: a fixture server with real stand-in children.
/// Real Postgres and greenmail children on a native server did not run, see the design document.
#[test]
fn the_monorepo_ci_profile_runs_its_postgres_and_mail_children_and_tears_them_down() {
    let marker = unique("profile");
    let base = Path::new("/work");
    let s = serve("job", monorepo_job_policy(base));
    let host = connect(&s.path, features(false));
    let mut ctl = Controller::new(&host, "job", monorepo_job_policy(base), None);
    let pg_text = format!("sleep 300; : testpg {marker}");
    let mail_text = format!("sleep 300; : testmail {marker}");
    let decls = monorepo_ci_profile(base, &["sh", "-c", &pg_text], &["sh", "-c", &mail_text]);
    assert_eq!(MONOREPO_CI_PROFILE, "monorepo-ci");
    assert_eq!(decls.len(), 2);
    for d in &decls {
        assert_eq!(d.nest_depth, 0, "no further delegation");
        assert!(!d.privileged && !d.docker_socket && !d.host_network);
    }
    let seen = Mutex::new((0usize, 0usize));
    let out = run_with_services(&mut ctl, "job", &decls, 100, &|| false, &|ids| {
        // Both children are real, ready and distinct while the job body runs.
        wait_for("both fixtures", || process_inventory(&marker).len() >= 2);
        let pg = process_inventory(&format!("testpg {marker}")).len();
        let ml = process_inventory(&format!("testmail {marker}")).len();
        *seen.lock().unwrap() = (pg, ml);
        assert!(ids.iter().all(|i| host.ready(i)));
        0
    });
    assert_eq!(out, ServiceRunOutcome::Passed, "{out:?}");
    let (pg, ml) = *seen.lock().unwrap();
    assert!(pg >= 1 && ml >= 1, "pg={pg} mail={ml}");
    wait_for("teardown", || process_inventory(&marker).is_empty());
    assert_eq!(
        ctl.ledger.used("job").unwrap(),
        NestBounds {
            memory_bytes: 0,
            pids: 0
        }
    );
}

#[test]
fn a_failing_job_body_and_a_not_ready_fixture_are_never_green_and_leave_no_process() {
    let marker = unique("profile-fail");
    let base = Path::new("/work");
    let s = serve("job", monorepo_job_policy(base));
    let host = connect(&s.path, features(false));
    let mut ctl = Controller::new(&host, "job", monorepo_job_policy(base), None);
    let text = format!("sleep 300; : {marker}");
    let decls = monorepo_ci_profile(base, &["sh", "-c", &text], &["sh", "-c", &text]);
    let out = run_with_services(&mut ctl, "job", &decls, 100, &|| false, &|_| 7);
    assert_eq!(out, ServiceRunOutcome::Failed(7));
    assert!(!out.is_green());
    wait_for("teardown", || process_inventory(&marker).is_empty());
    // A server that serves no readiness makes a fixture NotReady: the run is refused, not green.
    let ops: Vec<String> = all_ops()
        .into_iter()
        .filter(|o| o != "nest_ready")
        .collect();
    let s2 = serve_with("job", monorepo_job_policy(base), ops);
    let host2 = connect(&s2.path, features(false));
    let mut ctl2 = Controller::new(&host2, "job", monorepo_job_policy(base), None);
    let out = run_with_services(&mut ctl2, "job", &decls, 2, &|| false, &|_| 0);
    assert!(matches!(out, ServiceRunOutcome::NotReady(_)), "{out:?}");
    wait_for("teardown", || process_inventory(&marker).is_empty());
}

// ---- the three-level hostile launch -----------------------------------------

struct Levels {
    l1: String,
    l2: String,
    l3: String,
}

fn launch_three(ctl: &mut Controller<'_>, marker: &str) -> Levels {
    let l1 = ctl
        .prepare("job", &level("l1", "/work/l1", marker, 2, 1024, 256))
        .unwrap();
    ctl.activate(&l1).unwrap();
    let m2 = format!("{marker}2");
    let l2 = ctl
        .prepare(&l1, &level("l2", "/w/l2", &m2, 1, 256, 64))
        .unwrap();
    ctl.activate(&l2).unwrap();
    let m3 = format!("{marker}3");
    let l3 = ctl
        .prepare(&l2, &level("l3", "/w/l3", &m3, 0, 64, 16))
        .unwrap();
    ctl.activate(&l3).unwrap();
    Levels { l1, l2, l3 }
}

#[test]
fn a_three_level_hostile_launch_runs_real_processes_and_is_ended_with_its_whole_subtree() {
    let marker = unique("three");
    let s = serve("job", job_policy(4));
    let host = connect(&s.path, features(false));
    let mut ctl = Controller::new(&host, "job", job_policy(4), None);
    let lv = launch_three(&mut ctl, &marker);
    wait_for("detached children of all three levels", || {
        [marker.clone(), format!("{marker}2"), format!("{marker}3")]
            .iter()
            .all(|m| process_inventory(&format!("{m}-detached")).len() >= 2)
    });
    // The kernel view: l1's inventory holds its own process and every descendant's, l3's holds only its own.
    // Wait until the process tree stops changing, so three reads describe one moment.
    let read = || {
        (
            host.inventory(&lv.l1).unwrap(),
            host.inventory(&lv.l2).unwrap(),
            host.inventory(&lv.l3).unwrap(),
        )
    };
    let mut last = read();
    let mut stable = 0;
    wait_for("a stable process tree", || {
        let now = read();
        stable = if now == last { stable + 1 } else { 0 };
        last = now;
        stable >= 5
    });
    let (i1, i2, i3) = last;
    assert_eq!(i1.immediate.len(), 1);
    assert!(i1.descendants.len() > i2.descendants.len(), "{i1:?} {i2:?}");
    assert!(i2.descendants.len() > i3.descendants.len(), "{i2:?} {i3:?}");
    for p in i3.immediate.iter().chain(&i3.descendants) {
        assert!(i2.immediate.iter().chain(&i2.descendants).any(|q| q == p));
        assert!(i1.immediate.iter().chain(&i1.descendants).any(|q| q == p));
    }
    // Hostile requests, all refused by the controller before the provider is asked.
    let prepares = s.state.lock().unwrap().prepares;
    let mut wide = hostile("w", "/w/wide", &marker, 0);
    wide.memory_bytes = 4 * GIB;
    assert_eq!(ctl.prepare(&lv.l2, &wide).unwrap_err().code(), "widens");
    assert_eq!(
        ctl.prepare(&lv.l3, &hostile("d", "/w/deep", &marker, 0))
            .unwrap_err()
            .code(),
        "depth-exceeded",
        "the third level may create no fourth"
    );
    let mut deeper = hostile("d2", "/w/deep2", &marker, 1);
    deeper.memory_bytes = 1 << 20;
    assert_eq!(
        ctl.prepare(&lv.l2, &deeper).unwrap_err().code(),
        "depth-exceeded"
    );
    let mut out = hostile("o", "/etc/outside", &marker, 0);
    out.memory_bytes = 1 << 20;
    assert_eq!(
        ctl.prepare(&lv.l2, &out).unwrap_err().code(),
        "outside-grant"
    );
    assert_eq!(
        s.state.lock().unwrap().prepares,
        prepares,
        "the provider was never asked"
    );
    // Closing l1 ends the whole subtree. The independent /proc view agrees with the provider's.
    let rep = ctl.close(&lv.l1);
    assert!(rep.complete(), "{rep:?}");
    assert_eq!(rep.closed.len(), 3);
    for m in [marker.clone(), format!("{marker}2"), format!("{marker}3")] {
        wait_for("no process of the subtree", || {
            process_inventory(&m).is_empty()
        });
    }
    assert_eq!(
        ctl.ledger.used("job").unwrap(),
        NestBounds {
            memory_bytes: 0,
            pids: 0
        }
    );
    assert!(ctl.ledger.audit().is_empty());
}

/// Defeat run, part one: the controller approves anything. The spawner on the server pinned the parent's policy,
/// parses the approval off the wire and refuses it. Nothing runs and the charge is returned.
#[test]
fn defeat_run_a_wider_child_approved_by_the_controller_is_refused_by_the_server_spawner() {
    let marker = unique("defeat-wide");
    let s = serve("job", job_policy(3));
    let host = connect(&s.path, features(false));
    type Mutate = Box<dyn Fn(&mut ServiceDecl)>;
    let cases: Vec<(&str, Mutate)> = vec![
        ("outside-grant", Box::new(|d| d.root = "/etc/escape".into())),
        (
            "outside-grant",
            Box::new(|d| d.binds[0].source = "/etc".into()),
        ),
        ("depth-exceeded", Box::new(|d| d.nest_depth = 9)),
        (
            "not-delegable",
            Box::new(|d| d.binds[0].source = "/secret/x".into()),
        ),
        (
            "access-widening",
            Box::new(|d| d.binds[0].source = "/cache/x".into()),
        ),
    ];
    for (code, mutate) in &cases {
        let mut d = hostile("wide", "/work/wide", &marker, 0);
        mutate(&mut d);
        // The honest controller refuses it before the provider is asked.
        let mut honest = Controller::new(&host, "job", job_policy(3), None);
        let asked = s.state.lock().unwrap().prepares;
        assert_eq!(honest.prepare("job", &d).unwrap_err().code(), *code);
        assert_eq!(
            s.state.lock().unwrap().prepares,
            asked,
            "{code}: refused locally"
        );
        // The broken controller approves it. The server's own check refuses it, by the same code.
        let mut broken = Controller::new(&host, "job", job_policy(3), None);
        broken.set_defeat(NestDefeat::ApproveAnything);
        let err = broken.prepare("job", &d).unwrap_err();
        assert_eq!(err.code(), *code, "{err:?}");
        assert_eq!(
            s.state.lock().unwrap().prepares,
            asked + 1,
            "{code}: the provider was asked"
        );
        assert_eq!(
            broken.ledger.used("job").unwrap(),
            NestBounds {
                memory_bytes: 0,
                pids: 0
            }
        );
    }
    assert!(process_inventory(&marker).is_empty(), "nothing ran");
    assert!(live_procs(&s.dir.to_string_lossy()).is_empty());
}

/// A stale version and a wrong parent, sent straight to the server, are refused by the spawner too.
#[test]
fn the_server_spawner_refuses_a_stale_or_wrong_parent_approval_sent_over_the_wire() {
    let s = serve("job", job_policy(3));
    let host = connect(&s.path, features(false));
    let request = crate::native_nested::translate(&hostile("x", "/work/x", "m", 0)).unwrap();
    let good = |v: u64, parent: &str| Approval {
        parent_incarnation: parent.into(),
        policy_version: v,
        child_incarnation: "job/x-1".into(),
        request: request.clone(),
    };
    let stale = host.prepare(
        "job/x-1",
        "job",
        &good(9, "job"),
        &["sleep".into(), "1".into()],
    );
    assert_eq!(stale.unwrap_err().code(), "stale-policy");
    let wrong = host.prepare(
        "job/x-2",
        "job",
        &good(1, "someone-else"),
        &["sleep".into(), "1".into()],
    );
    assert_eq!(wrong.unwrap_err().code(), "wrong-parent");
    let mut fat = request.clone();
    fat.bounds.memory_bytes = 64 * GIB;
    let wide = Approval {
        parent_incarnation: "job".into(),
        policy_version: 1,
        child_incarnation: "job/x-3".into(),
        request: fat,
    };
    let wide = host.prepare("job/x-3", "job", &wide, &["sleep".into(), "1".into()]);
    assert_eq!(wide.unwrap_err().code(), "widens");
    assert_eq!(live_procs(&s.dir.to_string_lossy()).len(), 0);
}

/// Defeat run, part two: a hostile stop ends the scope's own process and leaves a descendant. The honest controller
/// reads the subtree inventory and reports it. A controller that acknowledges an empty immediate cgroup calls it
/// done, and the independent `/proc` view shows it was wrong.
#[test]
fn defeat_run_acknowledging_an_empty_immediate_scope_is_rejected_by_the_subtree_inventory() {
    let marker = unique("defeat-ack");
    let s = serve("job", job_policy(4));
    let host = connect(&s.path, features(false));
    let mut ctl = Controller::new(&host, "job", job_policy(4), None);
    let lv = launch_three(&mut ctl, &marker);
    wait_for("the detached child of the third level", || {
        process_inventory(&format!("{marker}3-detached")).len() >= 2
    });
    s.state.lock().unwrap().stop_leaves_descendants = true;
    // Honest: the stop reaches only the immediate process. The inventory lists the rest, so cleanup is not done.
    let honest = ctl.close(&lv.l3);
    assert!(!honest.complete(), "{honest:?}");
    let (id, pids) = &honest.remaining[0];
    assert_eq!(id, &lv.l3);
    assert!(!pids.is_empty());
    assert_ne!(ctl.state(&lv.l3), Some(ScopeState::Closed));
    assert!(
        ctl.ledger.used(&lv.l2).unwrap().memory_bytes > 0,
        "the charge is kept until observed"
    );
    // Defeat: acknowledge on an empty immediate scope. It reports complete while the processes live.
    ctl.set_defeat(NestDefeat::AckImmediateOnly);
    let wrong = ctl.close(&lv.l3);
    assert!(
        wrong.complete(),
        "the broken controller acknowledged: {wrong:?}"
    );
    let alive: Vec<_> = process_inventory(&format!("{marker}3"));
    assert!(
        !alive.is_empty(),
        "the independent /proc view shows the acknowledgement was false"
    );
    // Cleanup with an honest stop.
    let mut fx = s.state.lock().unwrap();
    fx.stop_leaves_descendants = false;
    stop_scope(&mut fx, &lv.l1);
}

// ---- a real SIGKILL of the supervisor ---------------------------------------

fn helper_env() -> Option<(PathBuf, PathBuf, PathBuf, String)> {
    Some((
        std::env::var_os("NEST_HELPER_SOCKET")?.into(),
        std::env::var_os("NEST_HELPER_JOURNAL")?.into(),
        std::env::var_os("NEST_HELPER_SIGNAL")?.into(),
        std::env::var("NEST_HELPER_MARKER").ok()?,
    ))
}

/// Not a test of its own: the supervisor the SIGKILL test spawns by re-running this test binary. Without the
/// helper environment it returns at once.
#[test]
fn supervisor_helper_entry() {
    let Some((sock, journal, signal, marker)) = helper_env() else {
        return;
    };
    let host = connect(&sock, features(false));
    let mut ctl = Controller::new(&host, "job", job_policy(4), Some(journal));
    let l1 = ctl
        .prepare("job", &level("l1", "/work/l1", &marker, 2, 1024, 256))
        .unwrap();
    ctl.activate(&l1).unwrap();
    let m2 = format!("{marker}2");
    let l2 = ctl
        .prepare(&l1, &level("l2", "/w/l2", &m2, 1, 256, 64))
        .unwrap();
    ctl.activate(&l2).unwrap();
    std::fs::write(&signal, b"about to spawn l3").unwrap();
    // The server holds this reply, so the supervisor is mid-spawn when it is killed.
    let m3 = format!("{marker}3");
    let _ = ctl.prepare(&l2, &level("l3slow", "/w/l3", &m3, 0, 64, 16));
    std::thread::sleep(Duration::from_secs(600));
}

#[test]
fn a_real_sigkill_of_the_supervisor_mid_spawn_restarts_from_the_journal_and_ends_every_process() {
    let marker = unique("sigkill");
    let s = serve("job", job_policy(4));
    s.state.lock().unwrap().slow = Some(("l3slow".into(), 4000));
    let dir = scratch("supervisor");
    let journal = dir.join("scopes.json");
    let signal = dir.join("signal");
    let exe = std::env::current_exe().unwrap();
    let me = module_path!().split_once("::").unwrap().1;
    let mut sup = Command::new(exe)
        .args([
            &format!("{me}::supervisor_helper_entry"),
            "--exact",
            "--test-threads=1",
            "--nocapture",
        ])
        .env("NEST_HELPER_SOCKET", &s.path)
        .env("NEST_HELPER_JOURNAL", &journal)
        .env("NEST_HELPER_SIGNAL", &signal)
        .env("NEST_HELPER_MARKER", &marker)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the supervisor at its third spawn", || signal.exists());
    // The third scope's held process exists on the server while its prepare is unanswered.
    wait_for("the third level's held process", || {
        !process_inventory(&format!("{marker}3")).is_empty()
    });
    // A real SIGKILL of the supervisor process.
    sup.kill().unwrap();
    let status = sup.wait().unwrap();
    assert_eq!(status.signal(), Some(9), "{status:?}");
    // Nothing was cleaned up by the kill: the children are still there.
    for m in [marker.clone(), format!("{marker}2"), format!("{marker}3")] {
        assert!(
            !process_inventory(&m).is_empty(),
            "{m}: alive after the supervisor died"
        );
    }
    // The journal survived and lists the in-flight scope (write-ahead).
    let rows: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(&journal).unwrap()).unwrap();
    let states: HashMap<String, String> = rows
        .iter()
        .map(|r| {
            (
                r["scope"].as_str().unwrap().into(),
                r["state"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(states.len(), 4, "{states:?}");
    assert!(states.values().any(|st| st == "Preparing"), "{states:?}");
    // A fresh supervisor restarts from the journal: it adopts nothing and ends every scope, deepest first. The
    // server finishes the held prepare first, so this call waits for it.
    let host = connect(&s.path, features(false));
    let (ids, rep) = Controller::recover(&host, &journal).unwrap();
    assert_eq!(ids.len(), 4);
    assert!(ids[0].matches('/').count() >= ids[1].matches('/').count());
    assert!(
        ids[0].contains("l3slow"),
        "the in-flight scope is ended first: {ids:?}"
    );
    assert!(rep.complete(), "{rep:?}");
    for m in [marker.clone(), format!("{marker}2"), format!("{marker}3")] {
        wait_for("no process after the restart", || {
            process_inventory(&m).is_empty()
        });
    }
    let _ = std::fs::remove_dir_all(dir);
}

// ---- in-place narrowing -----------------------------------------------------

#[test]
fn a_launcher_without_nest_narrow_makes_the_tightening_end_what_it_cannot_narrow() {
    let marker = unique("narrow-ends");
    let s = serve("job", job_policy(4));
    let host = connect(&s.path, features(false));
    let mut ctl = Controller::new(&host, "job", job_policy(4), None);
    let id = ctl
        .prepare("job", &hostile("n1", "/work/n1", &marker, 0))
        .unwrap();
    ctl.activate(&id).unwrap();
    // Wait for the whole subtree, not the first process. The held shell already carries the marker, so a tightening
    // then lands while the child is still starting, and the fixture's `/proc` sweep can miss a `sleep` that is being
    // forked or is inside `execve` (where it shows no environment).
    wait_for("both leaf processes", || {
        sleeping_leaves(&s.dir.to_string_lossy(), &id) == 2
    });
    // The adapter refuses by name and says what to do.
    let err = host.narrow(&id, ctl.policy(&id).unwrap()).unwrap_err();
    match &err {
        NestRefusal::Unsupported { field, reason } => {
            assert_eq!(field, "nest-narrow");
            assert!(reason.contains("not run: reinstall"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    assert!(s.state.lock().unwrap().narrowed.is_empty());
    // A tightening then ends the child with its subtree and observes it empty, and commits the next version.
    let mut next = ctl.policy("job").unwrap().clone();
    next.version = 2;
    next.bounds.memory_bytes = GIB;
    let rep = ctl.tighten("txn-1", "job", next.clone());
    // The job's own spawner cannot be narrowed either, so the fence stays up at the old version. Honest.
    assert!(rep.is_err(), "{rep:?}");
    assert_eq!(ctl.policy("job").unwrap().version, 1);
    wait_for("the child was ended", || {
        process_inventory(&marker).is_empty()
    });
}

#[test]
fn a_launcher_with_nest_narrow_and_a_server_that_serves_it_narrows_in_place() {
    let marker = unique("narrow-in-place");
    let s = serve("job", job_policy(4));
    let host = connect(&s.path, features(true));
    let mut ctl = Controller::new(&host, "job", job_policy(4), None);
    let id = ctl
        .prepare("job", &hostile("n1", "/work/n1", &marker, 0))
        .unwrap();
    ctl.activate(&id).unwrap();
    wait_for("the process", || !process_inventory(&marker).is_empty());
    let mut next = ctl.policy("job").unwrap().clone();
    next.version = 2;
    next.bounds.memory_bytes = 3 * GIB;
    let rep = ctl.tighten("txn-1", "job", next).unwrap();
    assert!(
        rep.complete() && rep.closed.is_empty(),
        "narrowed in place, nothing ended: {rep:?}"
    );
    assert_eq!(ctl.policy("job").unwrap().version, 2);
    assert_eq!(ctl.policy(&id).unwrap().version, 2);
    let narrowed = s.state.lock().unwrap().narrowed.clone();
    assert!(
        narrowed.iter().any(|(sc, v)| sc == &id && *v == 2),
        "{narrowed:?}"
    );
    assert!(
        !process_inventory(&marker).is_empty(),
        "the child still runs"
    );
    let rep = ctl.close(&id);
    assert!(rep.complete());
    wait_for("teardown", || process_inventory(&marker).is_empty());
}

// ---- grant host -------------------------------------------------------------

/// Runs the installed launcher for real as the invoking user under `FASTENV_HOST_GRANT=1`. A case that needs
/// a launcher feature the installed one lacks reports `not run: reinstall` by name.
#[test]
fn grant_host_the_installed_launcher_lists_what_the_nested_adapter_needs() {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        forge_test_skip::skipping!(
            "FASTENV_HOST_GRANT=1 is not set, so the installed fastenv-ns is not run"
        );
        return;
    }
    let features_installed =
        launcher_features(Path::new(LAUNCHER_PATH)).expect("the installed launcher runs");
    for need in REQUIRED_NEST_LAUNCHER_FEATURES {
        assert!(
            features_installed.iter().any(|f| f == need),
            "{features_installed:?} lacks {need}"
        );
    }
    // With the real feature list, the adapter proves nested support against the fixture server.
    let s = serve("job", job_policy(3));
    let host = connect(&s.path, features_installed.clone());
    assert_eq!(
        nested_support(host.wire_capabilities(), &features_installed),
        NestedSupport::Supported
    );
    // In-place narrowing by a real spawner needs nest-narrow. The installed launcher lists what it lists.
    if features_installed
        .iter()
        .any(|f| f == NARROW_LAUNCHER_FEATURE)
    {
        eprintln!(
            "part of the test not run: grant_host_nest_narrow_real_spawner: the launcher lists nest-narrow, but no client frame reaches a real fastenv spawner from ctl (ctl links no fastenv)"
        );
    } else {
        let err = host.narrow("job", &job_policy(3)).unwrap_err();
        assert_eq!(err.code(), "unsupported");
        eprintln!(
            "part of the test not run: grant_host_nest_narrow_in_place: the fastenv-ns installed at {LAUNCHER_PATH} does not list `{NARROW_LAUNCHER_FEATURE}`: reinstall"
        );
    }
    for newer in ["pinned-root", "relay"] {
        if !features_installed.iter().any(|f| f == newer) {
            eprintln!(
                "part of the test not run: grant_host_launcher_{newer}: the fastenv-ns installed at {LAUNCHER_PATH} does not list `{newer}`: reinstall"
            );
        }
    }
    // A real server does not serve the nested frames, and the probe names what is missing.
    if let Err(why) = nested_readiness(&Probe::from_env()) {
        assert!(why.starts_with("missing piece"), "{why}");
    }
}
