// The operator registers and unregisters a volume on the server's live registry (feature
// `fastenv-operator-volume-register-verbs`).
//
// Canonical docs: "The volume registration, as implemented" in crates/fastenv/docs/service-seam.md.
//
// REAL: a `wire_server::Server` on a real journal, the real admission ledger, a real `quota::volume::Volumes`
// registry on disk (`volumes.json` and `data/<id>`), the real operator socket (`watcher_token::bind`,
// `serve_record`), the shipped `fastenv register-volume` and `unregister-volume` commands, and real child
// processes (`/bin/sh`) started through the server's lifecycle frames. The controller is THIS test process,
// enrolled by pid through the real `enroll-controller` verb. The mount a job gets is what the server asked
// the launcher for, and the refusals are what the server and the registry return.
//
// FIXTURE: the cgroup host and the launcher (`CapturingHold`: a forked child, the bind targets rewritten to
// their sources, no namespace and no isolation). Advisory, development host. NOT PROVEN HERE: a job under the
// installed grant-tier launcher that mounts a registered volume. The shipped `fastenv serve` test registers and
// unregisters on its live registry with no job, because a real job needs an admitted image root (a job whose
// spec names none exits 127 for want of /bin/sh) and no image is wired on this host.
//
// - `register_stage_run_collect_unregister_on_one_registry`
// - `each_refusal_names_its_reason_and_changes_nothing`
// - `an_identical_shared_readonly_register_is_accepted_once_and_not_reserved_twice`
// - `defeat_run_registering_through_the_file_leaves_the_server_refusing_unknown_volume`
// - `the_fastenv_commands_register_and_unregister_and_name_their_refusals`
// - `the_operator_file_refuses_a_volume_policy_that_is_incomplete`
// - `the_shipped_serve_registers_and_unregisters_on_its_live_registry`

#[path = "support/fastenv_bin.rs"]
mod fastenv_bin;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastenv::launcher::barrier::host_boot_id;
use fastenv::quota::volume::{Retain, Volumes};
use fastenv::socket_grant::Grant;
use fastenv::watcher_token::{
    self, Defeat, JobPolicy, Record, RegisterVolumeRequest, VolumePolicy,
};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

#[path = "support/agent_rig.rs"]
mod agent_rig;
use agent_rig::{digest, uuid, CapturingHold};

const WORKER: &str = "platform-worker";
const OTHER: &str = "second-worker";
const NO_POLICY: &str = "no-policy-worker";
const DEPLOYMENT: &str = "monorepo";
const MAX_BYTES: u64 = 256 << 20;
const MAX_INODES: u64 = 100_000;

