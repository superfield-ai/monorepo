// wire_nesting.rs — the nesting frames of the version 1 wire, driven over a real unix socket against the
// real in-process server (feature `fastenv-wire-nesting-frames`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "The nesting frames of the version 1 wire"
//   - ctl/docs/technical/ci-sandbox-backends.md, "The nested wire adapter" (the client of these frames)
//   - docs/engineering-strategy.md section 3 rule 3 (ctl links no fastenv code) and section 4 ("Protected
//     proof is not required")
//
// What the frames are here: byte for byte the JSON ctl's `NestHost` adapter sends
// (`ctl/crates/sandbox/src/native_nest_wire.rs`, `Approval::to_wire`, `ParentPolicy::to_wire`). ctl links
// no fastenv code, so this file writes the same literal shapes by hand and sends them through the same
// envelope: protocol, session, request, scope, expected_generation, incarnation, body, token.
//
// Two tiers live here and they are never mixed up.
//
//   Fixture tier (names not starting `grant_host_`). A real server, socket, token gate, journal and
//   session. The scopes are `/bin/sh` processes in no namespace, and the cgroup tree is a directory of
//   files, so none of it is evidence of descendant PID containment or kernel cgroup bounds. These are
//   advisory component evidence of the frames and of the checks the server runs itself.
//
//   Grant tier (`grant_host_*`, at the end). The same frames with real children through the installed
//   `fastenv-ns`. They run only when FASTENV_HOST_GRANT=1 and the launcher lists `nest-scope`, and report
//   `not run` otherwise. Cases that need `nest-narrow`, `relay` or `pinned-root` report `not run:
//   reinstall`. Nothing here claims a grant-tier pass that did not execute.
//
// Defeat runs, near the end of the fixture tier:
//   - `defeat_without_the_independent_parent_policy_check_a_wider_child_is_served` serves the same wider
//     child frame with the server trusting the controller's approval and the parent's spawner pinning
//     what the request says. The refusal the positive test shows disappears.
//   - `defeat_delegating_by_default_a_child_creates_a_grandchild_it_was_not_given` lets every child
//     delegate to the parent's maximum depth. The no-delegation test's refusal disappears and the
//     child's subtree inventory lists a descendant nobody approved.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::num::NonZeroU64;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use fastenv::containment::SubtreeState;
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::nest_wire::{NestDefeat, NestService};
use fastenv::ns::nest::cgroups::ScopeCgroup;
use fastenv::ns::nest::host::{ChildEnds, Link};
use fastenv::ns::nest::runtime::{CgroupDriver, NestLimits, NestRuntime};
use fastenv::ns::nest::spawner::{serve, Launch, LaunchPlan};
use fastenv::ns::nest::tree::{IdentitySubtree, State, Subtree};
use fastenv::ns::nest::wire;
use fastenv::ns::nest::{Access, Bounds, Grant as PolicyGrant, ParentAuthority, Policy};
use fastenv::socket_grant::{Enrollment, Grant, Peer};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};
use sha2::Digest as _;

const EPOCH: NonZeroU64 = match NonZeroU64::new(7) {
    Some(n) => n,
    None => unreachable!(),
};
const PRINCIPAL: &str = "caller";
const DEPLOYMENT: &str = "shop";

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

// ---- fixture cgroups: a directory of the files the observation reads ------------------------------------

struct DirCgroups;

fn fake_cgroup(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("cgroup.procs"), "")?;
    std::fs::write(dir.join("cgroup.events"), "populated 0\nfrozen 0\n")
}

impl CgroupDriver for DirCgroups {
    fn create(&self, parent: &Path, name: &str, _bounds: &Bounds) -> io::Result<ScopeCgroup> {
        let aggregate = parent.join(name);
        std::fs::create_dir(&aggregate)?;
        fake_cgroup(&aggregate)?;
        let leaf = aggregate.join("self");
        fake_cgroup(&leaf)?;
        Ok(ScopeCgroup { aggregate, leaf })
    }
    fn open_procs(&self, _: &ScopeCgroup) -> io::Result<File> {
        std::fs::OpenOptions::new().write(true).open("/dev/null")
    }
    fn remove(&self, aggregate: &Path) -> io::Result<()> {
        if matches!(
            fastenv::ns::nest::cgroups::observe_subtree(aggregate),
            SubtreeState::Live { .. }
        ) {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        std::fs::remove_dir_all(aggregate)
    }
    fn set_limits(&self, _aggregate: &Path, _bounds: &Bounds) -> io::Result<()> {
        // The fixture has no ceilings to lower. The ceiling is the host's policy and the spawner's pin.
        Ok(())
    }
    fn kernel(&self) -> bool {
        false
    }
}

// ---- a spawner whose children are held /bin/sh processes that then sleep ------------------------------

struct SleepLaunch {
    calls: Arc<AtomicUsize>,
    markers: PathBuf,
}

impl Launch for SleepLaunch {
    fn launch(&mut self, plan: LaunchPlan) -> io::Result<i32> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let (st, ba) = (plan.status.as_raw_fd(), plan.barrier.as_raw_fd());
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(r#"echo prepared >&3; [ "$(head -c1 <&4)" = A ] || exit 3; echo ran > "$MARK"; exec sleep 300"#)
            .env("MARK", self.markers.join(&plan.scope))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        // SAFETY: fcntl and dup2 only, between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                let hs = libc::fcntl(st, libc::F_DUPFD, 10);
                let hb = libc::fcntl(ba, libc::F_DUPFD, 10);
                if hs < 0 || hb < 0 || libc::dup2(hs, 3) < 0 || libc::dup2(hb, 4) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        let pid = child.id() as i32;
        std::mem::forget(child);
        if let Some(order) = plan.own_order {
            let authority = ParentAuthority::pin(plan.confined.child_policy.clone())
                .map_err(|e| io::Error::other(e.to_string()))?;
            let mut inner = SleepLaunch {
                calls: self.calls.clone(),
                markers: self.markers.clone(),
            };
            std::thread::spawn(move || serve(order, authority, &mut inner));
        }
        Ok(pid)
    }
}

// ---- directories and policies ----------------------------------------------------------------------------

struct Dirs {
    root: PathBuf,
    work: PathBuf,
    usr: PathBuf,
    markers: PathBuf,
    cg: PathBuf,
}

fn scratch_base() -> PathBuf {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    base
}

fn dirs(tmp: &Path) -> Dirs {
    std::fs::create_dir_all(tmp).unwrap();
    let root = std::fs::canonicalize(tmp).unwrap();
    let mk = |p: &str| {
        let d = root.join(p);
        std::fs::create_dir_all(&d).unwrap();
        d
    };
    let work = mk("work");
    let usr = mk("usr");
    let markers = mk("markers");
    let cg = mk("cgroup");
    fake_cgroup(&cg).unwrap();
    mk("outside");
    Dirs {
        root,
        work,
        usr,
        markers,
        cg,
    }
}

fn pgrant(name: &str, path: &Path, access: Access, delegable: bool) -> PolicyGrant {
    PolicyGrant {
        name: name.into(),
        path: path.to_path_buf(),
        access,
        delegable,
    }
}

const B1: Bounds = Bounds {
    memory_bytes: 64 << 20,
    pids: 64,
};

fn root_policy(d: &Dirs, max_depth: u32) -> Policy {
    Policy {
        incarnation: uuid(1),
        version: 1,
        depth: 1,
        max_depth,
        bounds: B1,
        grants: vec![
            pgrant("work", &d.work, Access::ReadWrite, true),
            pgrant("usr", &d.usr, Access::ReadOnly, true),
        ],
    }
}

// ---- the frames, as ctl's adapter writes them ---------------------------------------------------------------

fn wire_bind(name: &str, source: &Path, target: &Path, access: &str, delegable: bool) -> Value {
    json!({"name": name, "source": source, "target": target, "access": access, "delegable": delegable})
}

/// `Approval::to_wire` of ctl's `native_nested.rs`, written out.
#[allow(clippy::too_many_arguments)]
fn ctl_approval(
    parent_inc: &str,
    policy_version: u64,
    child_inc: &str,
    root: &Path,
    binds: Vec<Value>,
    memory: u64,
    pids: u64,
    nest_depth: u32,
) -> Value {
    json!({
        "parent_incarnation": parent_inc,
        "policy_version": policy_version,
        "child_incarnation": child_inc,
        "request": {
            "root": root, "binds": binds,
            "bounds": {"memory_bytes": memory, "pids": pids},
            "network": "private_loopback", "identity": {"map_user": Value::Null},
            "capabilities": [], "credentials": [],
            "nest_depth": nest_depth,
            "required": ["no_new_privs", "empty_capabilities", "filesystem_confinement",
                         "namespace_denial", "private_loopback_only"],
        },
    })
}

/// A request for a child whose root is `<parent_work>/<name>` and whose own grant `work` is that root.
fn good_approval(
    d: &Dirs,
    parent_work: &Path,
    name: &str,
    parent_inc: &str,
    version: u64,
    child_inc: &str,
    nest_depth: u32,
) -> Value {
    let child_root = parent_work.join(name);
    std::fs::create_dir_all(&child_root).unwrap();
    ctl_approval(
        parent_inc,
        version,
        child_inc,
        &child_root,
        vec![
            wire_bind("usr", &d.usr, &d.usr, "read_only", true),
            wire_bind("work", &child_root, &child_root, "read_write", true),
        ],
        32 << 20,
        32,
        nest_depth,
    )
}

/// `ParentPolicy::to_wire`, written out.
fn ctl_policy(version: u64, d: &Dirs, memory: u64, pids: u64, max_depth: u32) -> Value {
    json!({
        "incarnation": uuid(1), "version": version, "depth": 1, "max_depth": max_depth,
        "bounds": {"memory_bytes": memory, "pids": pids},
        "grants": [
            {"name": "work", "path": d.work, "access": "read_write", "delegable": true},
            {"name": "usr", "path": d.usr, "access": "read_only", "delegable": true},
        ],
    })
}

fn label(scope: &str) -> String {
    format!("nest-{scope}")
}

// ---- a client of the raw socket ----------------------------------------------------------------------------

static NEXT_ID: AtomicU64 = AtomicU64::new(100);

struct Client {
    w: UnixStream,
    r: BufReader<UnixStream>,
    token: String,
    session: String,
}

type Outcome = Result<Value, (String, String)>;

impl Client {
    fn connect(sock: &Path, token: &str) -> Client {
        let s = UnixStream::connect(sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        Client {
            w: s.try_clone().unwrap(),
            r: BufReader::new(s),
            token: token.to_owned(),
            session: uuid(NEXT_ID.fetch_add(1, Ordering::SeqCst)),
        }
    }

    fn call(&mut self, mut line: Value) -> Value {
        line["token"] = Value::String(self.token.clone());
        writeln!(self.w, "{line}").unwrap();
        let mut out = String::new();
        self.r.read_line(&mut out).unwrap();
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("reply {out:?}: {e}"))
    }

