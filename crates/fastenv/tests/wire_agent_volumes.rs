// wire_agent_volumes.rs — the native agent volume frames of the version 1 wire, driven over a real unix socket
// against the real in-process server and a real directory (feature `ctl-native-agent-volume-wire`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "The native agent volume frames, as implemented"
//   - ctl/docs/architecture.md, "The native agent sandbox" (the client of these frames)
//
// What is real here: the server, the token gate, the capability report, the socket, the volume directory on disk
// and a client PROCESS that is killed mid-turn. What is a fixture: the host (cgroups are files). ctl's own
// `VolumeProvider` is NOT linked here (ctl links no fastenv code, rule 3), so these tests speak the documented
// frames by hand, the same ones `ctl/crates/sandbox/src/native_agent_volume_wire.rs` sends. No volume is mounted
// into a job: nothing here observes a job reading or writing a volume.
//
// Defeat runs: `defeat_run_a_server_without_the_switch_lists_nothing_and_refuses_each_frame` (the switch is
// load-bearing) and `defeat_run_skipping_the_reaper_leaks_the_volumes_of_a_killed_client` (the reaper is).

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::socket_grant::{Enrollment, Grant, Peer};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

const PRINCIPAL: &str = "agent-user";
const DEPLOYMENT: &str = "monorepo";
const JOB: &str = "agent-job";

struct Rig {
    _tmp: tempfile::TempDir,
    sock: std::path::PathBuf,
    token: String,
    /// `Config::dir`: the volumes live under `<state>/agent-volumes`.
    state: std::path::PathBuf,
    server: Arc<wire_server::Server>,
}

fn peer_of(pid: u32) -> Peer {
    let seen = fastenv::recovery::observe_proc(Path::new("/proc"), pid)
        .unwrap()
        .unwrap();
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    Peer {
        uid,
        pid,
        start_time: seen.start_time,
        cgroup: seen.cgroup,
    }
}

fn grant_of(granted: &[&str]) -> Grant {
    let set = |v: &[&str]| -> BTreeSet<String> { v.iter().map(|s| s.to_string()).collect() };
    Grant {
        ops: set(granted),
        deployments: set(&[DEPLOYMENT]),
        services: set(&[JOB]),
        images: BTreeSet::new(),
        endpoints: BTreeSet::new(),
        mounts: BTreeSet::new(),
        tiers: BTreeSet::new(),
        profiles: BTreeSet::new(),
        ceilings: Default::default(),
        mutation_budget: None,
        // SCOUT(fastenv-one-verb-reader-for-gate-and-server) REMOVE: drop this `delegate` field when Grant.delegate is deleted.
        delegate: false,
    }
}

fn rig(volumes: bool, granted: &[&str]) -> Rig {
    let base = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let tmp = tempfile::Builder::new()
        .prefix("fe-wireagent-")
        .tempdir_in(base)
        .unwrap();
    let host = fixture::Host::new(&tmp.path().join("host")).unwrap();
    let job = tmp.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let mut cfg = wire_server::Config::new(
        tmp.path().join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.agent_volumes = volumes;
    let server = wire_server::Server::open(
        cfg,
        Arc::new(PlainHold {
            dir: job,
            defeat: None,
        }),
        Box::new(host.probe()),
    )
    .unwrap();
    let peer = peer_of(std::process::id());
    server
        .authority()
        .enroll(Enrollment::controller(
            PRINCIPAL,
            &peer,
            &host_boot_id().unwrap(),
        ))
        .unwrap();
    let issued = server
        .authority()
        .issue_root(PRINCIPAL, "job-wire-agent", grant_of(granted), None, None)
        .expect("issue the caller's token");
    let sock = tmp.path().join("s");
    let listener = fastenv::service::bind(&sock).expect("bind the socket");
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = serving.serve(listener);
    });
    Rig {
        token: issued.token.expose().to_owned(),
        state: tmp.path().join("state"),
        server,
        _tmp: tmp,
        sock,
    }
}

fn call_at(sock: &Path, token: &str, mut line: Value) -> Value {
    let s = UnixStream::connect(sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut w = s.try_clone().unwrap();
    line["token"] = Value::String(token.to_owned());
    writeln!(w, "{line}").unwrap();
    let mut out = String::new();
    BufReader::new(s).read_line(&mut out).unwrap();
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("reply {out:?}: {e}"))
}

