//! Tests for the `VolumeProvider` wire adapter. Advisory evidence: the server is a double that speaks the documented
//! version 1 frames (`crates/fastenv/docs/service-seam.md`, "The native agent volume frames, as implemented")
//! through the `WireIo` seam, and some tests send the same frames over a real unix socket. No fastenv server ran
//! here, because ctl links no fastenv code. The real server is driven by `crates/fastenv/tests/wire_agent_volumes.rs`
//! in the monorepo, with hand-written frames and a killed client process. No volume is mounted into a job.

use super::*;
use crate::native_agent_volumes::{
    login_volume_name, plan_worktree_copy, prepare_turn_volumes, reap_leftover_turn_volumes,
    worktree_volume_name, TreeEntry, TurnEnd, TurnVolumeRequest, LOGIN_VOLUME_BYTES,
};
use crate::native_wire::{UnixLines, WireIoError, WireScope};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const TOKEN: &str = "fgt1.volume-token";
const MAX_QUOTA: u64 = 4 << 30;

/// What the double does. Every field is one way a server can answer.
#[derive(Clone)]
struct Knobs {
    ops: Vec<&'static str>,
    /// Answer `agent_volume_create` for another volume name.
    create_other_name: bool,
    /// Answer the list without `complete`.
    list_incomplete: bool,
    /// Answer the list with a name that does not carry the prefix.
    list_foreign_name: bool,
    /// Answer the list for another prefix.
    list_other_prefix: bool,
    /// Fail to reply to a remove, as a server that died would.
    drop_reply_on_remove: bool,
    /// Refuse every put with this name, as a server whose volume filled would.
    refuse_put: Option<&'static str>,
}

impl Knobs {
    fn new() -> Knobs {
        Knobs {
            ops: REQUIRED_VOLUME_OPERATIONS.to_vec(),
            create_other_name: false,
            list_incomplete: false,
            list_foreign_name: false,
            list_other_prefix: false,
            drop_reply_on_remove: false,
            refuse_put: None,
        }
    }
    fn without(mut self, op: &str) -> Knobs {
        self.ops.retain(|o| *o != op);
        self
    }
}

#[derive(Default, Clone)]
struct Vol {
    quota: u64,
    used: u64,
    /// path -> (kind, bytes, chunk offsets seen)
    entries: BTreeMap<String, (String, Vec<u8>, Vec<u64>)>,
}

struct Fx {
    k: Knobs,
    vols: BTreeMap<String, Vol>,
    seen: Vec<String>,
}

fn ok(result: Value) -> Value {
    json!({"ok": true, "result": result})
}

fn refused(field: &str) -> Value {
    json!({"ok": false, "error": {"kind": "refused", "message": field,
        "refusal": {"field": field, "reason": "the server refused", "missing": Value::Null}}})
}

fn caps(k: &Knobs) -> Value {
    json!({
        "provider": "fixture", "backend_version": 1, "protocol_versions": [1],
        "tiers": ["grant"], "profiles": [], "credential_modes": ["none"],
        "operations": k.ops, "egress_endpoints": [], "disk": "hard", "volumes": true,
        "bounds": {"max_frame_bytes": crate::native_wire::MAX_FRAME_BYTES, "max_stream_buffer": 65536},
    })
}

fn clean(path: &str) -> Result<Vec<&str>, &'static str> {
    if path.is_empty() || path.starts_with('/') {
        return Err("path-escape");
    }
    let parts: Vec<&str> = path.split('/').collect();
    for p in &parts {
        if matches!(*p, "" | "." | "..") {
            return Err("path-escape");
        }
        if matches!(*p, ".ssh" | ".env" | "id_rsa") {
            return Err("path-secret");
        }
    }
    Ok(parts)
}