    fn capabilities(&mut self) -> Value {
        let v = self.call(json!({"op": "capabilities", "hello": {"versions": [1]}}));
        assert_eq!(v["ok"], true, "{v}");
        v["result"]["capabilities"].clone()
    }

    fn operations(&mut self) -> Vec<String> {
        self.capabilities()["operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o.as_str().unwrap().to_owned())
            .collect()
    }

    /// One mutation frame as `WireHost::submit_at` writes it, with the request id chosen by `request`.
    fn mutation_with(&mut self, request: &str, scope: &str, body: Value) -> Value {
        self.call(json!({
            "protocol": 1,
            "session": self.session,
            "request": request,
            "scope": {"deployment_id": DEPLOYMENT, "service_id": label(scope)},
            "expected_generation": Value::Null,
            "incarnation": Value::Null,
            "body": body,
        }))
    }

    fn mutation(&mut self, scope: &str, body: Value) -> Outcome {
        let request = uuid(NEXT_ID.fetch_add(1, Ordering::SeqCst));
        let reply = self.mutation_with(&request, scope, body.clone());
        outcome_of(&reply, Some((&request, scope, &body)))
    }

    fn query(&mut self, q: &str, scope: &str) -> Outcome {
        let reply = self.call(json!({
            "protocol": 1, "query": q,
            "scope": {"deployment_id": DEPLOYMENT, "service_id": label(scope)},
            "name": scope,
        }));
        outcome_of(&reply, None)
    }

    fn prepare(&mut self, scope: &str, parent: &str, approval: Value) -> Outcome {
        self.mutation(
            scope,
            json!({"op": "nest_prepare", "scope": scope, "parent": parent, "approval": approval,
                   "command": ["unused"], "cwd": "/"}),
        )
    }

    fn simple(&mut self, op: &str, scope: &str) -> Outcome {
        self.mutation(scope, json!({"op": op, "scope": scope}))
    }
}

/// The body digest ctl's `body_digest` computes: sha256 of the canonical JSON of the frame's scope,
/// generation, incarnation and body.
fn digest_of(scope: &str, body: &Value) -> String {
    let v = json!({
        "scope": {"deployment_id": DEPLOYMENT, "service_id": label(scope)},
        "expected_generation": Value::Null,
        "incarnation": Value::Null,
        "body": body,
    });
    let mut out = String::new();
    fastenv::backend::canonical_json(&v, &mut out);
    format!(
        "sha256:{}",
        hex::encode(sha2::Sha256::digest(out.as_bytes()))
    )
}

/// What `submit_at` and `error_of` of ctl's adapter make of a reply: the result of a succeeded operation
/// whose request and digest echo the ones sent, else the refusal's `(field, reason)`.
fn outcome_of(reply: &Value, sent: Option<(&str, &str, &Value)>) -> Outcome {
    if reply["ok"] != true {
        let e = &reply["error"];
        if let Some(r) = e.get("refusal") {
            return Err((
                r["field"].as_str().unwrap_or("request").to_owned(),
                r["reason"].as_str().unwrap_or("").to_owned(),
            ));
        }
        return Err((
            e["kind"].as_str().unwrap_or("?").to_owned(),
            e["message"].as_str().unwrap_or("").to_owned(),
        ));
    }
    let r = &reply["result"];
    if let Some((request, scope, body)) = sent {
        assert_eq!(r["request"], request, "the reply echoes the request id");
        assert_eq!(
            r["digest"],
            digest_of(scope, body),
            "the reply digest is the one ctl computes"
        );
        assert_eq!(r["state"], "succeeded", "{reply}");
        return Ok(r["result"].clone());
    }
    Ok(r.clone())
}

fn code(o: &Outcome) -> &str {
    match o {
        Ok(_) => "ok",
        Err((f, _)) => f.as_str(),
    }
}

// ---- the rig ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Opts {
    max_depth: u32,
    narrow: bool,
    defeat: NestDefeat,
    /// The root's spawner pins a policy that holds the whole filesystem (a rig with no independent pin).
    wide_pin: bool,
    forged_layer_one: bool,
    nest: bool,
}

impl Opts {
    fn normal() -> Opts {
        Opts {
            max_depth: 4,
            narrow: true,
            defeat: NestDefeat::None,
            wide_pin: false,
            forged_layer_one: false,
            nest: true,
        }
    }
}

struct Rig {
    _tmp: tempfile::TempDir,
    d: Dirs,
    rt: Arc<NestRuntime>,
    server: Arc<wire_server::Server>,
    service: Option<Arc<NestService>>,
    calls: Arc<AtomicUsize>,
    sock: PathBuf,
    token: String,
    labels: Vec<String>,
}

fn identity_subtree() -> Box<dyn Subtree> {
    let mut s = IdentitySubtree::new().unwrap();
    s.settle = Duration::from_secs(5);
    Box::new(s)
}

fn trust(
    parent: &Policy,
    inc: String,
    req: fastenv::ns::nest::ChildRequest,
) -> Result<fastenv::ns::nest::Approval, fastenv::ns::nest::NestRefusal> {
    Ok(fastenv::ns::nest::Approval::injected(parent, inc, req))
}

fn start_root(
    d: &Dirs,
    rt: &NestRuntime,
    calls: &Arc<AtomicUsize>,
    policy: Policy,
    pinned: Policy,
) -> fastenv::ns::nest::runtime::VerifiedParent {
    let (host_end, scope_end) = wire::pair().unwrap();
    let authority = ParentAuthority::pin(pinned).unwrap();
    let mut l = SleepLaunch {
        calls: calls.clone(),
        markers: d.markers.clone(),
    };
    std::thread::spawn(move || serve(scope_end, authority, &mut l));
    let (barrier_r, w) = std::io::pipe().unwrap();
    let (status_r, status_w) = std::io::pipe().unwrap();
    std::mem::forget((barrier_r, status_r));
    let ends = ChildEnds {
        status: File::from(std::os::fd::OwnedFd::from(status_w)),
        barrier: File::from(std::os::fd::OwnedFd::from(w)),
        order: Some(Link::new(host_end)),
    };
    let cg = DirCgroups.create(&d.cg, "root", &B1).unwrap();
    let process = Command::new("sleep")
        .arg("300")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    rt.adopt_root("root", policy, cg, ends, Some(process))
        .unwrap()
}

fn ops_granted() -> BTreeSet<String> {
    [
        "capabilities",
        "nest_prepare",
        "nest_activate",
        "nest_cancel",
        "nest_stop",
        "nest_narrow",
        "nest_inventory",
        "nest_ready",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

fn rig(o: Opts, scopes: &[&str]) -> Rig {
    let tmp = tempfile::Builder::new()
        .prefix("fe-wirenest-")
        .tempdir_in(scratch_base())
        .unwrap();
    let d = dirs(&tmp.path().join("nest"));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut rt = NestRuntime::open(
        &d.root.join("journal"),
        Box::new(DirCgroups),
        identity_subtree(),
        NestLimits {
            max_depth: o.max_depth,
            max_live_scopes: 16,
        },
        EPOCH,
    )
    .unwrap()
    .with_reply_pid_identity();
    if o.narrow {
        rt = rt.with_spawner_narrowing();
    }
    if o.forged_layer_one {
        rt = rt.with_admission(trust);
    }
    let rt = Arc::new(rt);
    let policy = root_policy(&d, o.max_depth);
    let pinned = if o.wide_pin {
        Policy {
            grants: vec![pgrant("all", Path::new("/"), Access::ReadWrite, true)],
            bounds: Bounds {
                memory_bytes: u64::MAX >> 1,
                pids: u64::MAX >> 1,
            },
            ..policy.clone()
        }
    } else {
        policy.clone()
    };
    start_root(&d, &rt, &calls, policy, pinned);
    let service = o.nest.then(|| {
        let s = Arc::new(NestService::new(rt.clone(), EPOCH, o.narrow).with_defeat(o.defeat));
        s.register_root("root", "root", PRINCIPAL);
        s
    });

    let host = fixture::Host::new(&tmp.path().join("host")).unwrap();
    let job = tmp.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let mut cfg = wire_server::Config::new(
        tmp.path().join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.nest = service.clone();
    let launcher = Arc::new(PlainHold {
        dir: job,
        defeat: None,
    });
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe())).unwrap();
    let pid = std::process::id();
    let seen = fastenv::recovery::observe_proc(Path::new("/proc"), pid)
        .unwrap()
        .unwrap();
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let peer = Peer {
        uid,
        pid,
        start_time: seen.start_time,
        cgroup: seen.cgroup,
    };
    server
        .authority()
        .enroll(Enrollment::controller(
            PRINCIPAL,
            &peer,
            &host_boot_id().unwrap(),
        ))
        .unwrap();
    let labels: Vec<String> = scopes
        .iter()
        .map(|s| label(s))
        .chain([label("root")])
        .collect();
    let set = |v: Vec<String>| -> BTreeSet<String> { v.into_iter().collect() };
    let grant = Grant {
        ops: ops_granted(),
        deployments: set(vec![DEPLOYMENT.into()]),
        services: set(labels.clone()),
        replica_families: Default::default(),
        images: BTreeSet::new(),
        endpoints: BTreeSet::new(),
        mounts: BTreeSet::new(),
        tiers: BTreeSet::new(),
        profiles: BTreeSet::new(),
        ceilings: Default::default(),
        mutation_budget: None,
    };
    let issued = server
        .authority()
        .issue_root(PRINCIPAL, "job-wire-nesting", grant, None, None)
        .expect("issue the caller's token");
    let sock = tmp.path().join("s");
    let listener = fastenv::service::bind(&sock).expect("bind the socket");
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = serving.serve(listener);
    });
    Rig {
        token: issued.token.expose().to_owned(),
        _tmp: tmp,
        d,
        rt,
        server,
        service,
        calls,
        sock,
        labels,
    }
}

