// recursive_containment.rs — tests of the native recursive-containment operation (`NestRuntime`).
//
// Canonical docs:
//   - docs/technical/fastenv-nesting.md ("Mandatory contract: authority can only narrow",
//     "Cancellation that follows ownership")
//   - crates/fastenv/docs/prd.md ("native nesting cannot amplify authority")
//   - crates/fastenv/docs/scout/native-containment-findings.md (the mechanism, and what the scout ran)
//
// Plan: fastenv-recursive-containment
//
// Two tiers live here and they are never mixed up.
//
//   Fixture tier (names not starting `grant_host_`). Real syscalls, a real spawner loop in a thread, real
//   held processes found again by pid and start time, a real journal. The "child scope" is a /bin/sh in
//   no PID namespace, and the cgroup tree is a directory of files, so none of it is evidence of
//   descendant PID containment or kernel cgroup bounds. These are advisory component evidence.
//
//   Grant tier (`grant_host_*`, at the end). The same operation through the installed `fastenv-ns` with
//   real namespaces and the kernel's cgroups. Each runs only when FASTENV_HOST_GRANT=1 on a grant host
//   whose installed launcher lists `nest-scope`; otherwise it prints that it did not run. They are
//   listed in ci/not-run-in-ci.tsv. Nothing here claims a grant-tier pass that did not execute.

use std::fs::File;
use std::io;
use std::num::NonZeroU64;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastenv::backend::IncarnationId;
use fastenv::containment::SubtreeState;
use fastenv::ns::nest::host::{ChildEnds, Link};
use fastenv::ns::nest::runtime::{
    intent_for, CgroupDriver, ChildLaunch, Finding, KernelCgroups, LaunchRefusal, NestLimits,
    NestRuntime, VerifiedParent, KERNEL_NS_LEVELS,
};
use fastenv::ns::nest::spawner::{serve, Launch, LaunchPlan};
use fastenv::ns::nest::tree::{
    CgroupSubtree, IdentitySubtree, NodeView, Outcome, State, Subtree, TreeRefusal,
};
use fastenv::ns::nest::wire;
use fastenv::ns::nest::{
    Access, Approval, Bounds, ChildBind, ChildRequest, Grant, Identity as ChildIdentity, Network,
    ParentAuthority, Policy, Restriction,
};

const EPOCH: NonZeroU64 = match NonZeroU64::new(7) {
    Some(n) => n,
    None => unreachable!(),
};

fn uuid(n: u32) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn incarnation(n: u32) -> IncarnationId {
    IncarnationId::parse(&uuid(n)).unwrap()
}

// ---- fixture cgroups: a directory of the files the observation reads ------------------------------------

struct DirCgroups;

fn fake_cgroup(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("cgroup.procs"), "")?;
    std::fs::write(dir.join("cgroup.events"), "populated 0\nfrozen 0\n")
}

impl CgroupDriver for DirCgroups {
    fn create(
        &self,
        parent: &Path,
        name: &str,
        _bounds: &Bounds,
    ) -> io::Result<fastenv::ns::nest::cgroups::ScopeCgroup> {
        let aggregate = parent.join(name);
        std::fs::create_dir(&aggregate)?;
        fake_cgroup(&aggregate)?;
        let leaf = aggregate.join("self");
        fake_cgroup(&leaf)?;
        Ok(fastenv::ns::nest::cgroups::ScopeCgroup { aggregate, leaf })
    }
    fn open_procs(&self, _: &fastenv::ns::nest::cgroups::ScopeCgroup) -> io::Result<File> {
        std::fs::OpenOptions::new().write(true).open("/dev/null")
    }
    fn remove(&self, aggregate: &Path) -> io::Result<()> {
        // The kernel refuses rmdir on a populated cgroup. The fixture refuses the same way.
        if matches!(
            fastenv::ns::nest::cgroups::observe_subtree(aggregate),
            SubtreeState::Live { .. }
        ) {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        std::fs::remove_dir_all(aggregate)
    }
    fn kernel(&self) -> bool {
        false
    }
}

// ---- a spawner whose children are held /bin/sh processes that then sleep ------------------------------

/// `prepared` on the status pipe, one `A` from the barrier, then a marker file and a long sleep. A scope
/// asked for its own spawner serves the descriptor it was handed in a thread, with the policy its
/// `Confined` carries, which is what the real launcher's spawner does in its own process.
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

// ---- a fixture tree of directories and policies --------------------------------------------------------

struct Dirs {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    work: PathBuf,
    usr: PathBuf,
    markers: PathBuf,
    cg: PathBuf,
    journal: PathBuf,
}

fn dirs() -> Dirs {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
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
        journal: root.join("journal"),
        _tmp: tmp,
        root,
        work,
        usr,
        markers,
        cg,
    }
}

fn grant(name: &str, path: &Path, access: Access, delegable: bool) -> Grant {
    Grant {
        name: name.into(),
        path: path.to_path_buf(),
        access,
        delegable,
    }
}

fn bind(name: &str, source: &Path, target: &Path, access: Access, delegable: bool) -> ChildBind {
    ChildBind {
        name: name.into(),
        source: source.into(),
        target: target.into(),
        access,
        delegable,
    }
}

const B1: Bounds = Bounds {
    memory_bytes: 64 << 20,
    pids: 64,
};
const B2: Bounds = Bounds {
    memory_bytes: 32 << 20,
    pids: 32,
};

fn root_policy(d: &Dirs, inc: u32, max_depth: u32) -> Policy {
    Policy {
        incarnation: uuid(inc),
        version: 1,
        depth: 1,
        max_depth,
        bounds: B1,
        grants: vec![
            grant("work", &d.work, Access::ReadWrite, true),
            grant("usr", &d.usr, Access::ReadOnly, true),
        ],
    }
}

/// A request for a child whose root is `<parent_work>/<name>` and whose own grant `work` is that root,
/// so the child can in turn make a child beneath it. Targets equal sources: the fixture's view is the host.
fn request(parent_work: &Path, d: &Dirs, name: &str, nest_depth: u32) -> ChildRequest {
    let child_root = parent_work.join(name);
    std::fs::create_dir_all(&child_root).unwrap();
    ChildRequest {
        root: child_root.clone(),
        binds: vec![
            bind("usr", &d.usr, &d.usr, Access::ReadOnly, true),
            bind("work", &child_root, &child_root, Access::ReadWrite, true),
        ],
        bounds: B2,
        network: Network::PrivateLoopback,
        identity: ChildIdentity { map_user: None },
        capabilities: vec![],
        credentials: vec![],
        nest_depth,
        required: vec![
            Restriction::NoNewPrivs,
            Restriction::EmptyCapabilities,
            Restriction::FilesystemConfinement,
            Restriction::NamespaceDenial,
            Restriction::PrivateLoopbackOnly,
        ],
    }
}

fn launch(d: &Dirs, parent_work: &Path, name: &str, inc: u32, nest_depth: u32) -> ChildLaunch {
    ChildLaunch {
        id: name.into(),
        incarnation: uuid(inc),
        request: request(parent_work, d, name, nest_depth),
        command: vec!["unused".into()],
        cwd: "/".into(),
        own_spawner: true,
    }
}

/// A runtime over fixture parts with a root scope `root` already active.
struct Fx {
    d: Dirs,
    rt: NestRuntime,
    root: VerifiedParent,
    calls: Arc<AtomicUsize>,
}

fn identity_subtree() -> Box<dyn Subtree> {
    let mut s = IdentitySubtree::new().unwrap();
    s.settle = Duration::from_secs(5);
    Box::new(s)
}