fn handle(fx: &mut Fx, line: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(line).expect("the adapter sends JSON");
    assert_eq!(v["token"], TOKEN, "every frame carries the token");
    if v.get("hello").is_some() {
        return Some(ok(json!({"version": 1, "capabilities": caps(&fx.k)})));
    }
    let q = v["query"].as_str().expect("a volume frame is a query");
    fx.seen.push(q.to_string());
    assert_eq!(v["protocol"], 1);
    assert!(v.get("scope").is_none(), "a volume frame names no scope");
    let name = v["name"].as_str().unwrap_or("").to_string();
    Some(match q {
        "agent_volume_create" => {
            let quota = v["quota_bytes"].as_u64().unwrap();
            if !name.starts_with(VOLUME_PREFIX) {
                return Some(refused("volume-name"));
            }
            if quota == 0 || quota > MAX_QUOTA {
                return Some(refused("volume-quota"));
            }
            if fx.vols.contains_key(&name) {
                return Some(refused("volume-exists"));
            }
            fx.vols.insert(
                name.clone(),
                Vol {
                    quota,
                    ..Vol::default()
                },
            );
            let answered = if fx.k.create_other_name {
                "ctl-agent-other".to_string()
            } else {
                name
            };
            // The server echoes the role it made the volume in, `worktree` when none was asked for.
            ok(json!({"name": answered, "quota_bytes": quota,
                "role": v["role"].as_str().unwrap_or("worktree")}))
        }
        "agent_volume_put" => {
            if let Some(f) = fx.k.refuse_put {
                return Some(refused(f));
            }
            let Some(vol) = fx.vols.get_mut(&name) else {
                return Some(refused("volume-absent"));
            };
            let path = v["path"].as_str().unwrap().to_string();
            let parts = match clean(&path) {
                Ok(p) => p,
                Err(f) => return Some(refused(f)),
            };
            let kind = v["kind"].as_str().unwrap().to_string();
            if parts.len() > 1
                && !vol
                    .entries
                    .contains_key(&parts[..parts.len() - 1].join("/"))
            {
                return Some(refused("parent-absent"));
            }
            match kind.as_str() {
                "dir" => {
                    vol.entries.insert(path.clone(), (kind, vec![], vec![]));
                }
                "symlink" => {
                    let target = v["target"].as_str().unwrap().to_string();
                    if clean(&target).is_err() {
                        return Some(refused("symlink-escapes-volume"));
                    }
                    vol.entries
                        .insert(path.clone(), (kind, target.into_bytes(), vec![]));
                }
                "file" => {
                    let off = v["offset"].as_u64().unwrap();
                    let hex = v["data_hex"].as_str().unwrap();
                    let data = if hex.is_empty() {
                        vec![]
                    } else {
                        crate::native_ci::unhex(hex).unwrap()
                    };
                    assert!(data.len() <= CHUNK_BYTES, "a chunk is within the bound");
                    if vol.used + data.len() as u64 > vol.quota {
                        return Some(refused("volume-quota-exceeded"));
                    }
                    let e = vol
                        .entries
                        .entry(path.clone())
                        .or_insert((kind, vec![], vec![]));
                    if e.1.len() as u64 != off {
                        return Some(refused("offset-mismatch"));
                    }
                    e.1.extend_from_slice(&data);
                    e.2.push(off);
                    vol.used += data.len() as u64;
                }
                _ => return Some(refused("kind")),
            }
            ok(
                json!({"name": name, "path": path, "used_bytes": vol.used, "entries": vol.entries.len()}),
            )
        }
        "agent_volume_remove" => {
            let removed = fx.vols.remove(&name).is_some();
            if fx.k.drop_reply_on_remove {
                return None;
            }
            ok(json!({"name": name, "removed": removed}))
        }
        "agent_volume_list" => {
            let prefix = v["prefix"].as_str().unwrap().to_string();
            let mut names: Vec<String> = fx
                .vols
                .keys()
                .filter(|n| n.starts_with(&prefix))
                .cloned()
                .collect();
            if fx.k.list_foreign_name {
                names.push("someone-elses".into());
            }
            let mut r =
                json!({"prefix": prefix, "volumes": names, "complete": !fx.k.list_incomplete});
            if fx.k.list_other_prefix {
                r["prefix"] = json!("ctl-agent-zzz");
            }
            ok(r)
        }
        other => panic!("the double serves no query {other}"),
    })
}

#[derive(Clone)]
struct Double(Arc<Mutex<Fx>>);

impl Double {
    fn new(k: Knobs) -> Double {
        Double(Arc::new(Mutex::new(Fx {
            k,
            vols: BTreeMap::new(),
            seen: vec![],
        })))
    }
    fn names(&self) -> Vec<String> {
        self.0.lock().unwrap().vols.keys().cloned().collect()
    }
    fn seen(&self) -> Vec<String> {
        self.0.lock().unwrap().seen.clone()
    }
    fn host(&self) -> WireHost<Double> {
        WireHost::connect(
            self.clone(),
            TOKEN,
            vec![],
            WireScope {
                deployment_id: "monorepo".into(),
            },
        )
        .unwrap()
    }
}