fn op(n: u64) -> String {
    format!("op-{}", uuid(n))
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("fe-rv-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn set(v: &[&str]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn grant() -> Grant {
    Grant {
        ops: set(&[
            "create",
            "prepare",
            "activate",
            "stop",
            "remove",
            "status",
            "operation",
        ]),
        deployments: set(&[DEPLOYMENT]),
        services: set(&[]),
        images: set(&[&digest()]),
        profiles: set(&["native-agent"]),
        ceilings: [
            ("memory_bytes", 1u64 << 40),
            ("cpus", 8_000),
            ("pids", 4_096),
            ("disk_bytes", 1 << 40),
            ("wall_clock_secs", 86_400),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
        ..Grant::default()
    }
}

fn policy() -> VolumePolicy {
    VolumePolicy {
        prefixes: vec!["src-".into(), "out-".into()],
        max_bytes: MAX_BYTES,
        max_inodes: MAX_INODES,
    }
}

fn record(mounts: &[String]) -> Record {
    Record {
        watchers: BTreeSet::new(),
        controllers: BTreeMap::from([
            (WORKER.to_owned(), {
                let mut g = grant();
                g.mounts = mounts.iter().cloned().collect();
                g
            }),
            (OTHER.to_owned(), grant()),
            (NO_POLICY.to_owned(), grant()),
        ]),
        jobs: BTreeMap::from([
            (
                WORKER.to_owned(),
                JobPolicy {
                    prefix: "op-".into(),
                    max_ttl_secs: 60,
                },
            ),
            (
                OTHER.to_owned(),
                JobPolicy {
                    prefix: "other-".into(),
                    max_ttl_secs: 60,
                },
            ),
        ]),
        volumes: BTreeMap::from([(WORKER.to_owned(), policy()), (OTHER.to_owned(), policy())]),
    }
}

struct Rig {
    root: tempfile::TempDir,
    server: Arc<wire_server::Server>,
    volumes: Arc<Volumes>,
    vol_dir: PathBuf,
    v1: PathBuf,
    operator: PathBuf,
    next: std::cell::Cell<u64>,
}

fn rig(tag: &str) -> Rig {
    rig_with(tag, None, &[])
}

fn rig_with(tag: &str, ledger_writable: Option<u64>, mounts: &[String]) -> Rig {
    // Build the program before anything here starts a clock or a short-lived process.
    fastenv_bin::path();
    let root = private_dir(tag);
    let host = fixture::Host::new(&root.path().join("host")).unwrap();
    let job = root.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let vol_dir = root.path().join("volumes");
    let volumes = Arc::new(Volumes::open(&vol_dir).unwrap());
    let mut cfg = wire_server::Config::new(
        root.path().join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec!["native-agent".into()];
    if let Some(b) = ledger_writable {
        cfg.grant_limits.writable_bytes = b;
    }
    cfg.volumes = Some(Arc::clone(&volumes));
    let server = wire_server::Server::open(
        cfg,
        Arc::new(CapturingHold {
            dir: job,
            binds: Arc::new(Mutex::new(Vec::new())),
        }),
        Box::new(host.probe()),
    )
    .unwrap();
    let v1 = root.path().join("v1.sock");
    let listener = fastenv::service::bind(&v1).unwrap();
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = serving.serve(listener);
    });
    let operator = root
        .path()
        .join("op")
        .join("operator")
        .join("operator.sock");
    let listener = watcher_token::bind(&operator).unwrap();
    let serving = Arc::clone(&server);
    let rec = record(mounts);
    std::thread::spawn(move || {
        let _ = watcher_token::serve_record(listener, serving, rec);
    });
    std::mem::forget(host);
    let r = Rig {
        root,
        server,
        volumes,
        vol_dir,
        v1,
        operator,
        next: std::cell::Cell::new(100),
    };
    watcher_token::request_enroll(&r.operator, WORKER, std::process::id(), None)
        .expect("enroll the worker");
    r
}

fn call_on(v1: &Path, token: &str, mut line: Value) -> Value {
    let s = UnixStream::connect(v1).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    line["protocol"] = json!(1);
    line["token"] = json!(token);
    let mut w = s.try_clone().unwrap();
    writeln!(w, "{line}").unwrap();
    let mut out = String::new();
    BufReader::new(s.take(1 << 20)).read_line(&mut out).unwrap();
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("reply {out:?}: {e}"))
}

fn sleeper() -> (u32, SleepGuard) {
    let c = Command::new("/bin/sleep").arg("120").spawn().unwrap();
    (c.id(), SleepGuard(c))
}

struct SleepGuard(std::process::Child);

impl Drop for SleepGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Rig {
    fn register(
        &self,
        principal: &str,
        id: &str,
        scope: &str,
        shared: bool,
        bytes: u64,
        inodes: u64,
    ) -> Result<watcher_token::RegisteredVolume, String> {
        watcher_token::request_register_volume(
            &self.operator,
            principal,
            id,
            scope,
            shared,
            bytes,
            inodes,
        )
    }

    fn unregister(&self, principal: &str, id: &str) -> Result<(), String> {
        watcher_token::request_unregister_volume(&self.operator, principal, id)
    }