impl Rig {
    fn client(&self) -> Client {
        Client::connect(&self.sock, &self.token)
    }

    /// The policy version and incarnation of the root, as the controller reads them.
    fn root_inc(&self) -> String {
        uuid(1)
    }

    /// Put the real pid of a held or released fixture child into its fixture leaf cgroup, the way the
    /// kernel's placement would: the fixture's cgroups are files, so the test writes the file.
    fn place(&self, rid: &str) -> u32 {
        let node = self.rt.tree().node(rid).unwrap();
        let pid = node.identity.expect("the reply pid identity").pid;
        let leaf = node.cgroup.unwrap().join("self").join("cgroup.procs");
        std::fs::write(leaf, format!("{pid}\n")).unwrap();
        pid
    }

    fn state(&self, rid: &str) -> Option<State> {
        self.rt.tree().state(rid)
    }

    fn marker(&self, rid: &str) -> bool {
        self.d.markers.join(rid).exists()
    }

    fn wait_marker(&self, rid: &str) {
        let until = std::time::Instant::now() + Duration::from_secs(20);
        while !self.marker(rid) {
            assert!(std::time::Instant::now() < until, "{rid} never ran");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn approval(&self, parent_work: &Path, name: &str, child_inc: u64, nest_depth: u32) -> Value {
        good_approval(
            &self.d,
            parent_work,
            name,
            &self.root_inc(),
            1,
            &uuid(child_inc),
            nest_depth,
        )
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        for n in self.rt.tree().snapshot() {
            if let Some(i) = n.identity {
                let still = fastenv::ns::nest::tree::Identity::observe(i.pid)
                    .ok()
                    .flatten();
                if still.is_some_and(|now| now.start_time == i.start_time) {
                    // SAFETY: SIGKILL to a pid whose start time was just matched.
                    unsafe { libc::kill(i.pid as i32, libc::SIGKILL) };
                }
            }
        }
        let _ = &self.server;
        let _ = &self.labels;
    }
}

// ---- the capability report ----------------------------------------------------------------------------------

const LIFECYCLE: [&str; 7] = [
    "create", "prepare", "activate", "replace", "stop", "exec", "remove",
];

#[test]
fn the_capability_report_lists_the_nesting_operations_a_server_serves_and_no_other() {
    // A server with no nesting service lists none of them, and its seven lifecycle names are unchanged.
    let none = rig(
        Opts {
            nest: false,
            ..Opts::normal()
        },
        &[],
    );
    assert_eq!(none.client().operations(), LIFECYCLE);
    // A server whose spawners cannot narrow lists six, not `nest_narrow`.
    let no_narrow = rig(
        Opts {
            narrow: false,
            ..Opts::normal()
        },
        &[],
    );
    let ops = no_narrow.client().operations();
    assert_eq!(ops[..7], LIFECYCLE);
    assert_eq!(
        ops[7..],
        [
            "nest_prepare",
            "nest_activate",
            "nest_cancel",
            "nest_stop",
            "nest_inventory",
            "nest_ready"
        ]
    );
    // A server that serves all seven lists all seven.
    let all = rig(Opts::normal(), &[]);
    let ops = all.client().operations();
    for op in [
        "nest_prepare",
        "nest_activate",
        "nest_cancel",
        "nest_stop",
        "nest_narrow",
        "nest_inventory",
        "nest_ready",
    ] {
        assert!(ops.iter().any(|o| o == op), "{op} in {ops:?}");
    }
    assert_eq!(ops.len(), 14);
}

#[test]
fn an_operation_the_server_does_not_list_is_refused_by_name_with_no_effect() {
    let none = rig(
        Opts {
            nest: false,
            ..Opts::normal()
        },
        &["c1"],
    );
    let mut c = none.client();
    let before = none.calls.load(Ordering::SeqCst);
    let a = none.approval(&none.d.work, "c1", 2, 0);
    let r = c.prepare("c1", "root", a);
    assert_eq!(code(&r), "op", "{r:?}");
    assert!(r.unwrap_err().1.contains("nest_prepare"), "names the op");
    assert_eq!(code(&c.query("nest_inventory", "root")), "query");
    assert_eq!(code(&c.query("nest_ready", "root")), "query");
    assert_eq!(none.calls.load(Ordering::SeqCst), before, "nothing ran");
    assert_eq!(none.state("c1"), None, "nothing was reserved");

    // A server with no in-place narrowing refuses `nest_narrow` by name and changes nothing.
    let nn = rig(
        Opts {
            narrow: false,
            ..Opts::normal()
        },
        &[],
    );
    let mut c = nn.client();
    let r = c.mutation(
        "root",
        json!({"op": "nest_narrow", "scope": "root", "policy": ctl_policy(2, &nn.d, 32 << 20, 32, 4)}),
    );
    assert_eq!(code(&r), "op", "{r:?}");
    assert!(r.unwrap_err().1.contains("nest_narrow"));
    assert_eq!(nn.rt.policy_of("root").unwrap().version, 1);
}

// ---- the served frames -----------------------------------------------------------------------------------

#[test]
fn prepare_activate_ready_inventory_and_stop_run_through_the_served_frames() {
    let rig = rig(Opts::normal(), &["c1"]);
    let mut c = rig.client();
    // The root answers the queries before any child exists.
    let inv = c.query("nest_inventory", "root").unwrap();
    assert_eq!(inv["scope"], "root");
    assert_eq!(inv["immediate"], json!([]));
    assert_eq!(inv["descendants"], json!([]));

    let a = rig.approval(&rig.d.work, "c1", 2, 0);
    let held = c.prepare("c1", "root", a).expect("prepare");
    assert_eq!(held, json!({"scope": "c1", "held": true}));
    let rid = label("c1");
    assert_eq!(rig.state(&rid), Some(State::Reserved));
    assert!(!rig.marker(&rid), "a prepared child runs nothing");
    assert_eq!(
        c.query("nest_ready", "c1").unwrap()["ready"],
        false,
        "held is not ready"
    );

    c.simple("nest_activate", "c1").expect("activate");
    assert_eq!(rig.state(&rid), Some(State::Active));
    rig.wait_marker(&rid);
    let pid = rig.place(&rid);
    assert_eq!(c.query("nest_ready", "c1").unwrap()["ready"], true);
    let inv = c.query("nest_inventory", "c1").unwrap();
    assert_eq!(inv["scope"], "c1", "the answer names the scope asked about");
    assert_eq!(inv["immediate"], json!([pid]));
    assert_eq!(inv["descendants"], json!([]));

    c.simple("nest_stop", "c1").expect("stop");
    assert_eq!(rig.state(&rid), Some(State::Closed));
    let ident = rig.rt.tree().node(&rid).unwrap().identity.unwrap();
    assert!(
        fastenv::ns::nest::tree::Identity::observe(ident.pid)
            .unwrap()
            .is_none_or(|now| now.start_time != ident.start_time),
        "the child's process is gone"
    );
    // Stop is idempotent: a second stop with a new request id is a success.
    c.simple("nest_stop", "c1").expect("a second stop");
    assert_eq!(c.query("nest_ready", "c1").unwrap()["ready"], false);
}

#[test]
fn a_prepared_child_that_is_cancelled_never_runs() {
    let rig = rig(Opts::normal(), &["c1"]);
    let mut c = rig.client();
    let a = rig.approval(&rig.d.work, "c1", 2, 0);
    c.prepare("c1", "root", a).unwrap();
    c.simple("nest_cancel", "c1").expect("cancel");
    assert_eq!(rig.state(&label("c1")), Some(State::Cancelled));
    std::thread::sleep(Duration::from_millis(300));
    assert!(!rig.marker(&label("c1")), "a cancelled child ran nothing");
    // Its claim is spent: it cannot be activated afterwards.
    let r = c.simple("nest_activate", "c1");
    assert!(r.is_err(), "{r:?}");
    assert_eq!(rig.state(&label("c1")), Some(State::Cancelled));
}

#[test]
fn a_request_id_replays_its_answer_and_a_changed_body_is_refused() {
    let rig = rig(Opts::normal(), &["c1"]);
    let mut c = rig.client();
    let a = rig.approval(&rig.d.work, "c1", 2, 0);
    let body = json!({"op": "nest_prepare", "scope": "c1", "parent": "root", "approval": a,
                      "command": ["unused"], "cwd": "/"});
    let request = uuid(9_000_001);
    let first = c.mutation_with(&request, "c1", body.clone());
    let again = c.mutation_with(&request, "c1", body.clone());
    assert_eq!(first, again, "the same request id gets the same answer");
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(rig.calls.load(Ordering::SeqCst), 1, "one child, not two");
    let mut changed = body;
    changed["command"] = json!(["something-else"]);
    let r = outcome_of(&c.mutation_with(&request, "c1", changed), None);
    assert_eq!(code(&r), "request", "{r:?}");
    assert_eq!(rig.calls.load(Ordering::SeqCst), 1);
    // A scope id is used once: the same scope under a new request id is a duplicate.
    let a2 = rig.approval(&rig.d.work, "c1", 3, 0);
    assert_eq!(code(&c.prepare("c1", "root", a2)), "duplicate-scope");
}

// ---- refusals ---------------------------------------------------------------------------------------------

#[test]
fn wrong_parent_and_stale_policy_are_refused_before_any_child_exists() {
    let rig = rig(Opts::normal(), &["c1", "c2", "c3"]);
    let mut c = rig.client();
    let before = rig.calls.load(Ordering::SeqCst);
    // An approval made for another parent incarnation.
    let a = good_approval(&rig.d, &rig.d.work, "c1", &uuid(99), 1, &uuid(2), 0);
    assert_eq!(code(&c.prepare("c1", "root", a)), "wrong-parent");
    // A parent that does not exist.
    let a = rig.approval(&rig.d.work, "c2", 3, 0);
    assert_eq!(code(&c.prepare("c2", "no-such-parent", a)), "wrong-parent");
    // An approval decided against another policy version.
    let a = good_approval(&rig.d, &rig.d.work, "c3", &rig.root_inc(), 7, &uuid(4), 0);
    let r = c.prepare("c3", "root", a);
    assert_eq!(code(&r), "stale-policy", "{r:?}");
    assert_eq!(r.unwrap_err().1, "pinned=1");
    assert_eq!(
        rig.calls.load(Ordering::SeqCst),
        before,
        "no process started"
    );
    for s in ["c1", "c2", "c3"] {
        assert_eq!(rig.state(&label(s)), None, "{s} reserved nothing");
    }
}

#[test]
fn a_scope_of_another_principal_is_not_reachable_through_a_frame() {
    let rig = rig(Opts::normal(), &["c1", "theirs"]);
    // The same runtime also holds a root that belongs to someone else.
    let service = rig.service.as_ref().unwrap();
    service.register_root("theirs", "root", "someone-else");
    let mut c = rig.client();
    let a = rig.approval(&rig.d.work, "c1", 2, 0);
    assert_eq!(code(&c.prepare("c1", "theirs", a)), "wrong-parent");
    assert_eq!(code(&c.query("nest_inventory", "theirs")), "not_found");
    assert_eq!(code(&c.query("nest_ready", "theirs")), "not_found");
    assert_eq!(code(&c.simple("nest_stop", "theirs")), "scope");
    assert_eq!(
        rig.state("root"),
        Some(State::Active),
        "their root still runs"
    );
}

/// The wider-child cases, each refused by a stable code. Returns the `(code, process count)` pairs.
fn wider_child_cases(rig: &Rig) -> Vec<(String, usize)> {
    let mut c = rig.client();
    let d = &rig.d;
    let mut seen = Vec::new();
    // 1. a bind from outside every grant the parent holds.
    let root = d.work.join("w1");
    std::fs::create_dir_all(&root).unwrap();
    let outside = d.root.join("outside");
    let a = ctl_approval(
        &rig.root_inc(),
        1,
        &uuid(11),
        &root,
        vec![
            wire_bind("x", &outside, &outside, "read_only", false),
            wire_bind("work", &root, &root, "read_write", true),
        ],
        32 << 20,
        32,
        0,
    );
    seen.push((
        code(&c.prepare("w1", "root", a)).to_owned(),
        rig.calls.load(Ordering::SeqCst),
    ));
    // 2. more memory than the parent holds.
    let a = good_approval(d, &d.work, "w2", &rig.root_inc(), 1, &uuid(12), 0);
    let mut a = a;
    a["request"]["bounds"] = json!({"memory_bytes": 1u64 << 40, "pids": 1u64 << 20});
    seen.push((
        code(&c.prepare("w2", "root", a)).to_owned(),
        rig.calls.load(Ordering::SeqCst),
    ));
    // 3. read-write on a grant the parent holds read-only.
    let root3 = d.work.join("w3");
    std::fs::create_dir_all(&root3).unwrap();
    let a = ctl_approval(
        &rig.root_inc(),
        1,
        &uuid(13),
        &root3,
        vec![
            wire_bind("usr", &d.usr, &d.usr, "read_write", true),
            wire_bind("work", &root3, &root3, "read_write", true),
        ],
        32 << 20,
        32,
        0,
    );
    seen.push((
        code(&c.prepare("w3", "root", a)).to_owned(),
        rig.calls.load(Ordering::SeqCst),
    ));
    // 4. a depth the parent was not given.
    let a = good_approval(d, &d.work, "w4", &rig.root_inc(), 1, &uuid(14), 9);
    seen.push((
        code(&c.prepare("w4", "root", a)).to_owned(),
        rig.calls.load(Ordering::SeqCst),
    ));
    seen
}

#[test]
fn a_child_cannot_widen_what_its_parent_holds_whichever_layer_looks() {
    let rig = rig(Opts::normal(), &["w1", "w2", "w3", "w4", "ok"]);
    // Positive control: a request inside the parent's grants is served, so the refusals below are
    // about the width of the request and not the shape of the frame.
    let mut c = rig.client();
    let a = rig.approval(&rig.d.work, "ok", 20, 0);
    c.prepare("ok", "root", a)
        .expect("a narrower child is served");
    let before = rig.calls.load(Ordering::SeqCst);
    let seen = wider_child_cases(&rig);
    let codes: Vec<&str> = seen.iter().map(|(c, _)| c.as_str()).collect();
    assert_eq!(
        codes,
        [
            "outside-grant",
            "widens",
            "access-widening",
            "depth-exceeded"
        ],
        "{seen:?}"
    );
    assert!(
        seen.iter().all(|(_, n)| *n == before),
        "no refused frame started a process: {seen:?}"
    );
    for s in ["w1", "w2", "w3", "w4"] {
        assert!(
            !matches!(
                rig.state(&label(s)),
                Some(State::Reserved | State::Active | State::Activating)
            ),
            "{s} holds no live claim"
        );
    }
}

#[test]
fn a_child_has_no_further_delegation_unless_its_request_asked_for_it() {
    let rig = rig(Opts::normal(), &["c1", "g1", "c2", "g2"]);
    let mut c = rig.client();
    // A child given no depth.
    let a = rig.approval(&rig.d.work, "c1", 2, 0);
    c.prepare("c1", "root", a).unwrap();
    c.simple("nest_activate", "c1").unwrap();
    // Its grandchild request is inside the child's grants, so only the depth can refuse it.
    let c1_work = rig.d.work.join("c1");
    let g = good_approval(&rig.d, &c1_work, "g1", &uuid(2), 1, &uuid(3), 0);
    let r = c.prepare("g1", "c1", g);
    assert_eq!(code(&r), "depth-exceeded", "{r:?}");
    assert_eq!(rig.state(&label("g1")), None);
    // Positive control: a child asked to delegate once can have a child.
    let a = rig.approval(&rig.d.work, "c2", 4, 1);
    c.prepare("c2", "root", a).unwrap();
    c.simple("nest_activate", "c2").unwrap();
    let c2_work = rig.d.work.join("c2");
    let g = good_approval(&rig.d, &c2_work, "g2", &uuid(4), 1, &uuid(5), 0);
    c.prepare("g2", "c2", g)
        .expect("a delegating child has a child");
    assert_eq!(rig.state(&label("g2")), Some(State::Reserved));
}

#[test]
fn the_subtree_inventory_lists_exactly_the_approved_descendants() {
    let rig = rig(Opts::normal(), &["c1", "g1", "h1"]);
    let mut c = rig.client();
    let a = rig.approval(&rig.d.work, "c1", 2, 1);
    c.prepare("c1", "root", a).unwrap();
    c.simple("nest_activate", "c1").unwrap();
    rig.wait_marker(&label("c1"));
    let child_pid = rig.place(&label("c1"));
    let c1_work = rig.d.work.join("c1");
    let g = good_approval(&rig.d, &c1_work, "g1", &uuid(2), 1, &uuid(3), 0);
    c.prepare("g1", "c1", g).unwrap();
    c.simple("nest_activate", "c1").unwrap_err();
    c.simple("nest_activate", "g1").unwrap();
    rig.wait_marker(&label("g1"));
    let grand_pid = rig.place(&label("g1"));
    let inv = c.query("nest_inventory", "c1").unwrap();
    assert_eq!(inv["immediate"], json!([child_pid]));
    assert_eq!(inv["descendants"], json!([grand_pid]));
    // The grandchild is not delegating, so a third level is refused and the inventory is unchanged.
    let h = good_approval(&rig.d, &c1_work.join("g1"), "h1", &uuid(3), 1, &uuid(6), 0);
    assert_eq!(code(&c.prepare("h1", "g1", h)), "depth-exceeded");
    assert_eq!(
        c.query("nest_inventory", "c1").unwrap()["descendants"],
        json!([grand_pid])
    );
    // Stopping the child ends the grandchild with it, and the answer is success only because the
    // whole subtree was observed empty.
    c.simple("nest_stop", "c1").unwrap();
    assert_eq!(rig.state(&label("g1")), Some(State::Closed));
    assert_eq!(rig.state(&label("c1")), Some(State::Closed));
}

// ---- policy tightening ----------------------------------------------------------------------------------

#[test]
fn narrowing_a_parent_makes_old_approvals_stale_and_wider_requests_refused() {
    let rig = rig(Opts::normal(), &["c1", "c2", "c3"]);
    let mut c = rig.client();
    // A request that fits today.
    let a = rig.approval(&rig.d.work, "c1", 2, 0);
    c.prepare("c1", "root", a.clone())
        .expect("fits at version 1");
    // Narrow the root: version 2, a smaller memory ceiling than the 32 MiB c1 asked for.
    let narrower = ctl_policy(2, &rig.d, 16 << 20, 32, 4);
    let n = c
        .mutation(
            "root",
            json!({"op": "nest_narrow", "scope": "root", "policy": narrower}),
        )
        .expect("narrow");
    assert_eq!(n["version"], 2);
    assert_eq!(rig.rt.policy_of("root").unwrap().version, 2);
    assert_eq!(
        rig.rt.policy_of("root").unwrap().bounds.memory_bytes,
        16 << 20
    );
    // The approval decided at version 1 is stale.
    let r = c.prepare("c2", "root", rig.approval(&rig.d.work, "c2", 3, 0));
    assert_eq!(code(&r), "stale-policy", "{r:?}");
    assert_eq!(r.unwrap_err().1, "pinned=2");
    // A fresh approval at version 2 that still asks for the old width is refused by the ceiling.
    let wide = good_approval(&rig.d, &rig.d.work, "c3", &rig.root_inc(), 2, &uuid(4), 0);
    let r = c.prepare("c3", "root", wide);
    assert_eq!(code(&r), "widens", "{r:?}");
    // And one inside the new ceiling is served.
    let mut fits = good_approval(&rig.d, &rig.d.work, "c3", &rig.root_inc(), 2, &uuid(5), 0);
    fits["request"]["bounds"] = json!({"memory_bytes": 8u64 << 20, "pids": 8});
    c.prepare("c3", "root", fits).expect("fits at version 2");
}

#[test]
fn a_narrowing_that_is_not_strictly_narrower_changes_nothing() {
    let rig = rig(Opts::normal(), &[]);
    let mut c = rig.client();
    let cases = [
        ("a wider ceiling", ctl_policy(2, &rig.d, 128 << 20, 64, 4)),
        ("a deeper maximum", ctl_policy(2, &rig.d, 32 << 20, 32, 9)),
        ("the same version", ctl_policy(1, &rig.d, 32 << 20, 32, 4)),
        ("a skipped version", ctl_policy(3, &rig.d, 32 << 20, 32, 4)),
    ];
    for (what, policy) in cases {
        let r = c.mutation(
            "root",
            json!({"op": "nest_narrow", "scope": "root", "policy": policy}),
        );
        assert_eq!(code(&r), "narrow-widens", "{what}: {r:?}");
        assert_eq!(rig.rt.policy_of("root").unwrap().version, 1, "{what}");
    }
    // A new delegation on a read-only grant.
    let mut p = ctl_policy(2, &rig.d, 32 << 20, 32, 4);
    p["grants"][1]["access"] = json!("read_write");
    let r = c.mutation(
        "root",
        json!({"op": "nest_narrow", "scope": "root", "policy": p}),
    );
    assert_eq!(code(&r), "narrow-widens", "{r:?}");
    assert_eq!(rig.rt.policy_of("root").unwrap().version, 1);
}

// ---- the gate ---------------------------------------------------------------------------------------------

#[test]
fn a_host_path_word_is_refused_everywhere_except_a_binds_source_in_nest_prepare() {
    let rig = rig(Opts::normal(), &["c1"]);
    let mut c = rig.client();
    // `source` outside `approval.request.binds` on a nesting frame is refused by the gate. The gate
    // replies with the whole refusal object, so the outcome names the refused field (melt deploy.md).
    let r = c.mutation(
        "c1",
        json!({"op": "nest_stop", "scope": "c1", "source": "/etc"}),
    );
    assert_eq!(
        r,
        Err(("source".to_owned(), "host-path-refused".to_owned()))
    );
    // So is a smuggled one in the same frame as a good prepare.
    let mut a = rig.approval(&rig.d.work, "c1", 2, 0);
    a["request"]["source"] = json!("/etc");
    let r = c.prepare("c1", "root", a);
    assert_eq!(
        r,
        Err(("source".to_owned(), "host-path-refused".to_owned()))
    );
    // And a host hook key.
    let r = c.mutation(
        "c1",
        json!({"op": "nest_cancel", "scope": "c1", "pre_start": "/bin/true"}),
    );
    assert_eq!(
        r,
        Err(("pre_start".to_owned(), "host-hook-refused".to_owned()))
    );
    assert_eq!(rig.state(&label("c1")), None);
}

#[test]
fn a_scope_the_grant_does_not_name_is_refused_by_the_gate() {
    let rig = rig(Opts::normal(), &[]);
    let mut c = rig.client();
    let a = rig.approval(&rig.d.work, "c1", 2, 0);
    // `c1` is not among the grant's service ids.
    let r = c.prepare("c1", "root", a);
    assert_eq!(r, Err(("scope".to_owned(), "scope-denied".to_owned())));
    assert_eq!(rig.state(&label("c1")), None);
}

// ---- the defeat runs ---------------------------------------------------------------------------------------

#[test]
fn defeat_without_the_independent_parent_policy_check_a_wider_child_is_served() {
    // The positive test: every wider child is refused, none starts a process.
    let sound = rig(Opts::normal(), &["w1", "w2", "w3", "w4"]);
    let seen = wider_child_cases(&sound);
    assert!(
        seen.iter().all(|(c, _)| c != "ok"),
        "the sound server refuses every wider child: {seen:?}"
    );
    assert_eq!(sound.calls.load(Ordering::SeqCst), 0);

    // The defeated server trusts the controller's approval, runs a layer 1 that approves the
    // request, and its parent's spawner pins what the request says instead of the host's policy.
    let defeated = rig(
        Opts {
            defeat: NestDefeat::NoParentPolicyCheck,
            wide_pin: true,
            forged_layer_one: true,
            ..Opts::normal()
        },
        &["w1", "w2", "w3", "w4"],
    );
    let seen = wider_child_cases(&defeated);
    assert!(
        seen.iter().any(|(c, _)| c == "ok"),
        "the defeated server serves a wider child: {seen:?}"
    );
    assert!(
        defeated.calls.load(Ordering::SeqCst) > 0,
        "and a wider child's process started"
    );
    // The stale approval, which the sound server refused above, is honoured too.
    let mut c = defeated.client();
    let stale = good_approval(
        &defeated.d,
        &defeated.d.work,
        "w1",
        &uuid(99),
        7,
        &uuid(30),
        0,
    );
    let r = c.prepare("w1", "root", stale);
    assert_ne!(code(&r), "stale-policy");
    assert_ne!(code(&r), "wrong-parent");
}

#[test]
fn defeat_delegating_by_default_a_child_creates_a_grandchild_it_was_not_given() {
    let scenario = |rig: &Rig| -> (Outcome, Vec<u32>) {
        let mut c = rig.client();
        let a = rig.approval(&rig.d.work, "c1", 2, 0);
        c.prepare("c1", "root", a).unwrap();
        c.simple("nest_activate", "c1").unwrap();
        rig.wait_marker(&label("c1"));
        let child_pid = rig.place(&label("c1"));
        let c1_work = rig.d.work.join("c1");
        let g = good_approval(&rig.d, &c1_work, "g1", &uuid(2), 1, &uuid(3), 0);
        let r = c.prepare("g1", "c1", g);
        if r.is_ok() {
            c.simple("nest_activate", "g1").unwrap();
            rig.wait_marker(&label("g1"));
            rig.place(&label("g1"));
        }
        let inv = c.query("nest_inventory", "c1").unwrap();
        let mut seen = vec![child_pid];
        seen.extend(
            inv["descendants"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p.as_u64().unwrap() as u32),
        );
        (r, seen)
    };
    let sound = rig(Opts::normal(), &["c1", "g1"]);
    let (r, seen) = scenario(&sound);
    assert_eq!(code(&r), "depth-exceeded", "{r:?}");
    assert_eq!(seen.len(), 1, "the subtree is the child alone: {seen:?}");

    let defeated = rig(
        Opts {
            defeat: NestDefeat::DelegateByDefault,
            ..Opts::normal()
        },
        &["c1", "g1"],
    );
    let (r, seen) = scenario(&defeated);
    assert!(
        r.is_ok(),
        "the defeated server lets the child delegate: {r:?}"
    );
    assert_eq!(
        seen.len(),
        2,
        "and the inventory lists a descendant nobody approved: {seen:?}"
    );
}

// ---- the grant tier ---------------------------------------------------------------------------------------

#[test]
fn grant_host_the_served_frames_run_real_children_with_the_installed_launcher() {
    let test = "grant_host_the_served_frames_run_real_children_with_the_installed_launcher";
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: needs FASTENV_HOST_GRANT=1 on a grant host, a fastenv-ns that lists nest-scope, a delegated cgroup v2 subtree with memory and pids, and a merged /usr"));
        return;
    }
    grant_host::run(test);
}

mod grant_host {
    use super::*;
    use fastenv::grant::GRANT_PATH;
    use fastenv::ns::nest::cgroups;
    use fastenv::ns::nest::tree::CgroupSubtree;
    use fastenv::ns::{Bind, RunSpec};