impl WireIo for Double {
    fn exchange(&mut self, line: &str) -> Result<String, WireIoError> {
        match handle(&mut self.0.lock().unwrap_or_else(|p| p.into_inner()), line) {
            Some(r) => Ok(r.to_string()),
            None => Err(WireIoError {
                sent: true,
                message: "the peer closed before replying".into(),
            }),
        }
    }
}

struct Tree {
    root: PathBuf,
    wt: PathBuf,
}
impl Tree {
    fn new(tag: &str) -> Tree {
        let root = std::env::temp_dir().join(format!("ctl-vol-wire-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("wt/src")).unwrap();
        fs::write(root.join("wt/a.txt"), b"hello").unwrap();
        fs::write(root.join("wt/src/b.rs"), b"fn main() {}").unwrap();
        fs::write(root.join("wt/empty"), b"").unwrap();
        std::os::unix::fs::symlink("src/b.rs", root.join("wt/link")).unwrap();
        let wt = root.join("wt");
        Tree { root, wt }
    }
    fn wt(&self) -> PathBuf {
        self.wt.clone()
    }
    fn req<'a>(&'a self, id: &'a str, max: u64) -> TurnVolumeRequest<'a> {
        TurnVolumeRequest {
            turn_id: id,
            worktrees_root: &self.root,
            worktree: &self.wt,
            max_bytes: max,
        }
    }
}
impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn manifest(t: &Tree) -> TreeManifest {
    plan_worktree_copy(&t.req("t", 1 << 20)).unwrap()
}

fn refusal_name<T>(r: Result<T, VolumeRefusal>) -> &'static str {
    match r {
        Ok(_) => "accepted",
        Err(e) => e.name,
    }
}

// ---- frame round trips ----------------------------------------------------------------------------------------

#[test]
fn create_import_list_and_remove_round_trip_every_frame() {
    let t = Tree::new("rt");
    let d = Double::new(Knobs::new());
    let h = d.host();
    h.create_volume("ctl-agent-t-wt", 1 << 20).unwrap();
    h.import_tree("ctl-agent-t-wt", &manifest(&t)).unwrap();
    {
        let g = d.0.lock().unwrap();
        let v = &g.vols["ctl-agent-t-wt"];
        assert_eq!(v.quota, 1 << 20);
        assert_eq!(v.entries["a.txt"].1, b"hello");
        assert_eq!(v.entries["src/b.rs"].1, b"fn main() {}");
        assert_eq!(v.entries["empty"].0, "file");
        assert_eq!(v.entries["src"].0, "dir");
        assert_eq!(
            v.entries["link"],
            ("symlink".into(), b"src/b.rs".to_vec(), vec![])
        );
    }
    assert_eq!(h.list_volumes("ctl-agent-").unwrap(), ["ctl-agent-t-wt"]);
    h.remove_volume("ctl-agent-t-wt").unwrap();
    h.remove_volume("ctl-agent-t-wt").unwrap();
    assert!(h.list_volumes("ctl-agent-").unwrap().is_empty());
    let seen = d.seen();
    for q in REQUIRED_VOLUME_OPERATIONS {
        assert!(seen.iter().any(|s| s == q), "{q} was sent: {seen:?}");
    }
}

#[test]
fn a_large_file_crosses_in_ordered_chunks_within_the_bound() {
    let t = Tree::new("chunk");
    let big: Vec<u8> = (0..(2 * CHUNK_BYTES + 17))
        .map(|i| (i % 251) as u8)
        .collect();
    fs::write(t.wt().join("big.bin"), &big).unwrap();
    let d = Double::new(Knobs::new());
    let h = d.host();
    h.create_volume("ctl-agent-t-wt", 1 << 20).unwrap();
    h.import_tree("ctl-agent-t-wt", &manifest(&t)).unwrap();
    let g = d.0.lock().unwrap();
    let e = &g.vols["ctl-agent-t-wt"].entries["big.bin"];
    assert_eq!(e.1, big);
    assert_eq!(e.2, [0, CHUNK_BYTES as u64, 2 * CHUNK_BYTES as u64]);
}

#[test]
fn a_file_of_exactly_one_chunk_is_not_sent_twice() {
    let t = Tree::new("exact");
    fs::write(t.wt().join("one.bin"), vec![7u8; CHUNK_BYTES]).unwrap();
    let d = Double::new(Knobs::new());
    let h = d.host();
    h.create_volume("ctl-agent-t-wt", 1 << 20).unwrap();
    h.import_tree("ctl-agent-t-wt", &manifest(&t)).unwrap();
    assert_eq!(
        d.0.lock().unwrap().vols["ctl-agent-t-wt"].entries["one.bin"].2,
        [0]
    );
}

#[test]
fn an_oversize_quota_is_refused_by_name_and_makes_no_volume() {
    let d = Double::new(Knobs::new());
    let h = d.host();
    assert_eq!(
        refusal_name(h.create_volume("ctl-agent-t-wt", MAX_QUOTA + 1)),
        "volume-quota"
    );
    assert_eq!(
        refusal_name(h.create_volume("ctl-agent-t-wt", 0)),
        "volume-quota"
    );
    assert_eq!(refusal_name(h.create_volume("not-ours", 5)), "volume-name");
    assert!(d.names().is_empty());
    // Through the turn: a worktree bound over what the provider allows leaves nothing behind.
    let t = Tree::new("big-quota");
    assert_eq!(
        refusal_name(prepare_turn_volumes(&h, &t.req("t", MAX_QUOTA + 1))),
        "volume-quota"
    );
    assert!(d.names().is_empty(), "left: {:?}", d.names());
}

#[test]
fn a_path_escape_and_a_secret_path_are_refused_by_name_from_the_server() {
    let d = Double::new(Knobs::new());
    let h = d.host();
    h.create_volume("ctl-agent-t-wt", 1 << 20).unwrap();
    let hostile = |rel: &str, kind: EntryKind| TreeManifest {
        root: PathBuf::from("/nonexistent"),
        entries: vec![TreeEntry {
            rel: PathBuf::from(rel),
            kind,
        }],
        total_bytes: 0,
    };
    for rel in ["../escape", "/abs", "a/../b"] {
        assert_eq!(
            refusal_name(h.import_tree("ctl-agent-t-wt", &hostile(rel, EntryKind::Dir))),
            "path-escape",
            "{rel}"
        );
    }
    assert_eq!(
        refusal_name(h.import_tree("ctl-agent-t-wt", &hostile(".ssh", EntryKind::Dir))),
        "path-secret"
    );
    let link = EntryKind::Symlink {
        target: PathBuf::from("../../outside"),
    };
    assert_eq!(
        refusal_name(h.import_tree("ctl-agent-t-wt", &hostile("l", link))),
        "symlink-escapes-volume"
    );
    assert!(d.0.lock().unwrap().vols["ctl-agent-t-wt"]
        .entries
        .is_empty());
}

#[test]
fn a_byte_total_over_the_quota_is_refused_by_name() {
    let t = Tree::new("quota");
    let d = Double::new(Knobs::new());
    let h = d.host();
    h.create_volume("ctl-agent-t-wt", 8).unwrap();
    assert_eq!(
        refusal_name(h.import_tree("ctl-agent-t-wt", &manifest(&t))),
        "volume-quota-exceeded"
    );
}

#[test]
fn a_malformed_answer_is_refused_never_trusted() {
    let mut k = Knobs::new();
    k.create_other_name = true;
    assert_eq!(
        refusal_name(Double::new(k).host().create_volume("ctl-agent-t-wt", 5)),
        "volume-provider-malformed"
    );
    type Turn = fn(&mut Knobs);
    let cases: [(Turn, &str); 3] = [
        (|k| k.list_incomplete = true, "an incomplete list"),
        (|k| k.list_foreign_name = true, "a name off the prefix"),
        (|k| k.list_other_prefix = true, "a list for another prefix"),
    ];
    for (knob, what) in cases {
        let mut k = Knobs::new();
        knob(&mut k);
        let d = Double::new(k);
        d.host().create_volume("ctl-agent-t-wt", 5).unwrap();
        // A list that was not observed is an error, never an empty list the reaper would act on.
        assert_eq!(
            refusal_name(d.host().list_volumes("ctl-agent-")),
            "volume-provider-malformed",
            "{what}"
        );
        assert_eq!(
            refusal_name(reap_leftover_turn_volumes(&d.host()).map(|_| ())),
            "volume-provider-malformed",
            "{what}"
        );
    }
}

#[test]
fn a_server_that_does_not_list_a_frame_is_unsupported_by_name() {
    for op in REQUIRED_VOLUME_OPERATIONS {
        let d = Double::new(Knobs::new().without(op));
        let h = d.host();
        let err = volume_host_support(h.wire_capabilities()).unwrap_err();
        assert!(err.contains(op), "{err}");
        let r = match op {
            "agent_volume_create" => h.create_volume("ctl-agent-a", 1),
            "agent_volume_remove" => h.remove_volume("ctl-agent-a"),
            "agent_volume_list" => h.list_volumes("ctl-agent-").map(|_| ()),
            _ => {
                // put is only sent by an import.
                let t = Tree::new("unsup");
                h.create_volume("ctl-agent-a", 1 << 20).unwrap();
                h.import_tree("ctl-agent-a", &manifest(&t))
            }
        };
        assert_eq!(refusal_name(r), "volume-provider-unsupported", "{op}");
    }
    assert!(volume_host_support(Double::new(Knobs::new()).host().wire_capabilities()).is_ok());
}

#[test]
fn a_file_that_changes_after_the_listing_is_refused() {
    let t = Tree::new("changed");
    let m = manifest(&t);
    // It shrinks, then it grows, then it becomes a symlink to another file.
    let d = Double::new(Knobs::new());
    let h = d.host();
    h.create_volume("ctl-agent-t-wt", 1 << 20).unwrap();
    fs::write(t.wt().join("a.txt"), b"hi").unwrap();
    assert_eq!(
        refusal_name(h.import_tree("ctl-agent-t-wt", &m)),
        "worktree-changed"
    );
    fs::write(t.wt().join("a.txt"), b"hello world, much longer").unwrap();
    let d = Double::new(Knobs::new());
    let h = d.host();
    h.create_volume("ctl-agent-t-wt", 1 << 20).unwrap();
    assert_eq!(
        refusal_name(h.import_tree("ctl-agent-t-wt", &m)),
        "worktree-changed"
    );
    fs::remove_file(t.wt().join("a.txt")).unwrap();
    std::os::unix::fs::symlink("src/b.rs", t.wt().join("a.txt")).unwrap();
    let d = Double::new(Knobs::new());
    let h = d.host();
    h.create_volume("ctl-agent-t-wt", 1 << 20).unwrap();
    assert_eq!(
        refusal_name(h.import_tree("ctl-agent-t-wt", &m)),
        "worktree-changed"
    );
}

#[test]
fn the_token_never_reaches_an_error() {
    let mut k = Knobs::new();
    k.drop_reply_on_remove = true;
    let e = Double::new(k)
        .host()
        .remove_volume("ctl-agent-a")
        .unwrap_err();
    assert!(!format!("{e:?}").contains(TOKEN));
    assert_eq!(e.name, "volume-provider-unknown");
}

// ---- cleanup on every end ----------------------------------------------------------------------------------------

#[test]
fn both_volumes_are_made_and_removed_on_a_normal_failed_and_cancelled_end() {
    for end in [TurnEnd::Completed, TurnEnd::Failed, TurnEnd::Cancelled] {
        let t = Tree::new("ends");
        let d = Double::new(Knobs::new());
        let h = d.host();
        let v = prepare_turn_volumes(&h, &t.req("turn1", 1 << 20)).unwrap();
        assert_eq!(
            d.names(),
            [login_volume_name("turn1"), worktree_volume_name("turn1")]
        );
        {
            let g = d.0.lock().unwrap();
            assert_eq!(
                g.vols[&login_volume_name("turn1")].quota,
                LOGIN_VOLUME_BYTES
            );
            assert!(g.vols[&login_volume_name("turn1")].entries.is_empty());
            assert!(g.vols[&worktree_volume_name("turn1")]
                .entries
                .contains_key("a.txt"));
        }
        v.finish(end).unwrap();
        assert!(d.names().is_empty(), "{end:?} leaked {:?}", d.names());
    }
}

#[test]
fn a_panic_mid_turn_removes_both_volumes_over_the_wire() {
    let t = Tree::new("panic");
    let d = Double::new(Knobs::new());
    let h = d.host();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _v = prepare_turn_volumes(&h, &t.req("turn1", 1 << 20)).unwrap();
        panic!("turn killed mid-run");
    }));
    assert!(r.is_err());
    assert!(d.names().is_empty(), "leaked: {:?}", d.names());
}