    /// The registry as `volumes.json` holds it on disk.
    fn registry_file(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.vol_dir.join("volumes.json")).unwrap()).unwrap()
    }

    fn reserved(&self, id: &str) -> Option<u64> {
        self.server
            .ledger()
            .reservation(&Volumes::holder(id))
            .map(|r| r.amount.writable_bytes)
    }

    fn spec(&self, mounts: Value, command: &str) -> Value {
        json!({
            "image": {"repository": "acme/agent", "digest": digest()},
            "command": ["/bin/sh", "-c", command],
            "env": {}, "network": {"egress": [], "ingress": []},
            "limits": {"memory_bytes": 256u64 << 20, "cpus": 1.0, "pids": 64,
                       "disk_bytes": 64u64 << 20, "wall_clock_secs": 0},
            "tier": "grant", "profile": "native-agent",
            "credentials": {"mode": "none"}, "volumes": mounts, "files": [], "readiness": null,
        })
    }

    fn mutate(
        &self,
        token: &str,
        job: &str,
        generation: Option<u64>,
        incarnation: Option<&str>,
        body: Value,
    ) -> Value {
        let n = self.next.get();
        self.next.set(n + 1);
        call_on(
            &self.v1,
            token,
            json!({
                "session": uuid(1), "request": uuid(n),
                "scope": {"deployment_id": DEPLOYMENT, "service_id": job},
                "expected_generation": generation, "incarnation": incarnation, "body": body,
            }),
        )
    }

    /// A new job with its own token naming the registered volumes it mounts: create, prepare, activate.
    /// The first reply that is not a success is returned as the error.
    fn start(&self, job: &str, mounts: Value, command: &str) -> Result<(String, String), Value> {
        let names: Vec<String> = mounts
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap().to_owned())
            .collect();
        let token = self.token(job, &names);
        self.start_with(&token, job, mounts, command)
    }

    fn token(&self, job: &str, volumes: &[String]) -> String {
        watcher_token::request_grant_job_with_volumes(&self.operator, WORKER, job, 60, volumes)
            .expect("grant the job token")
            .token
            .expose()
            .to_owned()
    }

    fn start_with(
        &self,
        token: &str,
        job: &str,
        mounts: Value,
        command: &str,
    ) -> Result<(String, String), Value> {
        let token = token.to_owned();
        let ok = |v: &Value| v["ok"] == json!(true) && v["result"]["state"] == json!("succeeded");
        let c = self.mutate(
            &token,
            job,
            None,
            None,
            json!({"op": "create", "spec": self.spec(mounts, command)}),
        );
        if !ok(&c) {
            return Err(c);
        }
        let p = self.mutate(&token, job, Some(1), None, json!({"op": "prepare"}));
        if !ok(&p) {
            return Err(p);
        }
        let inc = p["result"]["result"]["incarnation"]
            .as_str()
            .unwrap()
            .to_owned();
        let a = self.mutate(&token, job, Some(1), Some(&inc), json!({"op": "activate"}));
        if !ok(&a) {
            return Err(a);
        }
        Ok((token, inc))
    }

    fn stop(&self, token: &str, job: &str, inc: &str) {
        let s = self.mutate(
            token,
            job,
            Some(1),
            Some(inc),
            json!({"op": "stop", "grace_secs": 1}),
        );
        assert_eq!(s["ok"], json!(true), "stop: {s}");
        let r = self.mutate(token, job, Some(1), Some(inc), json!({"op": "remove"}));
        assert_eq!(r["ok"], json!(true), "remove: {r}");
    }
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn mount(name: &str, path: &str, ro: bool) -> Value {
    json!([{"name": name, "path": path, "read_only": ro}])
}

// ---- tests -----------------------------------------------------------------------------------

#[test]
fn register_stage_run_collect_unregister_on_one_registry() {
    let r = rig("flow");
    let job = op(1);
    let id = format!("out-{}", uuid(1));
    let scope = format!("{DEPLOYMENT}/{job}");
    let job2 = op(2);

    let reg = r
        .register(WORKER, &id, &scope, false, 64 << 20, 1000)
        .expect("register the output volume");
    assert!(reg.created);
    // The record, the reservation and the data directory exist, and the verb made all three on the
    // registry the server attaches from.
    assert_eq!(reg.data_dir, r.vol_dir.join("data").join(&id));
    assert!(reg.data_dir.is_dir(), "the data directory");
    assert_eq!(r.reserved(&id), Some(64 << 20), "the ledger reservation");
    let live = r
        .server
        .config()
        .volumes
        .as_ref()
        .unwrap()
        .get(&id)
        .unwrap();
    assert_eq!(live.owner, WORKER);
    assert_eq!(live.retain, Retain::DeleteOnRequest);
    assert!(Arc::ptr_eq(
        r.server.config().volumes.as_ref().unwrap(),
        &r.volumes
    ));
    // The file and the live server agree.
    assert_eq!(r.registry_file()["volumes"][&id]["owner"], json!(WORKER));

    // Platform populates before dispatch: a file in the registered data directory.
    std::fs::write(reg.data_dir.join("seed"), b"staged").unwrap();

    // A job that names the registered volume mounts it and writes there.
    let (token, inc) = r
        .start(
            &job,
            mount(&id, "/workspace/out", false),
            "echo from-the-job > /workspace/out/result; sleep 30",
        )
        .unwrap_or_else(|v| panic!("the job naming a registered volume did not start: {v}"));
    wait_for("the job's file", || reg.data_dir.join("result").exists());
    assert_eq!(
        std::fs::read_to_string(reg.data_dir.join("result")).unwrap(),
        "from-the-job\n"
    );
    assert_eq!(
        std::fs::read_to_string(reg.data_dir.join("seed")).unwrap(),
        "staged"
    );

    // A token for a later job names the volume while it is registered.
    let late_token = r.token(&job2, std::slice::from_ref(&id));

    // Attached: unregister is refused by name and nothing is removed.
    let e = r.unregister(WORKER, &id).unwrap_err();
    assert!(e.contains("attached"), "{e}");
    assert!(reg.data_dir.join("result").exists());
    assert!(r.volumes.get(&id).is_some());
    assert_eq!(r.reserved(&id), Some(64 << 20));

    // Collected, detached: unregister removes the record, the data and the reservation.
    r.stop(&token, &job, &inc);
    let mut last = String::new();
    wait_for("the volume to detach", || match r.unregister(WORKER, &id) {
        Ok(()) => true,
        Err(e) => {
            last = e;
            false
        }
    });
    assert!(!reg.data_dir.exists(), "the data is gone ({last})");
    assert_eq!(r.reserved(&id), None, "the reservation is gone");
    assert!(r.volumes.get(&id).is_none());
    assert!(r.registry_file()["volumes"].get(&id).is_none());

    // A job whose token named the volume, dispatched after the volume was unregistered, is refused
    // unknown-volume by the server.
    let refused = r
        .start_with(
            &late_token,
            &job2,
            mount(&id, "/workspace/out", false),
            "true",
        )
        .expect_err("an unregistered volume must not mount");
    assert!(refused.to_string().contains("unknown-volume"), "{refused}");
    // A token cannot be asked for a volume that is not registered: refused by name, nothing issued.
    let e = watcher_token::request_grant_job_with_volumes(
        &r.operator,
        WORKER,
        &op(3),
        60,
        std::slice::from_ref(&id),
    )
    .unwrap_err();
    assert!(e.contains(watcher_token::VOLUME_NOT_GRANTABLE), "{e}");
    // A job that names a volume its token does not hold is refused by the grant gate, not mounted.
    let job4 = op(4);
    let refused = r
        .start_with(
            &r.token(&job4, &[]),
            &job4,
            mount("out-never", "/workspace/out", false),
            "true",
        )
        .expect_err("a volume the token does not name must not mount");
    assert!(refused.to_string().contains("not-granted"), "{refused}");
}