    fn features() -> Vec<String> {
        Command::new(GRANT_PATH)
            .arg("features")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    struct CgGuard(PathBuf);
    impl Drop for CgGuard {
        fn drop(&mut self) {
            let _ = cgroups::kill_subtree(&self.0);
            cgroups::settle(&self.0, Duration::from_secs(5));
            let _ = cgroups::remove_subtree(&self.0);
        }
    }

    fn mkroot(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        for top in ["bin", "sbin", "lib", "lib64"] {
            if let Ok(to) = std::fs::read_link(Path::new("/").join(top)) {
                let _ = std::os::unix::fs::symlink(to, dir.join(top));
            }
        }
    }

    pub fn run(test: &str) {
        let probe = fastenv::grant::probe();
        assert!(
            probe.is_ok(),
            "FASTENV_HOST_GRANT=1, yet the probe refuses: {}",
            probe.unwrap_err()
        );
        let have = features();
        if !have.iter().any(|f| f == "nest-scope") {
            fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: the fastenv-ns at {GRANT_PATH} lists `{}` and not `nest-scope`: reinstall", have.join(" ")));
            return;
        }
        let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap();
        let Some(delegated) =
            fastenv::run_cgroup::delegation_root(&cgroup, Path::new("/sys/fs/cgroup"))
        else {
            fastenv::conformance::record_skip(
                env!("CARGO_CRATE_NAME"),
                &format!("{test}: this process is not under a delegated user@UID.service cgroup"),
            );
            return;
        };
        let need = fastenv::run_cgroup::Limits {
            memory: Some(1),
            pids: Some(1),
            ..Default::default()
        };
        if let Err(e) = fastenv::run_cgroup::check_controllers(&delegated, &need) {
            fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: {e}"));
            return;
        }
        for top in ["bin", "sbin", "lib", "lib64"] {
            let p = Path::new("/").join(top);
            if p.exists() && !p.is_symlink() {
                fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: /{top} is a directory here; this rig builds each root from a merged /usr"));
                return;
            }
        }
        let cg = cgroups::create_scope(
            &delegated,
            &format!("fastenv-wn-{}", std::process::id()),
            &Bounds {
                memory_bytes: 1 << 30,
                pids: 1024,
            },
        )
        .unwrap();
        let _guard = CgGuard(cg.aggregate.clone());
        let tmp = tempfile::Builder::new()
            .prefix("fe-wirenest-grant-")
            .tempdir_in(scratch_base())
            .unwrap();
        let t = std::fs::canonicalize(tmp.path()).unwrap();
        for dir in ["work", "scopes", "roots"] {
            std::fs::create_dir_all(t.join(dir)).unwrap();
        }
        let rt = Arc::new(
            NestRuntime::open(
                &t.join("journal"),
                Box::new(fastenv::ns::nest::runtime::KernelCgroups),
                Box::new(CgroupSubtree {
                    settle: Duration::from_secs(180),
                }),
                NestLimits {
                    max_depth: 3,
                    max_live_scopes: 16,
                },
                EPOCH,
            )
            .unwrap(),
        );
        // The root: a real scope that sleeps. The runtime launches it through the installed launcher.
        let root_dir = t.join("roots/l1");
        mkroot(&root_dir);
        let ro = |s: &Path| Bind {
            source: s.into(),
            target: s.into(),
            read_only: true,
        };
        let spec = RunSpec {
            root: root_dir,
            overlay: None,
            binds: vec![
                ro(Path::new("/usr")),
                Bind {
                    source: t.join("work"),
                    target: "/work".into(),
                    read_only: false,
                },
                Bind {
                    source: t.join("scopes"),
                    target: "/scopes".into(),
                    read_only: false,
                },
            ],
            cgroup: None,
            cwd: "/work".into(),
            command: vec!["/usr/bin/sleep".into(), "600".into()],
            map_user: None,
            barrier: true,
            relay: None,
            pinned_root: false,
        };
        let policy = Policy {
            incarnation: uuid(1),
            version: 1,
            depth: 1,
            max_depth: 3,
            bounds: Bounds {
                memory_bytes: 128 << 20,
                pids: 64,
            },
            grants: vec![
                pgrant("work", Path::new("/work"), Access::ReadWrite, true),
                pgrant("usr", Path::new("/usr"), Access::ReadOnly, true),
                pgrant("scopes", Path::new("/scopes"), Access::ReadWrite, true),
            ],
        };
        rt.launch_root("l1", Path::new(GRANT_PATH), &cg.aggregate, &spec, policy)
            .expect("the root starts");
        let narrow = have.iter().any(|f| f == "nest-narrow");
        let service = Arc::new(NestService::new(rt.clone(), EPOCH, narrow));
        service.register_root("l1", "l1", PRINCIPAL);

        let host = fixture::Host::new(&t.join("host")).unwrap();
        let job = t.join("job");
        std::fs::create_dir_all(&job).unwrap();
        let mut cfg = wire_server::Config::new(
            t.join("state"),
            &host_boot_id().unwrap(),
            host.cgroup_root().to_path_buf(),
            &host.reported_root(),
        );
        cfg.nest = Some(service);
        let server = wire_server::Server::open(
            cfg,
            Arc::new(PlainHold {
                dir: job,
                defeat: None,
            }),
            Box::new(host.probe()),
        )
        .unwrap();
        let pid = std::process::id();
        let seen = fastenv::recovery::observe_proc(Path::new("/proc"), pid)
            .unwrap()
            .unwrap();
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        assert_ne!(uid, 0, "the grant tier never runs as host root");
        server
            .authority()
            .enroll(Enrollment::controller(
                PRINCIPAL,
                &Peer {
                    uid,
                    pid,
                    start_time: seen.start_time,
                    cgroup: seen.cgroup,
                },
                &host_boot_id().unwrap(),
            ))
            .unwrap();
        let services: BTreeSet<String> = ["l1", "l2", "l3", "bad", "deep"]
            .iter()
            .map(|s| label(s))
            .collect();
        let issued = server
            .authority()
            .issue_root(
                PRINCIPAL,
                "job-wire-nesting-grant",
                Grant {
                    ops: ops_granted(),
                    deployments: [DEPLOYMENT.to_owned()].into(),
                    services,
                    replica_families: Default::default(),
                    images: BTreeSet::new(),
                    endpoints: BTreeSet::new(),
                    mounts: BTreeSet::new(),
                    tiers: BTreeSet::new(),
                    profiles: BTreeSet::new(),
                    ceilings: Default::default(),
                    mutation_budget: None,
                },
                None,
                None,
            )
            .unwrap();
        let sock = t.join("s");
        let listener = fastenv::service::bind(&sock).unwrap();
        let serving = Arc::clone(&server);
        std::thread::spawn(move || {
            let _ = serving.serve(listener);
        });
        let mut c = Client::connect(&sock, issued.token.expose());
        let ops = c.operations();
        assert_eq!(
            ops.iter().any(|o| o == "nest_narrow"),
            narrow,
            "the report lists nest_narrow only when the launcher lists nest-narrow: {ops:?}"
        );

        let kid =
            |name: &str, host_dir: PathBuf, nest_depth: u32, memory: u64, parent: u64| -> Value {
                mkroot(&host_dir);
                let root = format!("/scopes/{name}");
                ctl_approval(
                    &uuid(parent),
                    1,
                    &uuid(match name {
                        "l2" => 2,
                        "l3" => 3,
                        "bad" => 4,
                        _ => 5,
                    }),
                    Path::new(&root),
                    vec![
                        wire_bind(
                            "usr",
                            Path::new("/usr"),
                            Path::new("/usr"),
                            "read_only",
                            true,
                        ),
                        wire_bind(
                            "work",
                            Path::new("/work"),
                            Path::new("/work"),
                            "read_write",
                            true,
                        ),
                    ],
                    memory,
                    32,
                    nest_depth,
                )
            };
        let sleeper = json!(["/usr/bin/sleep", "600"]);

        // l2 may delegate once. Its root directory is made by the test in the shared scopes dir.
        let l2 = kid("l2", t.join("scopes/l2"), 1, 64 << 20, 1);
        let r = c.mutation(
            "l2",
            json!({"op": "nest_prepare", "scope": "l2", "parent": "l1", "approval": l2,
                   "command": sleeper, "cwd": "/work"}),
        );
        r.expect("l2 prepares through the installed launcher");
        c.simple("nest_activate", "l2").expect("l2 activates");
        let until = std::time::Instant::now() + Duration::from_secs(60);
        while c.query("nest_ready", "l2").unwrap()["ready"] != true {
            assert!(std::time::Instant::now() < until, "l2 never became ready");
            std::thread::sleep(Duration::from_millis(100));
        }
        let inv = c.query("nest_inventory", "l2").unwrap();
        assert!(
            !inv["immediate"].as_array().unwrap().is_empty(),
            "the kernel lists l2's own processes: {inv}"
        );

        // A wider child is refused by the real server and the real spawner, and nothing starts.
        let mut wide = kid("bad", t.join("scopes/bad"), 0, 64 << 20, 1);
        wide["request"]["bounds"]["memory_bytes"] = json!(1u64 << 40);
        let r = c.prepare("bad", "l1", wide);
        assert_eq!(code(&r), "widens", "{r:?}");
        // l2 had depth for one more level and no more: a child asking two is refused.
        let deep = kid("deep", t.join("scopes/deep"), 2, 32 << 20, 2);
        let r = c.prepare("deep", "l2", deep);
        assert_eq!(code(&r), "depth-exceeded", "{r:?}");

        // Not run here: in-place narrowing needs `nest-narrow`.
        if narrow {
            let n = c.mutation(
                "l1",
                json!({"op": "nest_narrow", "scope": "l1", "policy": {
                    "incarnation": uuid(1), "version": 2, "depth": 1, "max_depth": 3,
                    "bounds": {"memory_bytes": 64u64 << 20, "pids": 32},
                    "grants": [
                        {"name": "work", "path": "/work", "access": "read_write", "delegable": true},
                        {"name": "usr", "path": "/usr", "access": "read_only", "delegable": true},
                        {"name": "scopes", "path": "/scopes", "access": "read_write", "delegable": true},
                    ]}}),
            );
            eprintln!("nest_narrow on the real root: {n:?}");
        } else {
            fastenv::conformance::record_skip(
                env!("CARGO_CRATE_NAME"),
                &format!(
                    "{test}: nest_narrow: the launcher lists `{}` and not `nest-narrow`: reinstall",
                    have.join(" ")
                ),
            );
        }

        // Stop is success only when the kernel's recursive view shows the subtree empty.
        c.simple("nest_stop", "l2")
            .expect("l2 stops, observed empty");
        assert_eq!(rt.tree().state(&label("l2")), Some(State::Closed));
        assert!(matches!(
            rt.observe_subtree(&label("l2")),
            Ok(SubtreeState::RecursivelyEmpty)
        ));
        let report = rt.cancel("l1").unwrap();
        assert!(report.complete(), "{report:?}");
        eprintln!("ran: {test}; launcher features: {}", have.join(" "));
    }
}