#[test]
fn a_failed_import_removes_what_was_created() {
    let t = Tree::new("fail-import");
    let mut k = Knobs::new();
    k.refuse_put = Some("volume-quota-exceeded");
    let d = Double::new(k);
    let h = d.host();
    // The server refuses the first entry: the turn must leave nothing, and the refusal keeps its name.
    assert_eq!(
        refusal_name(prepare_turn_volumes(&h, &t.req("turn1", 1 << 20))),
        "volume-quota-exceeded"
    );
    assert!(d.names().is_empty(), "leaked: {:?}", d.names());
}

#[test]
fn a_removal_the_server_never_answered_is_not_a_clean_end() {
    let t = Tree::new("no-reply");
    let mut k = Knobs::new();
    k.drop_reply_on_remove = true;
    let d = Double::new(k);
    let h = d.host();
    let v = prepare_turn_volumes(&h, &t.req("turn1", 1 << 20)).unwrap();
    let e = v.finish(TurnEnd::Completed).unwrap_err();
    assert_eq!(e.name, "volume-removal-failed");
}

// ---- a real unix socket, a dead process and the reaper --------------------------------------------------------

/// A server on a unix socket that serves every connection from one shared state, as the daemon does.
fn serve(dir: &Path, d: &Double) -> PathBuf {
    let path = dir.join("fastenv.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let state = d.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { return };
            let state = state.clone();
            std::thread::spawn(move || {
                let mut w = conn.try_clone().unwrap();
                for line in BufReader::new(conn).lines() {
                    let Ok(line) = line else { return };
                    let Some(reply) = handle(&mut state.0.lock().unwrap(), &line) else {
                        return;
                    };
                    if writeln!(w, "{reply}").is_err() {
                        return;
                    }
                }
            });
        }
    });
    path
}