impl Rig {
    fn call(&self, line: Value) -> Value {
        call_at(&self.sock, &self.token, line)
    }

    fn operations(&self) -> Vec<String> {
        let v = self.call(json!({"op": "capabilities", "hello": {"versions": [1]}}));
        assert_eq!(v["ok"], true, "{v}");
        v["result"]["capabilities"]["operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o.as_str().unwrap().to_owned())
            .collect()
    }
}

const ALL: [&str; 6] = [
    "capabilities",
    "agent_volume_read",
    "agent_volume_create",
    "agent_volume_put",
    "agent_volume_remove",
    "agent_volume_list",
];
const WT: &str = "ctl-agent-turn1-wt";
const HOME_VOL: &str = "ctl-agent-turn1-home";

fn create(sock: &Path, token: &str, name: &str, quota: u64) -> Value {
    call_at(
        sock,
        token,
        json!({"protocol": 1, "query": "agent_volume_create", "name": name, "quota_bytes": quota}),
    )
}

fn put(sock: &Path, token: &str, name: &str, path: &str, kind: &str, extra: Value) -> Value {
    let mut v = json!({"protocol": 1, "query": "agent_volume_put", "name": name, "path": path, "kind": kind});
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    call_at(sock, token, v)
}

fn list(sock: &Path, token: &str) -> Vec<String> {
    let v = call_at(
        sock,
        token,
        json!({"protocol": 1, "query": "agent_volume_list", "prefix": "ctl-agent-"}),
    );
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["result"]["complete"], true, "{v}");
    v["result"]["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap().to_owned())
        .collect()
}

fn remove(sock: &Path, token: &str, name: &str) -> Value {
    call_at(
        sock,
        token,
        json!({"protocol": 1, "query": "agent_volume_remove", "name": name}),
    )
}

/// The restart reaper, as ctl's `reap_leftover_turn_volumes` runs it: list the prefix, remove each.
fn reap(sock: &Path, token: &str) -> Vec<String> {
    let names = list(sock, token);
    for n in &names {
        let r = remove(sock, token, n);
        assert_eq!(r["ok"], true, "{r}");
    }
    names
}

/// The volume directories on disk, whatever the server says: the leak test reads the disk, not the wire.
fn on_disk(state: &Path) -> Vec<String> {
    let root = fastenv::agent_volume_wire::store_root(state);
    let mut out = vec![];
    if let Ok(principals) = std::fs::read_dir(root) {
        for p in principals.flatten() {
            for v in std::fs::read_dir(p.path()).unwrap().flatten() {
                out.push(v.file_name().to_string_lossy().into_owned());
            }
        }
    }
    out.sort();
    out
}

/// The one principal directory under the store.
fn principal_dir(state: &Path) -> std::path::PathBuf {
    std::fs::read_dir(fastenv::agent_volume_wire::store_root(state))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}

fn file_chunk(off: u64, data: &[u8]) -> Value {
    json!({"offset": off, "data_hex": hex::encode(data)})
}

/// Both volumes of a turn, with a worktree entry in the first. Returns when every frame was served.
fn make_turn(sock: &Path, token: &str) {
    assert_eq!(create(sock, token, WT, 1 << 20)["ok"], true);
    assert_eq!(put(sock, token, WT, "src", "dir", json!({}))["ok"], true);
    let f = put(
        sock,
        token,
        WT,
        "src/a.txt",
        "file",
        file_chunk(0, b"hello"),
    );
    assert_eq!(f["ok"], true, "{f}");
    assert_eq!(create(sock, token, HOME_VOL, 64 << 20)["ok"], true);
}

#[test]
fn a_configured_server_lists_the_volume_frames() {
    let r = rig(true, &ALL);
    let ops = r.operations();
    for q in fastenv::agent_volume_wire::AGENT_VOLUME_QUERIES {
        assert!(ops.iter().any(|o| o == q), "{q} is listed: {ops:?}");
    }
}

#[test]
fn both_volumes_are_created_filled_listed_and_removed_on_a_normal_end() {
    let r = rig(true, &ALL);
    make_turn(&r.sock, &r.token);
    assert_eq!(on_disk(&r.state), [HOME_VOL, WT]);
    assert_eq!(list(&r.sock, &r.token), [HOME_VOL, WT]);
    assert_eq!(
        std::fs::read(principal_dir(&r.state).join(WT).join("tree/src/a.txt")).unwrap(),
        b"hello"
    );
    for n in [WT, HOME_VOL] {
        let v = remove(&r.sock, &r.token, n);
        assert_eq!(v["result"]["removed"], true, "{v}");
    }
    assert!(on_disk(&r.state).is_empty());
    // Removing an absent volume has nothing to remove.
    assert_eq!(remove(&r.sock, &r.token, WT)["result"]["removed"], false);
}

#[test]
fn refusals_cross_the_wire_by_name_and_write_nothing() {
    let r = rig(true, &ALL);
    let (s, t) = (&r.sock, &r.token);
    let name = |v: &Value| {
        v["error"]["refusal"]["field"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    };
    // An oversize quota is refused, never clamped.
    let v = create(s, t, WT, fastenv::agent_volume_wire::MAX_VOLUME_BYTES + 1);
    assert_eq!(name(&v), "volume-quota", "{v}");
    assert!(on_disk(&r.state).is_empty());
    // A malformed frame.
    let v = call_at(
        s,
        t,
        json!({"protocol": 1, "query": "agent_volume_create", "name": WT}),
    );
    assert_eq!(name(&v), "quota_bytes", "{v}");
    let v = create(s, t, "not-ours", 10);
    assert_eq!(name(&v), "volume-name", "{v}");
    assert_eq!(create(s, t, WT, 4)["ok"], true);
    // Path escapes and secrets.
    for p in ["../x", "/etc/passwd", "a/../b"] {
        let v = put(s, t, WT, p, "dir", json!({}));
        assert_eq!(name(&v), "path-escape", "{p}: {v}");
    }
    let v = put(s, t, WT, ".ssh", "dir", json!({}));
    assert_eq!(name(&v), "path-secret", "{v}");
    let v = put(
        s,
        t,
        WT,
        "l",
        "symlink",
        json!({"target": "../../outside/shadow"}),
    );
    assert_eq!(name(&v), "symlink-escapes-volume", "{v}");
    // A byte total over the quota.
    let v = put(s, t, WT, "big", "file", file_chunk(0, b"12345"));
    assert_eq!(name(&v), "volume-quota-exceeded", "{v}");
    assert_eq!(
        std::fs::read_dir(principal_dir(&r.state).join(WT).join("tree"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn an_op_outside_the_grant_is_refused_by_the_gate() {
    let narrow = rig(true, &["capabilities", "agent_volume_list"]);
    let v = create(&narrow.sock, &narrow.token, WT, 10);
    assert_eq!(v["error"]["kind"], "refused", "{v}");
    assert!(on_disk(&narrow.state).is_empty());
    assert!(list(&narrow.sock, &narrow.token).is_empty());
}

#[test]
fn defeat_run_a_server_without_the_switch_lists_nothing_and_refuses_each_frame() {
    let off = rig(false, &ALL);
    let ops = off.operations();
    assert!(
        !ops.iter().any(|o| o.starts_with("agent_volume_")),
        "{ops:?}"
    );
    let v = create(&off.sock, &off.token, WT, 10);
    assert_eq!(v["error"]["kind"], "refused", "{v}");
    assert!(on_disk(&off.state).is_empty());
    let on = rig(true, &ALL);
    assert_eq!(create(&on.sock, &on.token, WT, 10)["ok"], true);
}

/// The client process. A parent test spawns the test binary on this test with `FE_VOLUME_CHILD` set to the
/// socket path and the file the token will appear in. The daemon admits only an enrolled peer process, so the
/// parent enrolls this process under the principal first. It creates both volumes and then waits to be killed,
/// the way a ctl process dies in the middle of a turn. Without the variable it does nothing.
#[test]
fn client_process_for_the_kill_test() {
    let Ok(spec) = std::env::var("FE_VOLUME_CHILD") else {
        return;
    };
    let (sock, token_file) = spec.split_once('\n').expect("sock and token file");
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let token = loop {
        if let Ok(t) = std::fs::read_to_string(token_file) {
            if t.ends_with('\n') {
                break t.trim().to_owned();
            }
        }
        assert!(std::time::Instant::now() < deadline, "no token arrived");
        std::thread::sleep(Duration::from_millis(20));
    };
    make_turn(Path::new(sock), &token);
    std::thread::sleep(Duration::from_secs(600));
}

/// Spawn the client, enroll it, wait until its volumes are on disk, then SIGKILL it. No cleanup frame ever
/// runs. Afterwards the test process is enrolled again: it is the restarted client.
fn kill_a_client_mid_turn(r: &Rig) {
    let exe = std::env::current_exe().unwrap();
    let log = r.state.join("client.log");
    let token_file = r.state.join("client.token");
    let out = std::fs::File::create(&log).unwrap();
    let mut child = std::process::Command::new(exe)
        .args([
            "--exact",
            "client_process_for_the_kill_test",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(
            "FE_VOLUME_CHILD",
            format!("{}\n{}", r.sock.display(), token_file.display()),
        )
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .spawn()
        .unwrap();
    let boot = host_boot_id().unwrap();
    r.server
        .authority()
        .enroll(Enrollment::controller(
            PRINCIPAL,
            &peer_of(child.id()),
            &boot,
        ))
        .unwrap();
    let issued = r
        .server
        .authority()
        .issue_root(PRINCIPAL, "job-wire-child", grant_of(&ALL), None, None)
        .expect("issue the client's token");
    std::fs::write(&token_file, format!("{}\n", issued.token.expose())).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while on_disk(&r.state) != [HOME_VOL, WT] {
        assert!(
            std::time::Instant::now() < deadline,
            "the client never made its volumes"
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "the client ended on its own: {}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    r.server
        .authority()
        .enroll(Enrollment::controller(
            PRINCIPAL,
            &peer_of(std::process::id()),
            &boot,
        ))
        .unwrap();
}

#[test]
fn a_killed_client_leaves_both_volumes_and_the_reaper_removes_them() {
    let r = rig(true, &ALL);
    kill_a_client_mid_turn(&r);
    assert_eq!(
        on_disk(&r.state),
        [HOME_VOL, WT],
        "the dead client left both"
    );
    // A restarted client (a new connection) finds them and removes them.
    assert_eq!(reap(&r.sock, &r.token), [HOME_VOL, WT]);
    assert!(on_disk(&r.state).is_empty(), "the reaper left a volume");
    assert!(list(&r.sock, &r.token).is_empty());
}

/// Defeat run: skip the reaper and the leak it exists for is still on the disk, so the leak assertion of the test
/// above would fail when the reaper is skipped.
#[test]
fn defeat_run_skipping_the_reaper_leaks_the_volumes_of_a_killed_client() {
    let r = rig(true, &ALL);
    kill_a_client_mid_turn(&r);
    // No reap here.
    let left = on_disk(&r.state);
    assert_eq!(left, [HOME_VOL, WT], "the defeat must leave the leak");
    // Only now clean up, so the rig leaves nothing.
    reap(&r.sock, &r.token);
    assert!(on_disk(&r.state).is_empty());
}

// ---- the login home and the read-back (feature `native-agent-volume-login-and-readback`) --------------------
//
// The fake login below is a synthetic string. No test here reads a host credential file or reports a live login.

const FAKE_LOGIN: &[u8] = b"{\"synthetic\":\"not-a-login\"}";
const LOGIN_PATH: &str = ".claude/.credentials.json";

fn create_login(sock: &Path, token: &str, name: &str) -> Value {
    call_at(
        sock,
        token,
        json!({"protocol": 1, "query": "agent_volume_create", "name": name, "quota_bytes": 1 << 20, "role": "login"}),
    )
}

fn read(sock: &Path, token: &str, body: Value) -> Value {
    let mut v = json!({"protocol": 1, "query": "agent_volume_read"});
    for (k, x) in body.as_object().unwrap() {
        v[k] = x.clone();
    }
    call_at(sock, token, v)
}

fn refusal_of(v: &Value) -> String {
    v["error"]["refusal"]["field"]
        .as_str()
        .unwrap_or("")
        .to_owned()
}

fn deliver_login(sock: &Path, token: &str, vol: &str) -> Value {
    let d = put(sock, token, vol, ".claude", "dir", json!({}));
    assert_eq!(d["ok"], true, "{d}");
    put(
        sock,
        token,
        vol,
        LOGIN_PATH,
        "file",
        file_chunk(0, FAKE_LOGIN),
    )
}

#[test]
fn the_login_file_lands_only_in_the_login_volume_over_the_wire() {
    let r = rig(true, &ALL);
    let (s, t) = (&r.sock, &r.token);
    assert_eq!(create(s, t, WT, 1 << 20)["ok"], true);
    let made = create_login(s, t, HOME_VOL);
    assert_eq!(made["result"]["role"], "login", "{made}");
    // The worktree copy refuses the login, and nothing of it is on the disk.
    put(s, t, WT, ".claude", "dir", json!({}));
    let v = put(s, t, WT, LOGIN_PATH, "file", file_chunk(0, FAKE_LOGIN));
    assert_eq!(refusal_of(&v), "path-secret", "{v}");
    assert!(!principal_dir(&r.state)
        .join(WT)
        .join("tree")
        .join(LOGIN_PATH)
        .exists());
    // The login home takes it, byte for byte, as the delivery step wrote it.
    let v = deliver_login(s, t, HOME_VOL);
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(
        std::fs::read(
            principal_dir(&r.state)
                .join(HOME_VOL)
                .join("tree")
                .join(LOGIN_PATH)
        )
        .unwrap(),
        FAKE_LOGIN
    );
    // Every other secret stays refused in the login home.
    for p in [
        ".credentials.json",
        ".claude/id_rsa",
        ".claude/.env",
        ".ssh",
        ".aws",
    ] {
        let v = put(s, t, HOME_VOL, p, "file", file_chunk(0, b"x"));
        assert_eq!(refusal_of(&v), "path-secret", "{p}: {v}");
    }
    // The login home is never read back.
    let v = read(s, t, json!({"name": HOME_VOL, "what": "tree"}));
    assert_eq!(refusal_of(&v), "read-login-volume", "{v}");
    let v = read(
        s,
        t,
        json!({"name": HOME_VOL, "what": "file", "path": LOGIN_PATH}),
    );
    assert_eq!(refusal_of(&v), "read-login-volume", "{v}");
}

#[test]
fn an_edit_in_the_copy_reads_back_with_matching_sha256() {
    use sha2::{Digest, Sha256};
    let r = rig(true, &ALL);
    let (s, t) = (&r.sock, &r.token);
    make_turn(s, t);
    // The agent edits the copy on the disk, where a mounted job would.
    let tree = principal_dir(&r.state).join(WT).join("tree");
    std::fs::write(tree.join("src/a.txt"), b"edited by the agent").unwrap();
    std::fs::write(tree.join("src/new.rs"), b"fn main() {}").unwrap();
    let v = read(s, t, json!({"name": WT, "what": "tree"}));
    assert_eq!(v["ok"], true, "{v}");
    let entries = v["result"]["entries"].as_array().unwrap();
    let a = entries.iter().find(|e| e["path"] == "src/a.txt").unwrap();
    assert_eq!(
        a["sha256"],
        hex::encode(Sha256::digest(b"edited by the agent"))
    );
    assert_eq!(a["size"], 19);
    assert!(entries.iter().any(|e| e["path"] == "src/new.rs"));
    let f = read(
        s,
        t,
        json!({"name": WT, "what": "file", "path": "src/a.txt"}),
    );
    let bytes = hex::decode(f["result"]["data_hex"].as_str().unwrap()).unwrap();
    assert_eq!(hex::encode(Sha256::digest(&bytes)), a["sha256"]);
}

#[test]
fn a_symlink_and_an_oversize_tree_are_refused_by_name_on_read() {
    let r = rig(true, &ALL);
    let (s, t) = (&r.sock, &r.token);
    assert_eq!(create(s, t, WT, 16)["ok"], true);
    let tree = principal_dir(&r.state).join(WT).join("tree");
    std::fs::write(tree.join("big"), vec![b'x'; 17]).unwrap();
    let v = read(s, t, json!({"name": WT, "what": "tree"}));
    assert_eq!(refusal_of(&v), "volume-quota-exceeded", "{v}");
    std::fs::remove_file(tree.join("big")).unwrap();
    std::os::unix::fs::symlink("/nonexistent/target", tree.join("l")).unwrap();
    let v = read(s, t, json!({"name": WT, "what": "tree"}));
    assert_eq!(refusal_of(&v), "read-symlink", "{v}");
    std::fs::remove_file(tree.join("l")).unwrap();
    std::fs::write(tree.join(".env"), b"K=1").unwrap();
    let v = read(s, t, json!({"name": WT, "what": "tree"}));
    assert_eq!(refusal_of(&v), "path-secret", "{v}");
    // The frame is a read: it must be granted by name.
    let narrow = rig(true, &["capabilities", "agent_volume_list"]);
    let v = read(
        &narrow.sock,
        &narrow.token,
        json!({"name": WT, "what": "tree"}),
    );
    assert_eq!(v["error"]["kind"], "refused", "{v}");
}