#[test]
fn each_refusal_names_its_reason_and_changes_nothing() {
    let r = rig_with("refuse", Some(300 << 20), &[]);
    let scope = format!("{DEPLOYMENT}/svc");
    let id = format!("out-{}", uuid(7));
    let reg = |p: &str, i: &str, b: u64, n: u64| r.register(p, i, &scope, false, b, n);
    let before = r.volumes.ids();

    // Outside the principal's prefix.
    let e = reg(WORKER, "evil-x", 1 << 20, 100).unwrap_err();
    assert!(e.contains(watcher_token::VOLUME_PREFIX_MISMATCH), "{e}");
    // The right prefix, an id that is not a label: a path, a space, a wildcard, too long.
    for bad in [
        "out-../x".to_owned(),
        "out-a/b".to_owned(),
        "out-a b".to_owned(),
        "out-*".to_owned(),
        format!("out-{}", "a".repeat(130)),
    ] {
        let e = reg(WORKER, &bad, 1 << 20, 100).unwrap_err();
        assert!(
            e.contains(watcher_token::VOLUME_ID_MALFORMED),
            "{bad:?}: {e}"
        );
    }
    // Over the byte or inode ceiling.
    let e = reg(WORKER, &id, MAX_BYTES + 1, 100).unwrap_err();
    assert!(e.contains(watcher_token::VOLUME_BYTES_ABOVE_CEILING), "{e}");
    let e = reg(WORKER, &id, 1 << 20, MAX_INODES + 1).unwrap_err();
    assert!(
        e.contains(watcher_token::VOLUME_INODES_ABOVE_CEILING),
        "{e}"
    );
    let e = reg(WORKER, &id, u64::MAX, u64::MAX).unwrap_err();
    assert!(e.contains(watcher_token::VOLUME_BYTES_ABOVE_CEILING), "{e}");
    // An unbounded (zero) budget.
    let e = reg(WORKER, &id, 0, 100).unwrap_err();
    assert!(e.contains("unbounded-budget"), "{e}");
    // A principal that is not recorded, one not enrolled, one enrolled with no volume policy.
    let e = reg("stranger", &id, 1 << 20, 100).unwrap_err();
    assert!(e.contains(watcher_token::CONTROLLER_NOT_RECORDED), "{e}");
    let e = reg(OTHER, &id, 1 << 20, 100).unwrap_err();
    assert!(e.contains("not-enrolled"), "{e}");
    let (pid, _guard) = sleeper();
    watcher_token::request_enroll(&r.operator, NO_POLICY, pid, None).unwrap();
    let e = reg(NO_POLICY, &id, 1 << 20, 100).unwrap_err();
    assert!(e.contains(watcher_token::VOLUME_POLICY_NOT_RECORDED), "{e}");
    // A scope that is not a label.
    let e = r
        .register(WORKER, &id, "a b", false, 1 << 20, 100)
        .unwrap_err();
    assert!(e.contains("scope"), "{e}");
    // A malformed request: an unknown field, a missing budget.
    let raw = |line: Value| -> String {
        let mut s = UnixStream::connect(&r.operator).unwrap();
        writeln!(s, "{line}").unwrap();
        let mut out = String::new();
        BufReader::new(s).read_line(&mut out).unwrap();
        out
    };
    let m = raw(
        json!({"verb": "register-volume", "principal": WORKER, "id": id, "scope": "a/b",
                       "byte_budget": 1, "inode_budget": 1, "retain": "retain"}),
    );
    assert!(m.contains("request-malformed"), "{m}");
    let m = raw(json!({"verb": "register-volume", "principal": WORKER, "id": id, "scope": "a/b"}));
    assert!(m.contains("request-malformed"), "{m}");
    let m = raw(json!({"verb": "unregister-volume", "principal": WORKER}));
    assert!(m.contains("request-malformed"), "{m}");

    // Nothing above made a volume, a directory or a reservation.
    assert_eq!(r.volumes.ids(), before);
    assert_eq!(r.reserved(&id), None);
    assert!(!r.vol_dir.join("data").join(&id).exists());

    // Over the ledger: a budget under the ceiling that the admission ledger cannot hold. The refusal is
    // the ledger's, by name, and the volume is not made.
    let policies = record(&[]).volumes;
    assert_eq!(policies[WORKER].max_bytes, MAX_BYTES);
    let ledger_total = r.server.config().grant_limits.writable_bytes;
    let mut filled = Vec::new();
    let mut refusal = None;
    for n in 0..64u64 {
        let v = format!("out-fill-{n}");
        match r.register(WORKER, &v, &scope, false, MAX_BYTES, 100) {
            Ok(_) => filled.push(v),
            Err(e) => {
                refusal = Some((v, e));
                break;
            }
        }
    }
    let (over, e) = refusal.unwrap_or_else(|| {
        panic!(
            "the ledger held {} volumes of {MAX_BYTES} bytes",
            filled.len()
        )
    });
    assert!(
        e.contains("over-budget") || e.contains("exhaust") || e.contains("admission"),
        "{e} (ledger writable bytes {ledger_total})"
    );
    assert!(r.volumes.get(&over).is_none());
    assert_eq!(r.reserved(&over), None);
    assert!(!r.vol_dir.join("data").join(&over).exists());
    for v in &filled {
        r.unregister(WORKER, v).expect("release the filler");
    }

    // Unregister: unknown id, outside the prefix, malformed, another principal's volume, one not
    // delete-on-request. Each leaves the volume it names exactly as it was.
    let mine = format!("out-{}", uuid(8));
    r.register(WORKER, &mine, &scope, false, 1 << 20, 100)
        .unwrap();
    std::fs::write(r.vol_dir.join("data").join(&mine).join("keep"), b"x").unwrap();
    let e = r.unregister(WORKER, "out-nobody").unwrap_err();
    assert!(e.contains("unknown-volume"), "{e}");
    let e = r.unregister(WORKER, "evil-x").unwrap_err();
    assert!(e.contains(watcher_token::VOLUME_PREFIX_MISMATCH), "{e}");
    let e = r.unregister(WORKER, "out-a/b").unwrap_err();
    assert!(e.contains(watcher_token::VOLUME_ID_MALFORMED), "{e}");
    let (pid2, _g2) = sleeper();
    watcher_token::request_enroll(&r.operator, OTHER, pid2, None).unwrap();
    let e = r.unregister(OTHER, &mine).unwrap_err();
    assert!(e.contains("foreign"), "{e}");
    let e = r.unregister(NO_POLICY, &mine).unwrap_err();
    assert!(e.contains(watcher_token::VOLUME_POLICY_NOT_RECORDED), "{e}");
    // A volume the operator made with `retain`: the verb never deletes it.
    let kept = "out-retained";
    r.volumes
        .create(
            fastenv::quota::volume::NewVolume {
                id: kept.into(),
                owner: WORKER.into(),
                scope: scope.clone(),
                byte_budget: 1 << 20,
                inode_budget: 100,
                retain: Retain::Retain,
                shared_readonly: false,
                guarantee: fastenv::quota::admission::DiskGuarantee::Observed,
            },
            r.server.ledger(),
            &r.server.config().grant_node,
            fastenv::quota::admission::StorageCapability::Observed,
        )
        .unwrap();
    let e = r.unregister(WORKER, kept).unwrap_err();
    assert!(e.contains("retained-by-policy"), "{e}");
    assert!(r.vol_dir.join("data").join(kept).is_dir());
    assert!(r.volumes.get(kept).is_some());
    assert_eq!(r.reserved(kept), Some(1 << 20));
    // `mine` is untouched by every refusal above.
    assert!(r.vol_dir.join("data").join(&mine).join("keep").exists());
    assert!(r.volumes.get(&mine).is_some());
    assert_eq!(r.reserved(&mine), Some(1 << 20));

    // Duplicates: the same id with a different record is `already-exists`, so is an identical
    // register of a volume that is not shared read-only. Nothing is reserved again.
    let e = r
        .register(WORKER, &mine, &scope, false, 2 << 20, 100)
        .unwrap_err();
    assert!(e.contains("already-exists"), "{e}");
    let e = r
        .register(WORKER, &mine, &scope, false, 1 << 20, 100)
        .unwrap_err();
    assert!(e.contains("already-exists"), "{e}");
    let e = r
        .register(WORKER, &mine, &scope, true, 1 << 20, 100)
        .unwrap_err();
    assert!(e.contains("already-exists"), "{e}");
    assert_eq!(r.reserved(&mine), Some(1 << 20));
    assert!(r.vol_dir.join("data").join(&mine).join("keep").exists());
    r.unregister(WORKER, &mine).unwrap();
}