fn connect(path: &Path) -> WireHost<UnixLines> {
    WireHost::connect(
        UnixLines::connect(path).unwrap(),
        TOKEN,
        vec![],
        WireScope {
            deployment_id: "monorepo".into(),
        },
    )
    .unwrap()
}

#[test]
fn the_frames_cross_a_real_unix_socket_and_a_new_connection_reaps_a_dead_turn() {
    let t = Tree::new("sock");
    let d = Double::new(Knobs::new());
    let path = serve(&t.root, &d);
    let first = connect(&path);
    let v = prepare_turn_volumes(&first, &t.req("turn1", 1 << 20)).unwrap();
    std::mem::forget(v); // the process died: no finish, no drop
    drop(first);
    assert_eq!(
        d.names(),
        [login_volume_name("turn1"), worktree_volume_name("turn1")]
    );
    // A restarted process connects anew and reaps.
    let second = connect(&path);
    let gone = reap_leftover_turn_volumes(&second).unwrap();
    assert_eq!(
        gone,
        [login_volume_name("turn1"), worktree_volume_name("turn1")]
    );
    assert!(d.names().is_empty());
}

/// Defeat run: without the reaper a dead turn's volumes stay, so the leak assertion of the test above fails.
#[test]
fn defeat_run_skipping_the_reaper_leaks_a_dead_turns_volumes() {
    let t = Tree::new("sock-defeat");
    let d = Double::new(Knobs::new());
    let path = serve(&t.root, &d);
    let first = connect(&path);
    let v = prepare_turn_volumes(&first, &t.req("turn1", 1 << 20)).unwrap();
    std::mem::forget(v);
    drop(first);
    let _second = connect(&path);
    // No reap here.
    assert_eq!(d.names().len(), 2, "the defeat must leave the leak");
    // The reaper, run now, is what clears it.
    reap_leftover_turn_volumes(&connect(&path)).unwrap();
    assert!(d.names().is_empty());
}