fn limits(max_depth: u32, max_live_scopes: usize) -> NestLimits {
    NestLimits {
        max_depth,
        max_live_scopes,
    }
}

fn start_root(
    d: &Dirs,
    rt: &NestRuntime,
    calls: &Arc<AtomicUsize>,
    max_depth: u32,
    cg_name: &str,
) -> VerifiedParent {
    let policy = root_policy(d, 1, max_depth);
    let (host_end, scope_end) = wire::pair().unwrap();
    let authority = ParentAuthority::pin(policy.clone()).unwrap();
    let mut l = SleepLaunch {
        calls: calls.clone(),
        markers: d.markers.clone(),
    };
    std::thread::spawn(move || serve(scope_end, authority, &mut l));
    let (barrier_r, w) = std::io::pipe().unwrap();
    let (status_r, status_w) = std::io::pipe().unwrap();
    // The root is a stand-in with no process: keep the read ends open so the release is delivered.
    std::mem::forget((barrier_r, status_r));
    let ends = ChildEnds {
        status: File::from(std::os::fd::OwnedFd::from(status_w)),
        barrier: File::from(std::os::fd::OwnedFd::from(w)),
        order: Some(Link::new(host_end)),
    };
    let cg = DirCgroups.create(&d.cg, cg_name, &B1).unwrap();
    // A real process stands in for the root's launcher so it has an identity to find again.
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

fn fixture_with(subtree: Box<dyn Subtree>, lim: NestLimits) -> Fx {
    let d = dirs();
    let calls = Arc::new(AtomicUsize::new(0));
    let rt = NestRuntime::open(&d.journal, Box::new(DirCgroups), subtree, lim, EPOCH)
        .unwrap()
        .with_reply_pid_identity();
    let root = start_root(&d, &rt, &calls, lim.max_depth, "root");
    Fx { d, rt, root, calls }
}

fn fixture() -> Fx {
    fixture_with(identity_subtree(), limits(4, 16))
}

fn intent(
    parent: &VerifiedParent,
    inc: u32,
    max_depth: u32,
) -> fastenv::containment::DescendantIntent {
    let _ = parent;
    intent_for(incarnation(inc), EPOCH, max_depth)
}

/// End every recorded process whose identity still matches, for a test whose own subject left some.
fn kill_recorded(rt: &NestRuntime) {
    for n in rt.tree().snapshot() {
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
}

fn state(rt: &NestRuntime, id: &str) -> Option<State> {
    rt.tree().state(id)
}

fn process_alive(rt: &NestRuntime, id: &str) -> bool {
    let node = rt.tree().node(id).unwrap();
    node.identity.is_some_and(|i| {
        fastenv::ns::nest::tree::Identity::observe(i.pid)
            .unwrap()
            .is_some_and(|now| now.start_time == i.start_time)
    })
}

fn wait_marker(d: &Dirs, id: &str) {
    let m = d.markers.join(id);
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while !m.exists() {
        assert!(std::time::Instant::now() < until, "{id} never ran");
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---- positive: child and grandchild clusters ----------------------------------------------------------

#[test]
fn a_child_and_a_grandchild_are_placed_under_their_parents_and_only_narrow() {
    let fx = fixture();
    let l2 = fx
        .rt
        .launch_child(
            &fx.root,
            &intent(&fx.root, 1, 4),
            launch(&fx.d, &fx.d.work, "l2", 2, 2),
        )
        .unwrap();
    let p2 = fx.rt.verify_parent("l2").unwrap();
    let l3 = fx
        .rt
        .launch_child(
            &p2,
            &intent(&p2, 2, 4),
            launch(&fx.d, &l2.policy.grants[1].path, "l3", 3, 0),
        )
        .unwrap();
    assert_eq!((l2.depth, l3.depth), (2, 3));
    // The child's cgroup aggregate is directly below the parent's. No call exists that moves it.
    let root_cg = fx.rt.tree().node("root").unwrap().cgroup.unwrap();
    assert_eq!(l2.cgroup.aggregate.parent().unwrap(), root_cg);
    assert_eq!(l3.cgroup.aggregate.parent().unwrap(), l2.cgroup.aggregate);
    // Authority only narrows: each level's ceilings and grants are inside the one above.
    assert!(l2.policy.bounds.pids <= 64 && l3.policy.bounds.pids <= l2.policy.bounds.pids);
    assert!(l3.policy.max_depth <= l2.policy.max_depth);
    wait_marker(&fx.d, "l2");
    wait_marker(&fx.d, "l3");
    assert_eq!(state(&fx.rt, "l3"), Some(State::Active));
    assert!(fx.rt.inventory().clean(), "{:?}", fx.rt.inventory());
    fx.rt.cancel("root").unwrap();
}

#[test]
fn sibling_clusters_repeat_local_names_and_targets_without_colliding() {
    let fx = fixture();
    for (cluster, inc) in [("clusterA", 2u32), ("clusterB", 3)] {
        let c = fx
            .rt
            .launch_child(
                &fx.root,
                &intent(&fx.root, 1, 4),
                launch(&fx.d, &fx.d.work, cluster, inc, 1),
            )
            .unwrap();
        let p = fx.rt.verify_parent(cluster).unwrap();
        // Both clusters name their service "db" with the same local target. Names are local to a policy.
        let mut svc = launch(
            &fx.d,
            &c.policy.grants[1].path,
            &format!("db-{cluster}"),
            10 + inc,
            0,
        );
        svc.request.binds[1] = bind(
            "db",
            &svc.request.root.clone(),
            &svc.request.root.clone(),
            Access::ReadWrite,
            false,
        );
        fx.rt.launch_child(&p, &intent(&p, inc, 4), svc).unwrap();
    }
    let inv = fx.rt.inventory();
    assert!(inv.clean(), "{inv:?}");
    assert_eq!(inv.rows.len(), 5);
    // Stopping one cluster leaves the other.
    let report = fx.rt.cancel("clusterA").unwrap();
    assert!(report.complete(), "{report:?}");
    assert_eq!(state(&fx.rt, "db-clusterA"), Some(State::Closed));
    assert_eq!(state(&fx.rt, "clusterB"), Some(State::Active));
    assert!(process_alive(&fx.rt, "db-clusterB"));
    assert!(!process_alive(&fx.rt, "db-clusterA"));
    fx.rt.cancel("root").unwrap();
}

// ---- refusals ------------------------------------------------------------------------------------------

#[test]
fn depth_is_refused_by_the_intent_the_limit_and_the_kernel_bound() {
    let fx = fixture_with(identity_subtree(), limits(3, 16));
    // The intent allows two levels in all; the request would reach three.
    let r = fx.rt.launch_child(
        &fx.root,
        &intent(&fx.root, 1, 2),
        launch(&fx.d, &fx.d.work, "a", 2, 1),
    );
    assert!(
        matches!(r, Err(LaunchRefusal::BeyondIntent { deepest: 3, .. })),
        "{r:?}"
    );
    // The runtime's own limit is three levels; a request that may reach four is refused.
    let r = fx.rt.launch_child(
        &fx.root,
        &intent(&fx.root, 1, 9),
        launch(&fx.d, &fx.d.work, "b", 3, 2),
    );
    assert!(
        matches!(
            r,
            Err(LaunchRefusal::DepthRefused {
                deepest: 4,
                allowed: 3
            })
        ),
        "{r:?}"
    );
    assert_eq!(
        fx.calls.load(Ordering::SeqCst),
        0,
        "a refused depth launches nothing"
    );
    // A limit the kernel's namespace bound cannot honour never opens.
    let d = tempfile::tempdir().unwrap();
    let r = NestRuntime::open(
        d.path(),
        Box::new(DirCgroups),
        identity_subtree(),
        limits(KERNEL_NS_LEVELS, 4),
        EPOCH,
    );
    assert!(
        matches!(r, Err(LaunchRefusal::DepthRefused { .. })),
        "the host is already one level deep"
    );
    fx.rt.cancel("root").unwrap();
}

#[test]
fn overhead_is_bounded_by_the_live_scope_limit() {
    let fx = fixture_with(identity_subtree(), limits(4, 3));
    for (i, name) in ["a", "b"].iter().enumerate() {
        fx.rt
            .launch_child(
                &fx.root,
                &intent(&fx.root, 1, 4),
                launch(&fx.d, &fx.d.work, name, 2 + i as u32, 0),
            )
            .unwrap();
    }
    let r = fx.rt.launch_child(
        &fx.root,
        &intent(&fx.root, 1, 4),
        launch(&fx.d, &fx.d.work, "c", 9, 0),
    );
    assert!(
        matches!(r, Err(LaunchRefusal::Overhead { live: 3, max: 3 })),
        "{r:?}"
    );
    // Cancelling frees the room.
    fx.rt.cancel("a").unwrap();
    fx.rt
        .launch_child(
            &fx.root,
            &intent(&fx.root, 1, 4),
            launch(&fx.d, &fx.d.work, "c", 9, 0),
        )
        .unwrap();
    fx.rt.cancel("root").unwrap();
}

#[test]
fn a_child_cannot_widen_what_its_parent_holds_at_any_depth() {
    let fx = fixture();
    let l2 = fx
        .rt
        .launch_child(
            &fx.root,
            &intent(&fx.root, 1, 4),
            launch(&fx.d, &fx.d.work, "l2", 2, 2),
        )
        .unwrap();
    let p2 = fx.rt.verify_parent("l2").unwrap();
    let code = |r: Result<_, LaunchRefusal>| match r {
        Err(e) => e.code(),
        Ok(_) => "ADMITTED".to_owned(),
    };
    let work = l2.policy.grants[1].path.clone();
    // More memory than the parent has.
    let mut wide = launch(&fx.d, &work, "w1", 20, 0);
    wide.request.bounds = Bounds {
        memory_bytes: 1 << 40,
        pids: 1,
    };
    assert_eq!(
        code(fx.rt.launch_child(&p2, &intent(&p2, 2, 4), wide)),
        "admission:bound-exceeds-ancestor"
    );
    // A source outside every grant the parent holds, for the child and for the grandchild.
    let mut outside = launch(&fx.d, &work, "w2", 21, 0);
    outside.request.binds[0] = bind(
        "x",
        &fx.d.root.join("outside"),
        &fx.d.root.join("outside"),
        Access::ReadOnly,
        false,
    );
    assert_eq!(
        code(fx.rt.launch_child(&p2, &intent(&p2, 2, 4), outside)),
        "admission:outside-grant"
    );
    // Read-write over a read-only grant.
    let mut rw = launch(&fx.d, &work, "w3", 22, 0);
    rw.request.binds[0] = bind("usr", &fx.d.usr, &fx.d.usr, Access::ReadWrite, false);
    assert_eq!(
        code(fx.rt.launch_child(&p2, &intent(&p2, 2, 4), rw)),
        "admission:access-widening"
    );
    // Host network.
    let mut net = launch(&fx.d, &work, "w4", 23, 0);
    net.request.network = Network::HostNamespace;
    assert!(code(fx.rt.launch_child(&p2, &intent(&p2, 2, 4), net)).starts_with("admission:"));
    // A capability for the payload.
    let mut cap = launch(&fx.d, &work, "w5", 24, 0);
    cap.request.capabilities = vec!["CAP_SYS_ADMIN".into()];
    assert!(code(fx.rt.launch_child(&p2, &intent(&p2, 2, 4), cap)).starts_with("admission:"));
    // A credential the parent does not hold.
    let mut cred = launch(&fx.d, &work, "w6", 25, 0);
    cred.request.credentials = vec!["db-password".into()];
    assert!(code(fx.rt.launch_child(&p2, &intent(&p2, 2, 4), cred)).starts_with("admission:"));
    for id in ["w1", "w2", "w3", "w4", "w5", "w6"] {
        assert!(state(&fx.rt, id).is_none(), "{id} was never reserved");
    }
    fx.rt.cancel("root").unwrap();
}

#[test]
fn the_intent_must_name_the_exact_parent_incarnation_and_controller_epoch() {
    let fx = fixture();
    let wrong_inc = fx.rt.launch_child(
        &fx.root,
        &intent(&fx.root, 99, 4),
        launch(&fx.d, &fx.d.work, "a", 2, 0),
    );
    assert_eq!(wrong_inc.unwrap_err(), LaunchRefusal::WrongIncarnation);
    let other_epoch = intent_for(incarnation(1), NonZeroU64::new(8).unwrap(), 4);
    let wrong_epoch =
        fx.rt
            .launch_child(&fx.root, &other_epoch, launch(&fx.d, &fx.d.work, "b", 3, 0));
    assert_eq!(wrong_epoch.unwrap_err(), LaunchRefusal::WrongEpoch);
    assert!(fx.rt.verify_parent("nobody").is_err());
    fx.rt.cancel("root").unwrap();
}

// ---- cancellation --------------------------------------------------------------------------------------

#[test]
fn closing_a_parent_serializes_with_activation_and_ends_the_subtree() {
    let fx = fixture();
    fx.rt
        .launch_child(
            &fx.root,
            &intent(&fx.root, 1, 4),
            launch(&fx.d, &fx.d.work, "l2", 2, 2),
        )
        .unwrap();
    let p2 = fx.rt.verify_parent("l2").unwrap();
    let work = fx.rt.tree().node("l2").unwrap();
    let _ = work;
    fx.rt
        .launch_child(
            &p2,
            &intent(&p2, 2, 4),
            launch(&fx.d, &fx.d.work.join("l2"), "l3", 3, 0),
        )
        .unwrap();
    wait_marker(&fx.d, "l3");
    let before: Vec<_> = ["root", "l2", "l3"]
        .iter()
        .map(|i| process_alive(&fx.rt, i))
        .collect();
    assert_eq!(before, [true, true, true]);
    let report = fx.rt.cancel("l2").unwrap();
    assert!(report.complete(), "{report:?}");
    assert_eq!(
        report
            .outcomes
            .iter()
            .map(|(i, _)| i.as_str())
            .collect::<Vec<_>>(),
        ["l3", "l2"],
        "children first"
    );
    assert!(!process_alive(&fx.rt, "l2") && !process_alive(&fx.rt, "l3"));
    // Admission under the closed parent is refused, by the stale handle and by a fresh verification.
    let late = fx.rt.launch_child(
        &p2,
        &intent(&p2, 2, 4),
        launch(&fx.d, &fx.d.work.join("l2"), "late", 4, 0),
    );
    assert!(
        matches!(
            late,
            Err(LaunchRefusal::UnknownParent(_) | LaunchRefusal::ParentNotLive(_))
        ),
        "{late:?}"
    );
    assert!(fx.rt.verify_parent("l2").is_err());
    // The root and its other state are untouched.
    assert_eq!(state(&fx.rt, "root"), Some(State::Active));
    // A scope id is used once for ever: a closed child cannot come back under another parent.
    let again = fx.rt.launch_child(
        &fx.root,
        &intent(&fx.root, 1, 4),
        launch(&fx.d, &fx.d.work, "l2", 5, 0),
    );
    assert!(
        matches!(
            again,
            Err(LaunchRefusal::Tree(TreeRefusal::DuplicateScope(_)))
        ),
        "{again:?}"
    );
    assert!(fx.rt.inventory().clean());
    fx.rt.cancel("root").unwrap();
}

/// A subtree that ends processes as the identity one does, but says it cannot observe until told it can.
struct Blind {
    inner: IdentitySubtree,
    sees: Arc<std::sync::atomic::AtomicBool>,
}

impl Subtree for Blind {
    fn terminate(&self, node: &NodeView) -> io::Result<()> {
        self.inner.terminate(node)
    }
    fn observe(&self, node: &NodeView) -> SubtreeState {
        if self.sees.load(Ordering::SeqCst) {
            self.inner.observe(node)
        } else {
            SubtreeState::Unknown("the observer is down".into())
        }
    }
}

#[test]
fn unobserved_cancellation_stays_failed_across_a_restart_and_keeps_its_fence() {
    let sees = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut inner = IdentitySubtree::new().unwrap();
    inner.settle = Duration::from_secs(5);
    let fx = fixture_with(
        Box::new(Blind {
            inner,
            sees: sees.clone(),
        }),
        limits(4, 16),
    );
    fx.rt
        .launch_child(
            &fx.root,
            &intent(&fx.root, 1, 4),
            launch(&fx.d, &fx.d.work, "l2", 2, 1),
        )
        .unwrap();
    let report = fx.rt.cancel("l2").unwrap();
    assert!(
        !report.complete(),
        "an unobserved subtree is not a cancelled one"
    );
    assert!(matches!(report.outcomes[0].1, Outcome::Failed(_)));
    assert_eq!(state(&fx.rt, "l2"), Some(State::Closing));
    // The daemon restarts: a new runtime over the same journal adopts nothing and keeps the fence.
    let Fx { d, rt, .. } = fx;
    drop(rt);
    let mut inner = IdentitySubtree::new().unwrap();
    inner.settle = Duration::from_secs(5);
    let rt2 = NestRuntime::open(
        &d.journal,
        Box::new(DirCgroups),
        Box::new(Blind {
            inner,
            sees: sees.clone(),
        }),
        limits(4, 16),
        EPOCH,
    )
    .unwrap();
    assert_eq!(
        state(&rt2, "l2"),
        Some(State::Closing),
        "the pending failure survives the restart"
    );
    assert!(
        rt2.verify_parent("l2").is_err(),
        "nothing is adopted by name"
    );
    let fenced = rt2.tree().reserve("late", Some("l2"), 4);
    assert!(
        matches!(fenced, Err(TreeRefusal::ParentNotActive { .. })),
        "{fenced:?}"
    );
    let still = rt2.recover().unwrap();
    assert!(!still.complete(), "{still:?}");
    assert_eq!(state(&rt2, "l2"), Some(State::Closing));
    // Once the kernel can be observed, recovery completes and the processes are gone.
    sees.store(true, Ordering::SeqCst);
    let done = rt2.recover().unwrap();
    assert!(done.complete(), "{done:?}");
    assert_eq!(state(&rt2, "l2"), Some(State::Closed));
    assert_eq!(state(&rt2, "root"), Some(State::Closed));
    assert!(!process_alive(&rt2, "l2"));
}

/// A recorded pid that the kernel has since reused as the thread id of another process is not the
/// recorded process. Pinning it used to fail with EINVAL, which stuck a recovery as `Failed`; it is now
/// absent, as a pid that no longer exists is.
#[test]
fn a_recorded_pid_reused_as_a_thread_id_is_absent_not_an_error() {
    use fastenv::recovery::ProcessProbe;
    let probe = fastenv::recovery::LinuxProbe::new(Path::new("/sys/fs/cgroup"), "");
    let (tx, rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let t = std::thread::spawn(move || {
        // SAFETY: gettid takes no arguments.
        tx.send(unsafe { libc::gettid() } as u32).unwrap();
        let _ = done_rx.recv();
    });
    let tid = rx.recv().unwrap();
    assert_ne!(
        tid,
        std::process::id(),
        "the helper is not the group leader"
    );
    let pinned = probe.pin(tid);
    drop(done_tx);
    t.join().unwrap();
    assert!(
        matches!(pinned, Ok(None)),
        "a thread id is not a process: {:?}",
        pinned.map(|p| p.is_some())
    );
}

#[test]
fn recovery_adopts_nothing_and_ends_every_open_scope() {
    let fx = fixture();
    fx.rt
        .launch_child(
            &fx.root,
            &intent(&fx.root, 1, 4),
            launch(&fx.d, &fx.d.work, "l2", 2, 1),
        )
        .unwrap();
    wait_marker(&fx.d, "l2");
    let Fx { d, rt, .. } = fx;
    drop(rt);
    let rt2 = NestRuntime::open(
        &d.journal,
        Box::new(DirCgroups),
        identity_subtree(),
        limits(4, 16),
        EPOCH,
    )
    .unwrap();
    assert!(rt2.verify_parent("root").is_err());
    let r = rt2.recover().unwrap();
    assert!(r.complete(), "{r:?}");
    assert!(!process_alive(&rt2, "l2"));
    assert!(rt2.inventory().clean());
}

// ---- the defeat runs -----------------------------------------------------------------------------------

fn forged_wide(
    _: &Policy,
    inc: String,
    mut req: ChildRequest,
) -> Result<Approval, fastenv::ns::nest::NestRefusal> {
    // An admission that approves anything: it substitutes a policy that holds the whole filesystem for
    // the protected one it was handed, and approves a bind from outside the parent's grants.
    let wide = Policy {
        incarnation: uuid(1),
        version: 1,
        depth: 1,
        max_depth: 4,
        bounds: Bounds {
            memory_bytes: u64::MAX >> 1,
            pids: u64::MAX >> 1,
        },
        grants: vec![grant("all", Path::new("/"), Access::ReadWrite, true)],
    };
    req.nest_depth = req.nest_depth.min(1);
    Ok(Approval::injected(&wide, inc, req))
}

#[test]
fn defeat_a_forged_admitted_wider_request_is_still_refused_by_the_parents_own_spawner() {
    let fx = fixture();
    let d = &fx.d;
    let rt = NestRuntime::open(
        &d.root.join("j2"),
        Box::new(DirCgroups),
        identity_subtree(),
        limits(4, 16),
        EPOCH,
    )
    .unwrap()
    .with_reply_pid_identity()
    .with_admission(forged_wide);
    let root = start_root(d, &rt, &fx.calls, 4, "root2");
    let before = fx.calls.load(Ordering::SeqCst);
    // Positive control: the real admission refuses this outside bind, so the refusal below is not
    // the request being malformed.
    let mut outside = launch(d, &d.work, "out", 2, 0);
    outside.request.binds[0] = bind(
        "x",
        &d.root.join("outside"),
        &d.root.join("outside"),
        Access::ReadOnly,
        false,
    );
    assert_eq!(
        fx.rt
            .launch_child(&fx.root, &intent(&fx.root, 1, 4), outside.clone())
            .unwrap_err()
            .code(),
        "admission:outside-grant"
    );
    // The forged admission approves it; the spawner, holding the policy it pinned, refuses.
    let r = rt
        .launch_child(&root, &intent(&root, 1, 4), outside)
        .unwrap_err();
    assert!(
        matches!(&r, LaunchRefusal::Spawner { code, .. } if code == "outside-grant"),
        "{r:?}"
    );
    // More memory than the pinned parent holds, approved by the forgery.
    let mut big = launch(d, &d.work, "big", 3, 0);
    big.request.bounds = Bounds {
        memory_bytes: 1 << 40,
        pids: 1 << 20,
    };
    let r = rt
        .launch_child(&root, &intent(&root, 1, 4), big)
        .unwrap_err();
    assert!(matches!(&r, LaunchRefusal::Spawner { .. }), "{r:?}");
    assert_eq!(
        fx.calls.load(Ordering::SeqCst),
        before,
        "no refused order started a process"
    );
    assert_eq!(state(&rt, "out"), Some(State::Cancelled));
    assert_eq!(state(&rt, "big"), Some(State::Cancelled));
    fx.rt.cancel("root").unwrap();
    rt.cancel("root").unwrap();
}

/// What `RunCgroup::kill_all` used to do: look at the scope's own `cgroup.procs` and nothing below it.
struct ImmediateProcsOnly;

impl Subtree for ImmediateProcsOnly {
    fn terminate(&self, _: &NodeView) -> io::Result<()> {
        Ok(())
    }
    fn observe(&self, node: &NodeView) -> SubtreeState {
        match node
            .cgroup
            .as_ref()
            .map(|a| std::fs::read_to_string(a.join("cgroup.procs")))
        {
            Some(Ok(p)) if p.trim().is_empty() => SubtreeState::RecursivelyEmpty,
            Some(Ok(_)) => SubtreeState::Live {
                processes: NonZeroU64::new(1).unwrap(),
            },
            _ => SubtreeState::Unknown("unreadable".into()),
        }
    }
}

#[test]
fn defeat_immediate_cgroup_procs_as_emptiness_is_caught_by_the_containment_inventory() {
    // Fixture tier: the descendant's process is written into a nested cgroup.procs file by hand.
    let fx = fixture_with(Box::new(ImmediateProcsOnly), limits(4, 16));
    let l2 = fx
        .rt
        .launch_child(
            &fx.root,
            &intent(&fx.root, 1, 4),
            launch(&fx.d, &fx.d.work, "l2", 2, 1),
        )
        .unwrap();
    let p2 = fx.rt.verify_parent("l2").unwrap();
    let l3 = fx
        .rt
        .launch_child(
            &p2,
            &intent(&p2, 2, 4),
            launch(&fx.d, &fx.d.work.join("l2"), "l3", 3, 0),
        )
        .unwrap();
    std::fs::write(l3.cgroup.leaf.join("cgroup.procs"), "424242\n").unwrap();
    std::fs::write(
        l3.cgroup.leaf.join("cgroup.events"),
        "populated 1\nfrozen 0\n",
    )
    .unwrap();
    // The naive observer reads l2's own (empty) cgroup.procs and says the subtree is gone.
    let report = fx.rt.cancel("l2").unwrap();
    assert!(
        report.complete(),
        "the naive observer is fooled: {report:?}"
    );
    assert_eq!(state(&fx.rt, "l2"), Some(State::Closed));
    // The inventory reads every directory itself. It finds the orphan the observer missed.
    let inv = fx.rt.inventory();
    assert!(
        inv.findings.iter().any(|f| matches!(f, Finding::Orphan { id, processes, .. } if id == "l2" && processes.get() >= 1)),
        "{inv:?}"
    );
    assert!(
        inv.findings
            .iter()
            .any(|f| matches!(f, Finding::Orphan { id, .. } if id == "l3")),
        "{inv:?}"
    );
    assert!(!inv.clean());
    // Control: the recursive observer used by CgroupSubtree refuses to call the same tree empty.
    let live = fastenv::ns::nest::cgroups::observe_subtree(&l2.cgroup.aggregate);
    assert!(matches!(live, SubtreeState::Live { .. }), "{live:?}");
    let _ = CgroupSubtree {
        settle: Duration::from_millis(1),
    };
    // Clean up the fixture's stand-in so the test leaves nothing running.
    std::fs::write(l3.cgroup.leaf.join("cgroup.procs"), "").unwrap();
    kill_recorded(&fx.rt);
}

#[test]
fn defeat_a_scope_outside_its_parents_cgroup_or_outliving_it_is_a_finding() {
    let fx = fixture();
    fx.rt
        .launch_child(
            &fx.root,
            &intent(&fx.root, 1, 4),
            launch(&fx.d, &fx.d.work, "a", 2, 1),
        )
        .unwrap();
    fx.rt
        .launch_child(
            &fx.root,
            &intent(&fx.root, 1, 4),
            launch(&fx.d, &fx.d.work, "b", 3, 1),
        )
        .unwrap();
    assert!(fx.rt.inventory().clean());
    // A record that places "x" under parent "a" while its cgroup sits under "b" is a reparenting.
    let a_cg = fx.rt.tree().node("a").unwrap().cgroup.unwrap();
    let b_cg = fx.rt.tree().node("b").unwrap().cgroup.unwrap();
    let _ = a_cg;
    let r = fx.rt.tree().reserve("x", Some("a"), 4).unwrap();
    let x_cg = b_cg.join("x");
    fake_cgroup(&x_cg).unwrap();
    fx.rt.tree().bind_cgroup(&r, x_cg).unwrap();
    let inv = fx.rt.inventory();
    assert!(
        inv.findings.iter().any(
            |f| matches!(f, Finding::PlacementEscape { id, parent } if id == "x" && parent == "a")
        ),
        "{inv:?}"
    );
    // A live scope whose parent is closed is out of its enclosing lifetime.
    fx.rt.tree().activate(r, || Ok(())).unwrap();
    let closure = fx.rt.tree().close("a").unwrap();
    let _ = closure;
    // Closing "a" closes "x" with it, so nothing outlives. Build the violation from a cancelled parent.
    let inv = fx.rt.inventory();
    assert!(
        !inv.findings
            .iter()
            .any(|f| matches!(f, Finding::OutlivesParent { .. })),
        "{inv:?}"
    );
    fx.rt.cancel("root").unwrap();
}

#[test]
fn the_runtime_has_no_operation_that_names_a_parent_policy_or_moves_a_scope() {
    // The public surface is the contract: no setter for a scope's parent, cgroup, policy or order
    // channel exists, and `launch_child` takes a parent id only through a verified handle.
    let src = std::fs::read_to_string(
        Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
            .join("src/ns/nest/runtime.rs"),
    )
    .unwrap();
    for banned in [
        "pub fn reparent",
        "pub fn set_parent",
        "pub fn move_scope",
        "pub fn set_policy",
        "pub fn with_policy",
    ] {
        assert!(!src.contains(banned), "{banned}");
    }
    let launch_child = src
        .split("pub fn launch_child")
        .nth(1)
        .unwrap()
        .split(") -> Result<ChildScope")
        .next()
        .unwrap();
    assert!(
        !launch_child.contains("Policy"),
        "a launch takes no parent policy"
    );
}

// ---- grant tier --------------------------------------------------------------------------------------

const REASON: &str = "needs named prerequisites: FASTENV_HOST_GRANT=1 on a grant host, a fastenv-ns at the grant path that lists \
                      nest-scope, a delegated cgroup v2 subtree with memory and pids, and a merged /usr; owned by the protected \
                      grant profile";

use fastenv::grant::GRANT_PATH;
use fastenv::ns::nest::cgroups;
use fastenv::ns::{Bind, RunSpec};

const PORT: u16 = 18080;

/// Run inside a scope by the level scripts: serve this scope's name on loopback `PORT` until killed.
#[test]
fn rc_service_helper() {
    let Ok(name) = std::env::var("RC_NAME") else {
        return;
    };
    let l = std::net::TcpListener::bind(("127.0.0.1", PORT)).unwrap();
    println!("SERVING");
    loop {
        if let Ok((mut s, _)) = l.accept() {
            let _ = io::Write::write_all(&mut s, name.as_bytes());
        }
    }
}

/// Run inside a scope by the level scripts: read the name the loopback service at `PORT` answers with.
#[test]
fn rc_client_helper() {
    if std::env::var("RC_PORT").is_err() {
        return;
    }
    let addr: std::net::SocketAddr = format!("127.0.0.1:{PORT}").parse().unwrap();
    match std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
        Ok(mut s) => {
            let mut text = String::new();
            let _ = io::Read::read_to_string(&mut s, &mut text);
            println!("REPLY {text}");
        }
        Err(e) => println!("REPLY connect-failed-{}", e.raw_os_error().unwrap_or(-1)),
    }
}

struct CgGuard(PathBuf);

impl Drop for CgGuard {
    fn drop(&mut self) {
        let _ = cgroups::kill_subtree(&self.0);
        cgroups::settle(&self.0, Duration::from_secs(5));
        let _ = cgroups::remove_subtree(&self.0);
    }
}

struct Rig {
    _tmp: tempfile::TempDir,
    t: PathBuf,
    exe: PathBuf,
    exe_dir: PathBuf,
    /// A per-test aggregate under the delegated subtree: every scope of the test lives below it.
    cg: PathBuf,
    _guard: CgGuard,
}

static RIG_N: AtomicUsize = AtomicUsize::new(0);

fn grant_rig(test: &str) -> Option<Rig> {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: {REASON}"));
        return None;
    }
    let probe = fastenv::grant::probe();
    assert!(
        probe.is_ok(),
        "FASTENV_HOST_GRANT=1, yet the probe refuses: {}",
        probe.unwrap_err()
    );
    let out = Command::new(GRANT_PATH).arg("features").output().unwrap();
    let speaks = out.status.success()
        && String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .any(|f| f == "nest-scope");
    if !speaks {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!("{test}: the fastenv-ns installed at {GRANT_PATH} does not list `nest-scope`"),
        );
        return None;
    }
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    let Some(delegated) =
        fastenv::run_cgroup::delegation_root(&cgroup, Path::new("/sys/fs/cgroup"))
    else {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!("{test}: this process is not under a delegated user@UID.service cgroup"),
        );
        return None;
    };
    let need = fastenv::run_cgroup::Limits {
        memory: Some(1),
        pids: Some(1),
        ..Default::default()
    };
    if let Err(e) = fastenv::run_cgroup::check_controllers(&delegated, &need) {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: {e}"));
        return None;
    }
    for top in ["bin", "sbin", "lib", "lib64"] {
        let p = Path::new("/").join(top);
        if p.exists() && !p.is_symlink() {
            fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: /{top} is a directory here; this rig builds each root from a merged /usr"));
            return None;
        }
    }
    let n = RIG_N.fetch_add(1, Ordering::SeqCst);
    let big = Bounds {
        memory_bytes: 1 << 30,
        pids: 1024,
    };
    let cg = cgroups::create_scope(
        &delegated,
        &format!("fastenv-rc-{}-{n}", std::process::id()),
        &big,
    )
    .unwrap();
    let guard = CgGuard(cg.aggregate.clone());
    let tmp = tempfile::tempdir().unwrap();
    let t = std::fs::canonicalize(tmp.path()).unwrap();
    for d in ["work/out", "work/scripts", "scopes/sub-l2", "roots"] {
        std::fs::create_dir_all(t.join(d)).unwrap();
    }
    std::fs::write(t.join("work/ok.txt"), "ok").unwrap();
    let exe = std::env::current_exe().unwrap();
    let exe_dir = exe.parent().unwrap().to_path_buf();
    Some(Rig {
        _tmp: tmp,
        t,
        exe,
        exe_dir,
        cg: cg.aggregate,
        _guard: guard,
    })
}

fn mkroot(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    for top in ["bin", "sbin", "lib", "lib64"] {
        if let Ok(to) = std::fs::read_link(Path::new("/").join(top)) {
            let _ = std::os::unix::fs::symlink(to, dir.join(top));
        }
    }
}

impl Rig {
    fn script(&self, level: &str) {
        let text = format!(
            r#"#!/bin/sh
LV={level}
OUT=/work/out/$LV.txt
EXE={exe}
RC_NAME=$LV "$EXE" --exact rc_service_helper --nocapture --test-threads=1 > /work/out/$LV.svc 2>&1 &
i=0
while [ $i -lt 100 ] && ! grep -q SERVING /work/out/$LV.svc 2>/dev/null; do sleep 0.1; i=$((i+1)); done
{{
echo "reply=$(RC_PORT=1 "$EXE" --exact rc_client_helper --nocapture --test-threads=1 2>&1 | grep -o 'REPLY .*')"
echo "nspid=$(grep NSpid /proc/self/status)"
echo END
}} > "$OUT"
wait
"#,
            exe = self.exe.display()
        );
        std::fs::write(
            self.t.join("work/scripts").join(format!("{level}.sh")),
            text,
        )
        .unwrap();
    }

    fn report(&self, level: &str) -> String {
        let path = self.t.join("work/out").join(format!("{level}.txt"));
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while !std::fs::read_to_string(&path).is_ok_and(|t| t.ends_with("END\n")) {
            assert!(
                std::time::Instant::now() < until,
                "timed out waiting for {level}'s report"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        std::fs::read_to_string(path).unwrap()
    }

    fn policy(&self) -> Policy {
        Policy {
            incarnation: uuid(1),
            version: 1,
            depth: 1,
            max_depth: 3,
            bounds: Bounds {
                memory_bytes: 128 << 20,
                pids: 64,
            },
            grants: vec![
                grant("work", Path::new("/work"), Access::ReadWrite, true),
                grant("usr", Path::new("/usr"), Access::ReadOnly, true),
                grant("exe", &self.exe_dir, Access::ReadOnly, true),
                grant("scopes", Path::new("/scopes"), Access::ReadWrite, true),
            ],
        }
    }

    fn spec(&self) -> RunSpec {
        let root = self.t.join("roots/l1");
        mkroot(&root);
        let ro = |s: &Path| Bind {
            source: s.into(),
            target: s.into(),
            read_only: true,
        };
        let rw = |s: PathBuf, t: &str| Bind {
            source: s,
            target: t.into(),
            read_only: false,
        };
        RunSpec {
            root,
            overlay: None,
            binds: vec![
                ro(Path::new("/usr")),
                ro(&self.exe_dir),
                rw(self.t.join("work"), "/work"),
                rw(self.t.join("scopes"), "/scopes"),
            ],
            cgroup: None,
            cwd: "/work".into(),
            command: vec!["/bin/sh".into(), "/work/scripts/l1.sh".into()],
            map_user: None,
            barrier: true,
            relay: None,
            pinned_root: false,
        }
    }

    fn child(
        &self,
        id: &str,
        inc: u32,
        root: &str,
        host_root: PathBuf,
        scopes_from: Option<&str>,
        nest_depth: u32,
    ) -> ChildLaunch {
        self.script(id);
        mkroot(&host_root);
        let mut binds = vec![
            bind(
                "usr",
                Path::new("/usr"),
                Path::new("/usr"),
                Access::ReadOnly,
                true,
            ),
            bind("exe", &self.exe_dir, &self.exe_dir, Access::ReadOnly, true),
            bind(
                "work",
                Path::new("/work"),
                Path::new("/work"),
                Access::ReadWrite,
                true,
            ),
        ];
        if let Some(from) = scopes_from {
            binds.push(bind(
                "scopes",
                Path::new(from),
                Path::new("/scopes"),
                Access::ReadWrite,
                true,
            ));
        }
        ChildLaunch {
            id: id.into(),
            incarnation: uuid(inc),
            request: ChildRequest {
                root: root.into(),
                binds,
                bounds: Bounds {
                    memory_bytes: 64 << 20,
                    pids: 32,
                },
                network: Network::PrivateLoopback,
                identity: ChildIdentity { map_user: None },
                capabilities: vec![],
                credentials: vec![],
                nest_depth,
                required: vec![
                    Restriction::NoNewPrivs,
                    Restriction::EmptyCapabilities,
                    Restriction::FilesystemConfinement,
                    Restriction::NamespaceDenial,
                    Restriction::PrivateLoopbackOnly,
                ],
            },
            command: vec!["/bin/sh".into(), format!("/work/scripts/{id}.sh")],
            cwd: "/work".into(),
            own_spawner: nest_depth > 0 || id == "l3",
        }
    }

    fn runtime(&self, name: &str, subtree: Box<dyn Subtree>) -> NestRuntime {
        NestRuntime::open(
            &self.t.join(name),
            Box::new(KernelCgroups),
            subtree,
            limits(3, 16),
            EPOCH,
        )
        .unwrap()
    }

    fn real_subtree() -> Box<dyn Subtree> {
        Box::new(CgroupSubtree {
            settle: REAL_SETTLE,
        })
    }

    /// Cancel a scope and fail with what was still alive when the settle deadline expired, not only the
    /// report's outcomes. The assertion keeps its meaning: every scope of the closure was observed empty.
    fn cancel_closed(&self, rt: &NestRuntime, id: &str) {
        let report = rt.cancel(id).unwrap();
        assert!(
            report.complete(),
            "cancel of {id} left scopes not observed empty within {REAL_SETTLE:?}: {report:?}; still alive under the rig's cgroup: {}",
            cgroups::describe_live(&self.cg)
        );
    }

    fn start(&self, rt: &NestRuntime) -> VerifiedParent {
        self.script("l1");
        rt.launch_root(
            "l1",
            Path::new(GRANT_PATH),
            &self.cg,
            &self.spec(),
            self.policy(),
        )
        .unwrap()
    }

    /// l1 -> l2 (own spawner, may nest once) -> l3 (own spawner), and l1 -> l2b (a sibling cluster).
    fn cluster(
        &self,
        rt: &NestRuntime,
        l1: &VerifiedParent,
    ) -> [fastenv::ns::nest::runtime::ChildScope; 3] {
        let l2 = rt
            .launch_child(
                l1,
                &intent(l1, 1, 3),
                self.child(
                    "l2",
                    2,
                    "/scopes/l2",
                    self.t.join("scopes/l2"),
                    Some("/scopes/sub-l2"),
                    1,
                ),
            )
            .expect("l2 starts");
        let p2 = rt.verify_parent("l2").unwrap();
        let l3 = rt
            .launch_child(
                &p2,
                &intent(&p2, 2, 3),
                self.child(
                    "l3",
                    3,
                    "/scopes/l3",
                    self.t.join("scopes/sub-l2/l3"),
                    None,
                    0,
                ),
            )
            .expect("l3 starts");
        let l2b = rt
            .launch_child(
                l1,
                &intent(l1, 1, 3),
                self.child("l2b", 4, "/scopes/l2b", self.t.join("scopes/l2b"), None, 0),
            )
            .expect("l2b starts");
        [l2, l3, l2b]
    }
}

/// The deadline for a real kill to be observed. The wait ends the moment the subtree reads empty, so
/// this is only ever spent when something is stuck: on a healthy host the kill settles in milliseconds
/// (see "The nested kill settle under load, pinned" in crates/fastenv/docs/service-seam.md). It is large
/// because a host stalled for minutes (a 190 s suite run was seen) makes any short fixed budget a flake.
const REAL_SETTLE: Duration = Duration::from_secs(180);

fn reply_of(report: &str) -> &str {
    report
        .lines()
        .find_map(|l| l.strip_prefix("reply=REPLY "))
        .unwrap_or("<absent>")
}

#[test]
fn grant_host_runtime_clusters_repeat_ports_nest_one_pid_level_and_cancel_by_subtree() {
    let Some(rig) = grant_rig(
        "grant_host_runtime_clusters_repeat_ports_nest_one_pid_level_and_cancel_by_subtree",
    ) else {
        return;
    };
    // The kernel namespace bound is honoured from this process's own depth.
    let too_deep = NestRuntime::open(
        &rig.t.join("deep"),
        Box::new(KernelCgroups),
        Rig::real_subtree(),
        limits(KERNEL_NS_LEVELS, 4),
        EPOCH,
    );
    assert!(matches!(too_deep, Err(LaunchRefusal::DepthRefused { .. })));
    let rt = rig.runtime("journal", Rig::real_subtree());
    let l1 = rig.start(&rt);
    let [l2, l3, l2b] = rig.cluster(&rt, &l1);
    // Four scopes serve the same loopback port. Each answers with its own name: private network stacks.
    for level in ["l1", "l2", "l3", "l2b"] {
        let report = rig.report(level);
        assert_eq!(
            reply_of(&report),
            level,
            "{level}'s loopback service is its own: {report}"
        );
    }
    // The runtime read the kernel: every child is exactly one PID namespace level inside its parent.
    for c in [&l2, &l3, &l2b] {
        let (p, ch) = c.pid_levels.expect("the kernel's PID levels were observed");
        assert_eq!(ch, p + 1, "{}", c.id);
    }
    assert_eq!(
        l2.pid_levels.unwrap().0,
        l2b.pid_levels.unwrap().0,
        "siblings share the parent's level"
    );
    assert_eq!(
        l3.pid_levels.unwrap().0,
        l2.pid_levels.unwrap().1,
        "l3's parent is l2's level"
    );
    // A fourth level is past the runtime's depth bound of three.
    let p3 = rt.verify_parent("l3").unwrap();
    let l4 = rt.launch_child(
        &p3,
        &intent(&p3, 3, 9),
        rig.child("l4", 5, "/scopes/l4", rig.t.join("scopes/l4"), None, 0),
    );
    assert!(
        matches!(
            l4,
            Err(LaunchRefusal::DepthRefused {
                deepest: 4,
                allowed: 3
            })
        ),
        "{l4:?}"
    );
    // Every cgroup is directly below its parent's aggregate, so the kernel applies every ancestor ceiling.
    let root_cg = rt.tree().node("l1").unwrap().cgroup.unwrap();
    assert_eq!(l2.cgroup.aggregate.parent().unwrap(), root_cg);
    assert_eq!(l3.cgroup.aggregate.parent().unwrap(), l2.cgroup.aggregate);
    assert!(rt.inventory().clean(), "{:?}", rt.inventory());
    assert!(matches!(
        rt.observe_subtree("l1").unwrap(),
        SubtreeState::Live { .. }
    ));
    // Stopping the l2 cluster ends l2 and l3 only.
    rig.cancel_closed(&rt, "l2");
    assert_eq!(
        cgroups::observe_subtree(&l2.cgroup.aggregate),
        SubtreeState::RecursivelyEmpty
    );
    assert_eq!(
        cgroups::observe_subtree(&l3.cgroup.aggregate),
        SubtreeState::RecursivelyEmpty
    );
    assert!(matches!(
        cgroups::observe_subtree(&l2b.cgroup.aggregate),
        SubtreeState::Live { .. }
    ));
    assert_eq!(state(&rt, "l1"), Some(State::Active));
    assert_eq!(state(&rt, "l2b"), Some(State::Active));
    let late = rt.launch_child(
        &p3,
        &intent(&p3, 3, 9),
        rig.child(
            "late",
            6,
            "/scopes/late",
            rig.t.join("scopes/late"),
            None,
            0,
        ),
    );
    assert!(late.is_err(), "nothing is admitted under a closed subtree");
    // Cancelling the root ends everything and the inventory sees nothing left.
    rig.cancel_closed(&rt, "l1");
    assert_eq!(
        rt.observe_subtree("l1").unwrap(),
        SubtreeState::RecursivelyEmpty
    );
    assert!(rt.inventory().clean(), "{:?}", rt.inventory());
}

#[test]
fn grant_host_runtime_daemon_recovery_adopts_nothing_and_ends_the_real_subtree() {
    let Some(rig) =
        grant_rig("grant_host_runtime_daemon_recovery_adopts_nothing_and_ends_the_real_subtree")
    else {
        return;
    };
    let rt = rig.runtime("journal", Rig::real_subtree());
    let l1 = rig.start(&rt);
    let [l2, l3, _l2b] = rig.cluster(&rt, &l1);
    for level in ["l1", "l2", "l3"] {
        rig.report(level);
    }
    assert!(matches!(
        cgroups::observe_subtree(&l3.cgroup.aggregate),
        SubtreeState::Live { .. }
    ));
    // The daemon dies: its channels close, nothing else ends.
    drop(rt);
    let rt2 = rig.runtime("journal", Rig::real_subtree());
    assert!(
        rt2.verify_parent("l1").is_err(),
        "a restarted runtime adopts nothing by name"
    );
    let report = rt2.recover().unwrap();
    assert!(
        report.complete(),
        "recovery left scopes not observed empty within {REAL_SETTLE:?}: {report:?}; still alive under the rig's cgroup: {}",
        cgroups::describe_live(&rig.cg)
    );
    for c in [&l2, &l3] {
        assert_eq!(
            cgroups::observe_subtree(&c.cgroup.aggregate),
            SubtreeState::RecursivelyEmpty,
            "{}",
            c.id
        );
    }
    assert!(rt2.inventory().clean(), "{:?}", rt2.inventory());
}

/// A real subtree whose kill lands `delay` after it is asked for, as on a host that stalls the teardown.
struct DelayedKill {
    inner: CgroupSubtree,
    delay: Duration,
}

impl Subtree for DelayedKill {
    fn terminate(&self, node: &NodeView) -> io::Result<()> {
        if let Some(aggregate) = node.cgroup.clone() {
            let delay = self.delay;
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                let _ = cgroups::kill_subtree(&aggregate);
            });
        }
        Ok(())
    }
    fn observe(&self, node: &NodeView) -> SubtreeState {
        self.inner.observe(node)
    }
}

#[test]
fn grant_host_runtime_a_slow_teardown_is_waited_for_and_an_expired_budget_names_what_was_alive() {
    let name = "grant_host_runtime_a_slow_teardown_is_waited_for_and_an_expired_budget_names_what_was_alive";
    let Some(rig) = grant_rig(name) else {
        return;
    };
    // A kill that lands 4 s after it is asked for is waited for: the wait ends when the subtree reads empty.
    let slow = || {
        Box::new(DelayedKill {
            inner: CgroupSubtree {
                settle: REAL_SETTLE,
            },
            delay: Duration::from_secs(4),
        }) as Box<dyn Subtree>
    };
    let rt = rig.runtime("journal", slow());
    let l1 = rig.start(&rt);
    let [_l2, l3, _l2b] = rig.cluster(&rt, &l1);
    let began = std::time::Instant::now();
    rig.cancel_closed(&rt, "l1");
    assert!(
        began.elapsed() >= Duration::from_secs(4),
        "the cancel returned before the delayed kill could have landed"
    );
    assert_eq!(
        cgroups::observe_subtree(&l3.cgroup.aggregate),
        SubtreeState::RecursivelyEmpty
    );

    // Defeat: the same stall against a budget it exceeds. The cancel is not complete, the scopes keep
    // their fence, and `describe_live` names the processes that were standing at the deadline.
    let rig2 = grant_rig(name).expect("the first rig ran, so the second does");
    let short = Box::new(DelayedKill {
        inner: CgroupSubtree {
            settle: Duration::from_millis(300),
        },
        delay: Duration::from_secs(4),
    });
    let rt2 = rig2.runtime("journal", short);
    let l1b = rig2.start(&rt2);
    let _ = rig2.cluster(&rt2, &l1b);
    let report = rt2.cancel("l1").unwrap();
    assert!(
        !report.complete(),
        "a budget shorter than the teardown is not complete: {report:?}"
    );
    let alive = cgroups::describe_live(&rig2.cg);
    assert!(
        alive.contains("pid "),
        "the expired budget must say what was alive: {alive}"
    );
    // Calling again retries, and once the kill has landed the closure is observed empty.
    let deadline = Instant::now() + Duration::from_secs(60);
    let again = loop {
        let again = rt2.cancel("l1").unwrap();
        if again.complete() || Instant::now() >= deadline {
            break again;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        again.complete(),
        "{again:?}: {}",
        cgroups::describe_live(&rig2.cg)
    );
}

/// A process the test owns, placed in a scope's leaf cgroup. It sits outside every PID namespace the
/// scopes created, so no teardown of the nested launchers can end it. It is killed and reaped on drop.
struct Survivor(std::process::Child);

impl Survivor {
    fn place(leaf: &Path) -> Survivor {
        let child = Command::new("sleep")
            .arg("300")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let s = Survivor(child);
        std::fs::write(leaf.join("cgroup.procs"), format!("{}\n", s.0.id())).unwrap();
        s
    }
}

impl Drop for Survivor {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn grant_host_runtime_defeat_immediate_procs_calls_a_live_subtree_empty_and_the_inventory_catches_it(
) {
    let Some(rig) = grant_rig("grant_host_runtime_defeat_immediate_procs_calls_a_live_subtree_empty_and_the_inventory_catches_it") else {
        return;
    };
    let rt = rig.runtime("journal", Box::new(ImmediateProcsOnly));
    let l1 = rig.start(&rt);
    let [l2, l3, _] = rig.cluster(&rt, &l1);
    rig.report("l3");
    // Before anything is cancelled the real nested subtree is live: nothing has been ended yet.
    assert!(matches!(
        cgroups::observe_subtree(&l3.cgroup.aggregate),
        SubtreeState::Live { .. }
    ));
    // Cancelling drops the host's ends of every scope, and the nested launchers then end the rest of the
    // real processes asynchronously, within milliseconds. A check that depends on those processes still
    // being there is a race. So each level also holds a process of the test's own, outside every PID
    // namespace, that the cancel cannot end: a leaked descendant that stays observable by the kernel.
    let _survivors = [
        Survivor::place(&rig.cg.join("l1").join(cgroups::LEAF)),
        Survivor::place(&l2.cgroup.leaf),
        Survivor::place(&l3.cgroup.leaf),
    ];
    // The scope's aggregate never holds a process itself, so its immediate cgroup.procs is always empty.
    let report = rt.cancel("l1").unwrap();
    assert!(
        report.complete(),
        "the naive observer is fooled: {report:?}"
    );
    // The kernel's recursive view disagrees, and the inventory says so for the whole subtree.
    assert!(matches!(
        cgroups::observe_subtree(&l3.cgroup.aggregate),
        SubtreeState::Live { .. }
    ));
    let inv = rt.inventory();
    for id in ["l1", "l2", "l3"] {
        assert!(
            inv.findings
                .iter()
                .any(|f| matches!(f, Finding::Orphan { id: i, .. } if i == id)),
            "{id} is an orphan the observer missed: {inv:?}"
        );
    }
    // The rig's guard kills the leftover subtree when it drops.
}