#[test]
fn an_identical_shared_readonly_register_is_accepted_once_and_not_reserved_twice() {
    let r = rig("shared");
    let id = format!("src-{}", uuid(5));
    let scope = format!("{DEPLOYMENT}/stager");
    let usage = || {
        r.server
            .ledger()
            .usage(&r.server.config().grant_node)
            .unwrap()
    };

    let before = usage();
    let first = r.register(WORKER, &id, &scope, true, 8 << 20, 500).unwrap();
    assert!(first.created);
    let after_first = usage();
    assert_ne!(before, after_first, "the first register reserved");
    std::fs::write(first.data_dir.join("tree"), b"src").unwrap();

    let again = r.register(WORKER, &id, &scope, true, 8 << 20, 500).unwrap();
    assert!(!again.created, "the second register creates nothing");
    assert_eq!(again.data_dir, first.data_dir);
    assert_eq!(usage(), after_first, "nothing was reserved a second time");
    assert_eq!(r.reserved(&id), Some(8 << 20));
    assert!(
        first.data_dir.join("tree").exists(),
        "the data is untouched"
    );
    assert_eq!(r.volumes.ids().iter().filter(|i| **i == id).count(), 1);

    // A different record under the same id is refused already-exists: budget, scope, shared flag.
    for (sc, shared, b, n) in [
        (scope.as_str(), true, 9 << 20, 500),
        (scope.as_str(), true, 8 << 20, 501),
        ("monorepo/other", true, 8 << 20, 500),
        (scope.as_str(), false, 8 << 20, 500),
    ] {
        let e = r.register(WORKER, &id, sc, shared, b, n).unwrap_err();
        assert!(e.contains("already-exists"), "{e}");
    }
    assert_eq!(usage(), after_first);

    // Another principal registering the identical record is not the same registration.
    let (pid, _g) = sleeper();
    watcher_token::request_enroll(&r.operator, OTHER, pid, None).unwrap();
    let e = r
        .register(OTHER, &id, &scope, true, 8 << 20, 500)
        .unwrap_err();
    assert!(e.contains("already-exists"), "{e}");

    // The owner's shared volume mounts read-only for a job in another service scope.
    let job = op(9);
    let (token, inc) = r
        .start(
            &job,
            mount(&id, "/workspace/src", true),
            "cat /workspace/src/tree > /dev/null; sleep 30",
        )
        .unwrap_or_else(|v| panic!("a shared read-only volume did not mount: {v}"));
    r.stop(&token, &job, &inc);
}