// ---- the login home and the read-back (`native-agent-volume-login-and-readback`) ---------------------------------

/// A double for the two new frame shapes only. It answers the documented frames and records what it was sent.
#[derive(Clone)]
struct ReadDouble {
    sent: Arc<Mutex<Vec<Value>>>,
    /// Pages of tree entries to answer, in order.
    pages: Arc<Mutex<Vec<Value>>>,
    file: Vec<u8>,
}

impl WireIo for ReadDouble {
    fn exchange(&mut self, line: &str) -> Result<String, WireIoError> {
        let v: Value = serde_json::from_str(line).unwrap();
        if v.get("hello").is_some() {
            let mut k = Knobs::new();
            k.ops.push("agent_volume_read");
            return Ok(ok(json!({"version": 1, "capabilities": caps(&k)})).to_string());
        }
        self.sent.lock().unwrap().push(v.clone());
        let r = match (v["query"].as_str().unwrap(), v["what"].as_str()) {
            ("agent_volume_create", _) => {
                ok(json!({"name": v["name"], "quota_bytes": v["quota_bytes"],
                "role": v["role"].as_str().unwrap_or("worktree")}))
            }
            ("agent_volume_put", _) => ok(json!({"name": v["name"], "path": v["path"]})),
            ("agent_volume_read", Some("tree")) => ok(self.pages.lock().unwrap().remove(0)),
            ("agent_volume_read", Some("file")) => {
                let off = v["offset"].as_u64().unwrap() as usize;
                let end = (off + 4).min(self.file.len());
                ok(
                    json!({"data_hex": crate::native_ci::hex(&self.file[off..end]),
                    "complete": end == self.file.len()}),
                )
            }
            other => panic!("{other:?}"),
        };
        Ok(r.to_string())
    }
}

fn read_host(pages: Vec<Value>, file: &[u8]) -> (WireHost<ReadDouble>, Arc<Mutex<Vec<Value>>>) {
    let sent = Arc::new(Mutex::new(vec![]));
    let io = ReadDouble {
        sent: Arc::clone(&sent),
        pages: Arc::new(Mutex::new(pages)),
        file: file.to_vec(),
    };
    let h = WireHost::connect(
        io,
        TOKEN,
        vec![],
        WireScope {
            deployment_id: "monorepo".into(),
        },
    )
    .unwrap();
    (h, sent)
}

#[test]
fn the_login_is_delivered_only_to_the_login_path_of_a_login_role_volume() {
    let (h, sent) = read_host(vec![], b"");
    h.create_login_volume("ctl-agent-t-home", 1 << 20).unwrap();
    h.deliver_login_file("ctl-agent-t-home", b"synthetic-not-a-login")
        .unwrap();
    let sent = sent.lock().unwrap();
    assert_eq!(sent[0]["role"], "login");
    assert_eq!(sent[1]["path"], ".claude");
    assert_eq!(sent[2]["path"], LOGIN_FILE_PATH);
    assert_eq!(
        sent[2]["data_hex"],
        crate::native_ci::hex(b"synthetic-not-a-login")
    );
}

#[test]
fn the_copy_reads_back_across_pages_and_a_file_is_checked_against_its_sha256() {
    let body = b"edited bytes".to_vec();
    let sum = sha256_of(&body);
    let page1 = json!({"entries": [{"path": "a", "kind": "dir", "mode": "755"}], "complete": false, "next": "a"});
    let page2 = json!({"entries": [{"path": "a/f", "kind": "file", "size": 12, "mode": "644", "sha256": sum}],
        "complete": true, "next": null});
    let (h, sent) = read_host(vec![page1, page2], &body);
    let tree = h.read_tree("ctl-agent-t-wt").unwrap();
    assert_eq!(tree.len(), 2);
    assert_eq!(sent.lock().unwrap()[1]["after"], "a");
    assert_eq!(h.read_file("ctl-agent-t-wt", &tree[1]).unwrap(), body);
    // Defeat: a listing whose sha256 is not the bytes' is refused.
    let mut wrong = tree[1].clone();
    wrong.sha256 = "00".repeat(32);
    assert_eq!(
        refusal_name(h.read_file("ctl-agent-t-wt", &wrong)),
        "read-changed"
    );
}

#[test]
fn a_page_that_does_not_advance_is_refused() {
    let p = json!({"entries": [], "complete": false, "next": "a"});
    let (h, _) = read_host(vec![p.clone(), p.clone(), p], b"");
    assert_eq!(
        refusal_name(h.read_tree("ctl-agent-t-wt")),
        "volume-provider-malformed"
    );
}