#[test]
fn defeat_run_registering_through_the_file_leaves_the_server_refusing_unknown_volume() {
    let id = format!("out-{}", uuid(6));
    let r = rig_with("defeat", None, std::slice::from_ref(&id));
    let job = op(6);
    let scope = format!("{DEPLOYMENT}/{job}");
    let req = RegisterVolumeRequest {
        verb: watcher_token::REGISTER_VOLUME.into(),
        principal: WORKER.into(),
        id: id.clone(),
        scope,
        shared_readonly: false,
        byte_budget: 1 << 20,
        inode_budget: 100,
    };
    // The verb with the protection off: it reopens the registry file instead of using the live one.
    let rec = record(&[]);
    let done = watcher_token::register_volume_with_defeat(
        &r.server,
        &rec,
        &req,
        Defeat::RegisterThroughTheFile,
    )
    .expect("the defeated verb reports success");
    assert!(done.data_dir.is_dir());
    assert!(
        r.registry_file()["volumes"].get(&id).is_some(),
        "the file names the volume"
    );
    // The server does not: it holds its own registry, and refuses the volume by name.
    assert!(r.volumes.get(&id).is_none());
    // The operator's recorded grant names the mount, so only the registry stands between the job and it.
    let refused = r
        .start_with(
            &r.token(&job, &[]),
            &job,
            mount(&id, "/workspace/out", false),
            "true",
        )
        .expect_err("the file is not the registry the server attaches from");
    assert!(refused.to_string().contains("unknown-volume"), "{refused}");
    // And no reservation was made, so the budget is not charged.
    assert_eq!(r.reserved(&id), None);

    // The shipped verb, on the live registry, makes the same registration mount.
    let id2 = format!("out-{}", uuid(16));
    let job2 = op(16);
    r.register(
        WORKER,
        &id2,
        &format!("{DEPLOYMENT}/{job2}"),
        false,
        1 << 20,
        100,
    )
    .unwrap();
    let (token, inc) = r
        .start(&job2, mount(&id2, "/workspace/out", false), "sleep 30")
        .unwrap_or_else(|v| panic!("the live registration did not mount: {v}"));
    r.stop(&token, &job2, &inc);
}

fn operator_file(root: &Path) -> PathBuf {
    let f = root.join("operator.json");
    std::fs::write(
        &f,
        json!({
            "state_dir": root.join("op"),
            "volumes": {"dir": root.join("volumes")},
            "controllers": {WORKER: {
                "ops": ["create", "prepare", "activate", "stop", "remove", "status", "operation", "snapshot"],
                "deployments": [DEPLOYMENT], "profiles": ["native-worker"], "images": [digest()],
                "ceilings": {"memory_bytes": 1u64 << 40, "cpus": 8000, "pids": 4096,
                             "disk_bytes": 1u64 << 40, "wall_clock_secs": 86400},
                "job_prefix": "op-", "job_max_ttl_secs": 60,
                "volume_prefixes": ["src-", "out-"],
                "volume_max_bytes": MAX_BYTES, "volume_max_inodes": MAX_INODES,
            }},
        })
        .to_string(),
    )
    .unwrap();
    f
}

fn run(args: &[&str]) -> std::process::Output {
    Command::new(fastenv_bin::path())
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn the_fastenv_commands_register_and_unregister_and_name_their_refusals() {
    let r = rig("cli");
    let cfg = operator_file(r.root.path());
    let cfg = cfg.to_str().unwrap();
    let id = format!("out-{}", uuid(11));
    let o = run(&[
        "register-volume",
        "--wire-config",
        cfg,
        "--principal",
        WORKER,
        "--id",
        &id,
        "--scope",
        "monorepo/job",
        "--byte-budget",
        "1048576",
        "--inode-budget",
        "100",
    ]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(out.contains(&format!("volume {id} data_dir ")), "{out}");
    assert!(out.contains("created true"), "{out}");
    assert!(r.vol_dir.join("data").join(&id).is_dir());
    assert!(r.volumes.get(&id).is_some());

    let o = run(&[
        "register-volume",
        "--wire-config",
        cfg,
        "--principal",
        WORKER,
        "--id",
        "bad-x",
        "--scope",
        "monorepo/job",
        "--byte-budget",
        "1",
        "--inode-budget",
        "1",
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains(watcher_token::VOLUME_PREFIX_MISMATCH),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );

    let o = run(&[
        "unregister-volume",
        "--wire-config",
        cfg,
        "--principal",
        WORKER,
        "--id",
        &id,
    ]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!r.vol_dir.join("data").join(&id).exists());
    assert!(r.volumes.get(&id).is_none());
    let o = run(&[
        "unregister-volume",
        "--wire-config",
        cfg,
        "--principal",
        WORKER,
        "--id",
        &id,
    ]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("unknown-volume"));
}

#[test]
fn the_operator_file_refuses_a_volume_policy_that_is_incomplete() {
    let parse = |c: Value| {
        fastenv::wire_serve::OperatorConfig::parse(
            &json!({"state_dir": "/s", "volumes": {"dir": "/v"}, "controllers": c}).to_string(),
        )
    };
    assert!(parse(
        json!({WORKER: {"ops": ["status"], "volume_prefixes": ["out-"],
        "volume_max_bytes": 1, "volume_max_inodes": 1}})
    )
    .is_ok());
    for c in [
        json!({WORKER: {"ops": ["status"], "volume_prefixes": ["out-"]}}),
        json!({WORKER: {"ops": ["status"], "volume_max_bytes": 1, "volume_max_inodes": 1}}),
        json!({WORKER: {"ops": ["status"], "volume_prefixes": ["out-*"],
            "volume_max_bytes": 1, "volume_max_inodes": 1}}),
        json!({WORKER: {"ops": ["status"], "volume_prefixes": ["out-"],
            "volume_max_bytes": 0, "volume_max_inodes": 1}}),
    ] {
        let e = parse(c.clone()).unwrap_err();
        assert!(e.0.contains("controllers.platform-worker"), "{c}: {e}");
    }
    // A volume policy with no volumes section names nothing the verb could act on.
    let e = fastenv::wire_serve::OperatorConfig::parse(
        &json!({"state_dir": "/s", "controllers": {WORKER: {"ops": ["status"],
            "volume_prefixes": ["out-"], "volume_max_bytes": 1, "volume_max_inodes": 1}}})
        .to_string(),
    )
    .unwrap_err();
    assert!(e.0.contains("no volumes section"), "{e}");
}

#[test]
fn the_shipped_serve_registers_and_unregisters_on_its_live_registry() {
    let dir = private_dir("serve");
    let cfg = operator_file(dir.path());
    let parsed =
        fastenv::wire_serve::OperatorConfig::parse(&std::fs::read_to_string(&cfg).unwrap())
            .unwrap();
    if fastenv::wire_serve::delegated_placement().is_err() {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            "the_shipped_serve_registers_and_unregisters_on_its_live_registry: needs a \
             cgroup v2 subtree delegated to this uid (user@UID.service), as `fastenv serve` does",
        );
        return;
    }
    let v1 = dir.path().join("v1.sock");
    let mut serve = Command::new(fastenv_bin::path())
        .arg("serve")
        .arg("--wire-config")
        .arg(&cfg)
        .arg("--wire-socket")
        .arg(&v1)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let operator = fastenv::wire_serve::operator_socket(&parsed);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(operator.exists() && v1.exists()) {
        if let Some(st) = serve.try_wait().unwrap() {
            let mut err = String::new();
            let _ = serve.stderr.take().unwrap().read_to_string(&mut err);
            panic!("fastenv serve exited {st}: {err}");
        }
        assert!(
            Instant::now() < deadline,
            "fastenv serve did not open its sockets"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));

    let vol_dir = dir.path().join("volumes");
    let result = std::panic::catch_unwind(|| {
        let id = format!("out-{}", uuid(21));
        let early = watcher_token::request_register_volume(
            &operator,
            WORKER,
            &id,
            "a/b",
            false,
            1 << 20,
            100,
        )
        .unwrap_err();
        assert!(early.contains("not-enrolled"), "{early}");
        watcher_token::request_enroll(&operator, WORKER, std::process::id(), None).unwrap();
        let reg = watcher_token::request_register_volume(
            &operator,
            WORKER,
            &id,
            &format!("{DEPLOYMENT}/{}", op(21)),
            false,
            1 << 20,
            1000,
        )
        .unwrap();
        // The running server's registry is the file's directory, and the verb made the data directory.
        assert_eq!(reg.data_dir, vol_dir.join("data").join(&id));
        assert!(reg.data_dir.is_dir());
        let file: Value =
            serde_json::from_slice(&std::fs::read(vol_dir.join("volumes.json")).unwrap()).unwrap();
        assert!(file["volumes"].get(&id).is_some());
        std::fs::write(reg.data_dir.join("seed"), b"staged").unwrap();

        watcher_token::request_unregister_volume(&operator, WORKER, &id).unwrap();
        assert!(!reg.data_dir.exists());
        let file: Value =
            serde_json::from_slice(&std::fs::read(vol_dir.join("volumes.json")).unwrap()).unwrap();
        assert!(file["volumes"].get(&id).is_none());
        let again = watcher_token::request_unregister_volume(&operator, WORKER, &id).unwrap_err();
        assert!(again.contains("unknown-volume"), "{again}");
    });
    let _ = serve.kill();
    let _ = serve.wait();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

// Feature `fastenv-register-volume-journal-no-name-collision`.
//
// Two registrations back to back, 200 times on a fresh state directory, never fail on a file name.
#[test]
fn two_registrations_back_to_back_never_collide_on_a_file_name_in_200_loops() {
    let r = rig("b2b");
    for i in 0..200u64 {
        let a = format!("out-a-{i}");
        let b = format!("out-b-{i}");
        let scope = format!("{DEPLOYMENT}/{}", op(i));
        r.register(WORKER, &a, &scope, false, 1 << 20, 100)
            .unwrap_or_else(|e| panic!("loop {i}: first registration: {e:?}"));
        r.register(WORKER, &b, &scope, false, 1 << 20, 100)
            .unwrap_or_else(|e| panic!("loop {i}: second registration: {e:?}"));
    }
}

// A data directory that no registry record names, left by an earlier run, must not refuse a
// registration with `persistence-failed: File exists`. The registration adopts the empty directory.
#[test]
fn a_leftover_empty_data_directory_does_not_refuse_the_registration() {
    let r = rig("stale");
    let id = "out-stale";
    std::fs::create_dir_all(r.vol_dir.join("data").join(id)).unwrap();
    let scope = format!("{DEPLOYMENT}/{}", op(1));
    let reg = r
        .register(WORKER, id, &scope, false, 1 << 20, 100)
        .unwrap_or_else(|e| panic!("registration refused: {e:?}"));
    assert!(reg.created);
    assert!(reg.data_dir.is_dir());
}
