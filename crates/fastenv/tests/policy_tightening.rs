// policy_tightening.rs — tests of the policy-tightening transaction (`ns::nest::tighten`).
//
// Canonical docs:
//   - crates/fastenv/docs/prd.md ("Policy tightening is a versioned transaction")
//   - docs/technical/fastenv-nesting.md ("Revocation is an observed transaction")
//   - crates/fastenv/docs/service-seam.md ("Policy tightening, as implemented")
//
// Plan: fastenv-policy-tightening-transaction
//
// Tier. Names not starting `grant_host_` are FIXTURE tier and ADVISORY: real syscalls, a real spawner
// loop in a thread (it really serves `Order::Narrow`), real held /bin/sh processes found again by pid
// and start time and really ended, real files for the cgroup ceilings and usage, real journals. The
// "scopes" are not in PID or mount namespaces, so none of it is evidence of kernel enforcement of the
// narrower mounts. The kill tests really SIGKILL a controller process at each durable boundary of the
// transaction and reopen the journals in the test process. The `grant_host_*` test runs only when
// FASTENV_HOST_GRANT=1 on a host whose installed launcher lists `nest-scope`; otherwise it prints that
// it did not run. It is listed in ci/not-run-in-ci.tsv.

use std::fs::File;
use std::io;
use std::num::NonZeroU64;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fastenv::backend::IncarnationId;
use fastenv::containment::SubtreeState;
use fastenv::ns::nest::cgroups;
use fastenv::ns::nest::host::{ChildEnds, Link};
use fastenv::ns::nest::runtime::{
    intent_for, CgroupDriver, ChildLaunch, KernelCgroups, LaunchRefusal, NestLimits, NestRuntime,
    VerifiedParent,
};
use fastenv::ns::nest::spawner::{serve, Launch, LaunchPlan};
use fastenv::ns::nest::tighten::{
    Completion, Narrowing, Phase, Plane, Residual, TightenRefusal, TightenRequest, Tightener,
};
use fastenv::ns::nest::tree::{IdentitySubtree, NodeView, Outcome, State, Subtree, TreeRefusal};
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

const B1: Bounds = Bounds {
    memory_bytes: 64 << 20,
    pids: 64,
};
const B2: Bounds = Bounds {
    memory_bytes: 32 << 20,
    pids: 32,
};
const B3: Bounds = Bounds {
    memory_bytes: 16 << 20,
    pids: 16,
};

// ---- fixture cgroups: a directory of the files the kernel would keep ---------------------------------

fn fake_cgroup(dir: &Path, bounds: &Bounds) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("cgroup.procs"), "")?;
    std::fs::write(dir.join("cgroup.events"), "populated 0\nfrozen 0\n")?;
    cgroups::set_limits(dir, bounds)?;
    std::fs::write(dir.join("memory.current"), "0\n")?;
    std::fs::write(dir.join("pids.current"), "0\n")
}

/// The ceiling and usage files are real files, read and written by the production `cgroups` functions.
struct LimitCgroups;

impl CgroupDriver for LimitCgroups {
    fn create(
        &self,
        parent: &Path,
        name: &str,
        bounds: &Bounds,
    ) -> io::Result<cgroups::ScopeCgroup> {
        let aggregate = parent.join(name);
        std::fs::create_dir(&aggregate)?;
        fake_cgroup(&aggregate, bounds)?;
        let leaf = aggregate.join("self");
        fake_cgroup(&leaf, bounds)?;
        Ok(cgroups::ScopeCgroup { aggregate, leaf })
    }
    fn open_procs(&self, _: &cgroups::ScopeCgroup) -> io::Result<File> {
        std::fs::OpenOptions::new().write(true).open("/dev/null")
    }
    fn remove(&self, aggregate: &Path) -> io::Result<()> {
        if matches!(
            cgroups::observe_subtree(aggregate),
            SubtreeState::Live { .. }
        ) {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        std::fs::remove_dir_all(aggregate)
    }
    fn set_limits(&self, aggregate: &Path, bounds: &Bounds) -> io::Result<()> {
        cgroups::set_limits(aggregate, bounds)
    }
    fn read_limits(&self, aggregate: &Path) -> io::Result<Bounds> {
        cgroups::read_limits(aggregate)
    }
    fn read_usage(&self, aggregate: &Path) -> io::Result<Bounds> {
        cgroups::read_usage(aggregate)
    }
    fn kernel(&self) -> bool {
        false
    }
}

/// A driver that cannot lower a ceiling: the trait's own default, named.
struct NoLimitCgroups;

impl CgroupDriver for NoLimitCgroups {
    fn create(&self, p: &Path, n: &str, b: &Bounds) -> io::Result<cgroups::ScopeCgroup> {
        LimitCgroups.create(p, n, b)
    }
    fn open_procs(&self, s: &cgroups::ScopeCgroup) -> io::Result<File> {
        LimitCgroups.open_procs(s)
    }
    fn remove(&self, a: &Path) -> io::Result<()> {
        LimitCgroups.remove(a)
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

// ---- a fixture tree of directories and policies ---------------------------------------------------------

struct Dirs {
    _tmp: Option<tempfile::TempDir>,
    root: PathBuf,
    work: PathBuf,
    usr: PathBuf,
    markers: PathBuf,
    cg: PathBuf,
    journal: PathBuf,
    tightening: PathBuf,
}

fn dirs_in(root: PathBuf, tmp: Option<tempfile::TempDir>) -> Dirs {
    let mk = |p: &str| {
        let d = root.join(p);
        std::fs::create_dir_all(&d).unwrap();
        d
    };
    let work = mk("work");
    let usr = mk("usr");
    let markers = mk("markers");
    let cg = mk("cgroup");
    if !cg.join("memory.max").exists() {
        fake_cgroup(&cg, &B1).unwrap();
    }
    Dirs {
        journal: root.join("journal"),
        tightening: root.join("tightening"),
        _tmp: tmp,
        root,
        work,
        usr,
        markers,
        cg,
    }
}

fn dirs() -> Dirs {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    dirs_in(root, Some(tmp))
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

fn root_policy(d: &Dirs, max_depth: u32) -> Policy {
    Policy {
        incarnation: uuid(1),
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

fn identity_subtree() -> Box<dyn Subtree> {
    let mut s = IdentitySubtree::new().unwrap();
    s.settle = Duration::from_secs(5);
    Box::new(s)
}

fn limits() -> NestLimits {
    NestLimits {
        max_depth: 4,
        max_live_scopes: 16,
    }
}

fn open_rt(d: &Dirs, driver: Box<dyn CgroupDriver>, subtree: Box<dyn Subtree>) -> NestRuntime {
    NestRuntime::open(&d.journal, driver, subtree, limits(), EPOCH)
        .unwrap()
        .with_reply_pid_identity()
        .with_spawner_narrowing()
}

fn start_root(d: &Dirs, rt: &NestRuntime, calls: &Arc<AtomicUsize>) -> VerifiedParent {
    let policy = root_policy(d, 4);
    let (host_end, scope_end) = wire::pair().unwrap();
    let authority = ParentAuthority::pin(policy.clone()).unwrap();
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
    let cg = LimitCgroups.create(&d.cg, "root", &B1).unwrap();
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

fn intent(inc: u32) -> fastenv::containment::DescendantIntent {
    intent_for(incarnation(inc), EPOCH, 4)
}

/// root -> c1 -> g1, and root -> c2. Every scope has a spawner.
struct Tree {
    d: Dirs,
    rt: NestRuntime,
    calls: Arc<AtomicUsize>,
    #[allow(dead_code)]
    root: VerifiedParent,
    c1_work: PathBuf,
}

fn tree_with(driver: Box<dyn CgroupDriver>, subtree: Box<dyn Subtree>) -> Tree {
    let d = dirs();
    let calls = Arc::new(AtomicUsize::new(0));
    let rt = open_rt(&d, driver, subtree);
    let root = start_root(&d, &rt, &calls);
    let (c1_work, _) = populate(&d, &rt, &root);
    Tree {
        d,
        rt,
        calls,
        root,
        c1_work,
    }
}

fn populate(d: &Dirs, rt: &NestRuntime, root: &VerifiedParent) -> (PathBuf, ()) {
    let c1 = rt
        .launch_child(root, &intent(1), launch(d, &d.work, "c1", 2, 1))
        .expect("c1");
    let p1 = rt.verify_parent("c1").unwrap();
    let c1_work = c1.policy.grants[1].path.clone();
    rt.launch_child(&p1, &intent(2), launch(d, &c1_work, "g1", 3, 0))
        .expect("g1");
    rt.launch_child(root, &intent(1), launch(d, &d.work, "c2", 4, 0))
        .expect("c2");
    (c1_work, ())
}

fn tree() -> Tree {
    tree_with(Box::new(LimitCgroups), identity_subtree())
}

fn alive(rt: &NestRuntime, id: &str) -> bool {
    rt.tree().node(id).is_some_and(|n| {
        n.identity.is_some_and(|i| {
            fastenv::ns::nest::tree::Identity::observe(i.pid)
                .ok()
                .flatten()
                .is_some_and(|now| now.start_time == i.start_time)
        })
    })
}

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

fn limits_of(rt: &NestRuntime, id: &str) -> Bounds {
    let agg = rt.tree().node(id).unwrap().cgroup.unwrap();
    cgroups::read_limits(&agg).unwrap()
}

fn req(txn: &str, scope: &str, requested: Policy) -> TightenRequest {
    TightenRequest {
        txn: txn.into(),
        scope: scope.into(),
        requested,
        require_planes: vec![],
    }
}

/// The committed policy of a live scope, narrowed on the given axes.
fn with_bounds(p: Policy, b: Bounds) -> Policy {
    Policy { bounds: b, ..p }
}

fn with_grant(mut p: Policy, name: &str, f: impl FnOnce(&mut Grant)) -> Policy {
    f(p.grants.iter_mut().find(|g| g.name == name).unwrap());
    p
}

// ---- positive: resource ceilings, narrowed in place ----------------------------------------------------

#[test]
fn tightening_resource_ceilings_narrows_every_descendant_in_place_and_commits_after_observation() {
    let t = tree();
    let tn = Tightener::open(&t.d.tightening).unwrap();
    let cur = t.rt.policy_of("root").unwrap();
    assert_eq!(limits_of(&t.rt, "c1"), B2);
    let report = tn
        .tighten(&t.rt, &[], req("t1", "root", with_bounds(cur, B3)))
        .unwrap();
    assert_eq!(report.outcome, Completion::Committed, "{report:?}");
    // Descendants are narrowed in place, deepest first, and none was ended.
    assert_eq!(report.narrowed, ["g1", "c1", "c2", "root"]);
    assert!(report.terminated.is_empty());
    for id in ["root", "c1", "g1", "c2"] {
        assert!(alive(&t.rt, id) || id == "root", "{id} still runs");
    }
    // What enforces it says so: the ceilings on disk, and the version each spawner reports.
    for id in ["c1", "g1", "c2"] {
        assert_eq!(limits_of(&t.rt, id), B3, "{id}'s cgroup ceilings");
    }
    for id in ["root", "c1", "g1", "c2"] {
        let obs = t.rt.observe_scope(id).unwrap();
        assert_eq!(obs.spawner_version, Some(Ok(2)), "{id}'s spawner pins v2");
        assert_eq!(obs.host_policy.version, 2);
        assert!(obs.host_policy.bounds.pids <= 16);
    }
    let v = tn.view(&t.rt, "root");
    assert_eq!(v.effective.as_ref().unwrap().version, 2);
    assert_eq!(v.effective.unwrap().bounds, B3);
    assert!(v.pending_txn.is_none() && !v.fenced);
    assert!(tn.unresolved().is_empty());
    t.rt.cancel("root").unwrap();
}

#[test]
fn a_tightened_parent_refuses_what_its_old_policy_allowed_at_both_layers() {
    let t = tree();
    let tn = Tightener::open(&t.d.tightening).unwrap();
    let cur = t.rt.policy_of("c1").unwrap();
    let r = tn
        .tighten(&t.rt, &[], req("t1", "c1", with_bounds(cur, B3)))
        .unwrap();
    assert!(r.committed(), "{r:?}");
    let p1 = t.rt.verify_parent("c1").unwrap();
    // Layer 1: admission against the committed (narrower) policy.
    let mut big = launch(&t.d, &t.c1_work, "big", 9, 0);
    big.request.bounds = B2;
    assert_eq!(
        t.rt.launch_child(&p1, &intent(2), big).unwrap_err().code(),
        "admission:bound-exceeds-ancestor"
    );
    // Layer 2: a stale approval (the version it was made against is gone) is refused by the parent's
    // own spawner, which pinned the narrower policy in place.
    let stale = open_rt_forged(&t, stale_version);
    let root2 = start_root_named(&t, &stale, "r2");
    let c = stale
        .launch_child(&root2, &intent(1), launch(&t.d, &t.d.work, "s1", 20, 0))
        .unwrap();
    let _ = c;
    let tn2 = Tightener::open(&t.d.root.join("tightening2")).unwrap();
    let cur2 = stale.policy_of("r2").unwrap();
    assert!(tn2
        .tighten(&stale, &[], req("u1", "r2", with_bounds(cur2, B3)))
        .unwrap()
        .committed());
    let refused = stale
        .launch_child(&root2, &intent(1), launch(&t.d, &t.d.work, "s2", 21, 0))
        .unwrap_err();
    assert!(
        matches!(&refused, LaunchRefusal::Spawner { code, .. } if code == "stale-policy"),
        "{refused:?}"
    );
    // Layer 2 again: an approval of the right version but a wider request is refused on the ceilings.
    let wide = open_rt_forged(&t, wide_current_version);
    let root3 = start_root_named(&t, &wide, "r3");
    let tn3 = Tightener::open(&t.d.root.join("tightening3")).unwrap();
    let cur3 = wide.policy_of("r3").unwrap();
    assert!(tn3
        .tighten(&wide, &[], req("w1", "r3", with_bounds(cur3, B3)))
        .unwrap()
        .committed());
    let refused = wide
        .launch_child(&root3, &intent(1), launch(&t.d, &t.d.work, "w2", 22, 0))
        .unwrap_err();
    assert!(
        matches!(&refused, LaunchRefusal::Spawner { code, .. } if code == "bound-exceeds-ancestor"),
        "{refused:?}"
    );
    for rt in [&stale, &wide] {
        kill_recorded(rt);
    }
    t.rt.cancel("root").unwrap();
}

fn stale_version(
    parent: &Policy,
    inc: String,
    req: ChildRequest,
) -> Result<Approval, fastenv::ns::nest::NestRefusal> {
    let mut a = Approval::injected(parent, inc, req);
    a.policy_version = 1;
    Ok(a)
}

fn wide_current_version(
    parent: &Policy,
    inc: String,
    req: ChildRequest,
) -> Result<Approval, fastenv::ns::nest::NestRefusal> {
    Ok(Approval::injected(parent, inc, req))
}

fn open_rt_forged(t: &Tree, f: fastenv::ns::nest::runtime::Admission) -> NestRuntime {
    let name = format!("jf{}", t.calls.fetch_add(1, Ordering::SeqCst));
    NestRuntime::open(
        &t.d.root.join(name),
        Box::new(LimitCgroups),
        identity_subtree(),
        limits(),
        EPOCH,
    )
    .unwrap()
    .with_reply_pid_identity()
    .with_spawner_narrowing()
    .with_admission(f)
}

fn start_root_named(t: &Tree, rt: &NestRuntime, name: &str) -> VerifiedParent {
    let policy = root_policy(&t.d, 4);
    let (host_end, scope_end) = wire::pair().unwrap();
    let authority = ParentAuthority::pin(policy.clone()).unwrap();
    let mut l = SleepLaunch {
        calls: t.calls.clone(),
        markers: t.d.markers.clone(),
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
    let cg = LimitCgroups.create(&t.d.cg, name, &B1).unwrap();
    rt.adopt_root(name, policy, cg, ends, None).unwrap()
}

// ---- positive: a delegation or a mount the boundary no longer allows ends the holders -------------------

#[test]
fn tightening_a_delegation_ends_the_descendants_that_hold_it_and_nothing_else() {
    let t = tree();
    let tn = Tightener::open(&t.d.tightening).unwrap();
    let cur = t.rt.policy_of("c1").unwrap();
    assert!(alive(&t.rt, "g1") && alive(&t.rt, "c2"));
    let next = with_grant(cur, "work", |g| g.delegable = false);
    let r = tn.tighten(&t.rt, &[], req("t1", "c1", next)).unwrap();
    assert!(r.committed(), "{r:?}");
    // g1 holds a delegable bind of c1's `work`, which c1 may no longer delegate: it is ended and observed.
    assert_eq!(r.terminated, ["g1"]);
    assert_eq!(t.rt.tree().state("g1"), Some(State::Closed));
    assert!(!alive(&t.rt, "g1"));
    let g1_cg = t.rt.tree().node("g1").unwrap().cgroup.unwrap();
    assert_eq!(
        t.rt.observe_subtree("g1").unwrap(),
        SubtreeState::RecursivelyEmpty,
        "{}",
        g1_cg.display()
    );
    // c1 and its sibling are untouched, and c1 now pins the narrower policy.
    assert!(alive(&t.rt, "c1") && alive(&t.rt, "c2"));
    assert_eq!(
        t.rt.observe_scope("c1").unwrap().spawner_version,
        Some(Ok(2))
    );
    assert_eq!(tn.view(&t.rt, "c1").effective.unwrap().version, 2);
    // Admission and the spawner now refuse a delegable bind of `work`.
    let p1 = t.rt.verify_parent("c1").unwrap();
    let again =
        t.rt.launch_child(&p1, &intent(2), launch(&t.d, &t.c1_work, "g2", 9, 0));
    assert_eq!(again.unwrap_err().code(), "admission:not-delegable");
    t.rt.cancel("root").unwrap();
}

#[test]
fn tightening_a_mount_ends_the_scope_that_holds_it_with_its_subtree_and_commits() {
    let t = tree();
    let tn = Tightener::open(&t.d.tightening).unwrap();
    let cur = t.rt.policy_of("c1").unwrap();
    let next = with_grant(cur, "work", |g| g.access = Access::ReadOnly);
    let r = tn.tighten(&t.rt, &[], req("t1", "c1", next)).unwrap();
    assert!(r.committed(), "{r:?}");
    // The scope's own mount cannot be narrowed in its namespace, so it and g1 are ended and observed.
    assert!(r.terminated.contains(&"c1".to_owned()) && r.terminated.contains(&"g1".to_owned()));
    for id in ["c1", "g1"] {
        assert_eq!(t.rt.tree().state(id), Some(State::Closed), "{id}");
        assert!(!alive(&t.rt, id), "{id}");
        assert_eq!(
            t.rt.observe_subtree(id).unwrap(),
            SubtreeState::RecursivelyEmpty
        );
    }
    assert!(alive(&t.rt, "c2"), "a sibling is not part of the subtree");
    assert!(alive(&t.rt, "root"));
    let v = tn.view(&t.rt, "c1");
    assert_eq!(v.effective.unwrap().grants[1].access, Access::ReadOnly);
    assert!(t.rt.inventory().clean(), "{:?}", t.rt.inventory());
    t.rt.cancel("root").unwrap();
}

#[test]
fn usage_above_the_new_ceiling_is_not_enforcement_the_scope_is_ended_and_observed() {
    let t = tree();
    let tn = Tightener::open(&t.d.tightening).unwrap();
    let agg = t.rt.tree().node("c2").unwrap().cgroup.unwrap();
    std::fs::write(agg.join("pids.current"), "40\n").unwrap();
    let cur = t.rt.policy_of("root").unwrap();
    let r = tn
        .tighten(&t.rt, &[], req("t1", "root", with_bounds(cur, B3)))
        .unwrap();
    assert!(r.committed(), "{r:?}");
    // The ceiling write alone would have "succeeded". The usage read back did not fit, so c2 was ended.
    assert!(r.terminated.contains(&"c2".to_owned()), "{r:?}");
    assert!(!alive(&t.rt, "c2"));
    assert!(alive(&t.rt, "c1"));
    t.rt.cancel("root").unwrap();
}

#[test]
fn a_driver_that_cannot_lower_ceilings_ends_the_workload_instead_of_skipping_it() {
    let t = tree_with(Box::new(NoLimitCgroups), identity_subtree());
    let tn = Tightener::open(&t.d.tightening).unwrap();
    let cur = t.rt.policy_of("root").unwrap();
    let r = tn
        .tighten(&t.rt, &[], req("t1", "root", with_bounds(cur, B3)))
        .unwrap();
    assert!(r.committed(), "{r:?}");
    assert!(r.narrowed.is_empty(), "nothing was narrowed in place");
    for id in ["root", "c1", "g1", "c2"] {
        assert_eq!(t.rt.tree().state(id), Some(State::Closed), "{id}");
        assert!(!alive(&t.rt, id), "{id}");
    }
}

// ---- refusals and visible pending state --------------------------------------------------------------------

#[test]
fn a_request_that_widens_or_requires_an_unwired_plane_is_refused_and_changes_nothing() {
    let t = tree();
    let tn = Tightener::open(&t.d.tightening).unwrap();
    let cur = t.rt.policy_of("root").unwrap();
    let wider = with_bounds(
        cur.clone(),
        Bounds {
            memory_bytes: B1.memory_bytes * 2,
            pids: B1.pids,
        },
    );
    assert!(matches!(
        tn.tighten(&t.rt, &[], req("w", "root", wider)),
        Err(TightenRefusal::Widens(_))
    ));
    let mut r = req("p", "root", with_bounds(cur.clone(), B3));
    r.require_planes = vec!["credentials".into()];
    assert_eq!(
        tn.tighten(&t.rt, &[], r).unwrap_err(),
        TightenRefusal::PlaneUnsupported("credentials".into())
    );
    assert_eq!(
        tn.tighten(&t.rt, &[], req("x", "nobody", cur)).unwrap_err(),
        TightenRefusal::UnknownScope("nobody".into())
    );
    assert!(tn.unresolved().is_empty());
    assert!(t.rt.tree().policy_fences().is_empty());
    assert_eq!(limits_of(&t.rt, "c1"), B2);
    t.rt.cancel("root").unwrap();
}

/// A plane that withdraws nothing and reports authority left, until told to stop.
struct Stuck {
    left: AtomicBool,
    seen: Mutex<Vec<String>>,
}

impl Plane for Stuck {
    fn name(&self) -> &'static str {
        "stuck"
    }
    fn fence(&self, n: &Narrowing) -> Result<(), String> {
        self.seen.lock().unwrap().push(format!("fence:{}", n.txn));
        Ok(())
    }
    fn enforce(&self, _: &Narrowing) -> Result<(), String> {
        Ok(())
    }
    fn residual(&self, n: &Narrowing) -> Result<Vec<String>, String> {
        Ok(if self.left.load(Ordering::SeqCst) {
            vec![format!("authority of {:?} remains", n.revoke_scopes)]
        } else {
            vec![]
        })
    }
    fn not_claimed(&self, _: &Narrowing) -> Vec<String> {
        vec!["stuck: nothing already done is withdrawn".into()]
    }
    fn release(&self, n: &Narrowing) -> Result<(), String> {
        self.seen.lock().unwrap().push(format!("release:{}", n.txn));
        Ok(())
    }
}

#[test]
fn unobserved_enforcement_stays_pending_with_the_fence_up_and_the_old_policy_in_force() {
    let t = tree();
    let tn = Tightener::open(&t.d.tightening).unwrap();
    let plane = Stuck {
        left: AtomicBool::new(true),
        seen: Mutex::new(vec![]),
    };
    let cur = t.rt.policy_of("c1").unwrap();
    let r = tn
        .tighten(&t.rt, &[&plane], req("t1", "c1", with_bounds(cur, B3)))
        .unwrap();
    let Completion::Pending { residual } = &r.outcome else {
        panic!("a stuck plane is not a success: {r:?}");
    };
    assert!(
        residual
            .iter()
            .any(|x| matches!(x, Residual::Plane { plane, .. } if plane == "stuck")),
        "{residual:?}"
    );
    assert_eq!(r.not_claimed, ["stuck: nothing already done is withdrawn"]);
    // Requested, effective and pending are three different things the caller can read.
    let v = tn.view(&t.rt, "c1");
    assert_eq!(
        v.effective.as_ref().unwrap().version,
        1,
        "the old policy is still in force"
    );
    assert_eq!(v.requested.as_ref().unwrap().version, 2);
    assert_eq!(v.pending_txn.as_deref(), Some("t1"));
    assert_ne!(v.phase, Some(Phase::Committed));
    assert!(v.fenced);
    assert!(!v.residual.is_empty() || v.phase.is_some());
    // The fence refuses delegation and activation under c1 until the transaction commits.
    let p1 = t.rt.verify_parent("c1").unwrap();
    let late =
        t.rt.launch_child(&p1, &intent(2), launch(&t.d, &t.c1_work, "late", 9, 0));
    assert_eq!(late.unwrap_err().code(), "policy-fenced");
    let held = t.rt.tree().reserve("held", Some("c1"), 4);
    assert!(
        matches!(held, Err(TreeRefusal::PolicyFenced { .. })),
        "{held:?}"
    );
    // Retrying while it is still stuck reports the same, and a plane that clears lets it commit.
    let again = tn.retry(&t.rt, &[&plane]).unwrap();
    assert!(matches!(again[0].outcome, Completion::Pending { .. }));
    plane.left.store(false, Ordering::SeqCst);
    let done = tn.retry(&t.rt, &[&plane]).unwrap();
    assert!(done[0].committed(), "{done:?}");
    let v = tn.view(&t.rt, "c1");
    assert_eq!(v.effective.unwrap().version, 2);
    assert!(!v.fenced && v.pending_txn.is_none());
    assert!(plane.seen.lock().unwrap().iter().any(|s| s == "release:t1"));
    // The fence is lifted: a delegation inside the new boundary is admitted again.
    let mut ok = launch(&t.d, &t.c1_work, "after", 10, 0);
    ok.request.bounds = B3;
    t.rt.launch_child(&p1, &intent(2), ok).unwrap();
    t.rt.cancel("root").unwrap();
}

#[test]
fn a_termination_that_is_not_observed_is_pending_with_the_scope_named_and_commits_once_observed() {
    let sees = Arc::new(AtomicBool::new(false));
    let mut inner = IdentitySubtree::new().unwrap();
    inner.settle = Duration::from_secs(5);
    let t = tree_with(
        Box::new(LimitCgroups),
        Box::new(Blind {
            inner,
            sees: sees.clone(),
        }),
    );
    let tn = Tightener::open(&t.d.tightening).unwrap();
    let cur = t.rt.policy_of("c1").unwrap();
    let next = with_grant(cur, "work", |g| g.access = Access::ReadOnly);
    let r = tn.tighten(&t.rt, &[], req("t1", "c1", next)).unwrap();
    let Completion::Pending { residual } = &r.outcome else {
        panic!("{r:?}");
    };
    assert!(
        residual
            .iter()
            .any(|x| matches!(x, Residual::Scope { id, .. } if id == "c1")),
        "{residual:?}"
    );
    let v = tn.view(&t.rt, "c1");
    assert_eq!(
        v.effective.unwrap().grants[1].access,
        Access::ReadWrite,
        "the old policy holds"
    );
    assert!(v.fenced);
    assert_eq!(t.rt.tree().state("c1"), Some(State::Closing));
    sees.store(true, Ordering::SeqCst);
    let done = tn.retry(&t.rt, &[]).unwrap();
    assert!(done[0].committed(), "{done:?}");
    assert!(!alive(&t.rt, "c1") && !alive(&t.rt, "g1"));
    assert_eq!(tn.view(&t.rt, "c1").effective.unwrap().version, 2);
    t.rt.cancel("root").unwrap();
}

struct Blind {
    inner: IdentitySubtree,
    sees: Arc<AtomicBool>,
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

// ---- the defeat runs ----------------------------------------------------------------------------------------

#[cfg(debug_assertions)]
mod defeat {
    use super::*;
    use fastenv::ns::nest::tighten::Defeat;

    /// What a descendant still holds after the delegation of c1's `work` is tightened away.
    fn delegation_run(defeat: Defeat) -> (bool, bool, Completion, u64) {
        let t = tree();
        let tn = Tightener::open(&t.d.tightening).unwrap();
        tn.set_defeat(defeat);
        let cur = t.rt.policy_of("c1").unwrap();
        let next = with_grant(cur, "work", |g| g.delegable = false);
        let r = tn.tighten(&t.rt, &[], req("t1", "c1", next)).unwrap();
        let g1_alive = alive(&t.rt, "g1");
        let g1_delegable =
            t.rt.policy_of("g1")
                .is_some_and(|p| p.grants.iter().any(|g| g.name == "work" && g.delegable));
        let effective = tn.view(&t.rt, "c1").effective.unwrap().version;
        kill_recorded(&t.rt);
        (g1_alive, g1_delegable, r.outcome, effective)
    }

    #[test]
    fn defeat_acknowledging_the_new_policy_before_enforcement_leaves_a_descendant_with_forbidden_authority(
    ) {
        // Undefeated: the holder is gone before the policy is acknowledged.
        let (alive_g1, delegable, outcome, version) = delegation_run(Defeat::None);
        assert_eq!(outcome, Completion::Committed);
        assert_eq!(version, 2);
        assert!(!alive_g1 && !delegable);
        // Defeated: the policy is acknowledged as committed, and the descendant still runs holding a
        // delegable grant the committed parent policy forbids.
        let (alive_g1, delegable, outcome, version) = delegation_run(Defeat::AckBeforeEnforcement);
        assert_eq!(
            outcome,
            Completion::Committed,
            "the defeated run acknowledges"
        );
        assert_eq!(version, 2, "and advertises the narrower policy");
        assert!(alive_g1, "yet g1 still runs");
        assert!(delegable, "holding the delegation c1 no longer has");
    }

    #[test]
    fn defeat_acknowledging_before_enforcement_leaves_ceilings_wider_than_the_committed_parent() {
        for (defeat, want) in [(Defeat::None, B3), (Defeat::AckBeforeEnforcement, B2)] {
            let t = tree();
            let tn = Tightener::open(&t.d.tightening).unwrap();
            tn.set_defeat(defeat);
            let cur = t.rt.policy_of("root").unwrap();
            let r = tn
                .tighten(&t.rt, &[], req("t1", "root", with_bounds(cur, B3)))
                .unwrap();
            assert!(r.committed());
            assert_eq!(limits_of(&t.rt, "c1"), want, "{defeat:?}");
            kill_recorded(&t.rt);
        }
    }

    /// A plane that, at the moment mediated authority is withdrawn (after the plan was made), tries to
    /// admit a new scope under the scope being tightened, at the tree where admission is decided.
    struct Racer<'a> {
        rt: &'a NestRuntime,
        outcome: Mutex<Option<Result<(), String>>>,
    }

    impl Plane for Racer<'_> {
        fn name(&self) -> &'static str {
            "racer"
        }
        fn fence(&self, _: &Narrowing) -> Result<(), String> {
            Ok(())
        }
        fn enforce(&self, _: &Narrowing) -> Result<(), String> {
            let r = self
                .rt
                .tree()
                .reserve("late", Some("c1"), 4)
                .and_then(|res| self.rt.tree().activate(res, || Ok(())))
                .map_err(|e| e.to_string());
            *self.outcome.lock().unwrap() = Some(r);
            Ok(())
        }
        fn residual(&self, _: &Narrowing) -> Result<Vec<String>, String> {
            Ok(vec![])
        }
        fn not_claimed(&self, _: &Narrowing) -> Vec<String> {
            vec![]
        }
        fn release(&self, _: &Narrowing) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn defeat_dropping_the_fence_lets_a_scope_be_admitted_mid_transaction_that_the_transaction_never_sees(
    ) {
        for (defeat, admitted) in [(Defeat::None, false), (Defeat::DropFence, true)] {
            let t = tree();
            let tn = Tightener::open(&t.d.tightening).unwrap();
            tn.set_defeat(defeat);
            let racer = Racer {
                rt: &t.rt,
                outcome: Mutex::new(None),
            };
            let cur = t.rt.policy_of("c1").unwrap();
            let next = with_grant(cur, "work", |g| g.delegable = false);
            let r = tn.tighten(&t.rt, &[&racer], req("t1", "c1", next)).unwrap();
            let got = racer.outcome.lock().unwrap().clone().unwrap();
            assert_eq!(got.is_ok(), admitted, "{defeat:?}: {got:?} / {r:?}");
            if admitted {
                // The scope sits Active under c1 after the transaction acknowledged: it was never in
                // the inventory, so it was never narrowed, ended or observed.
                assert_eq!(t.rt.tree().state("late"), Some(State::Active));
                assert!(!r.terminated.contains(&"late".to_owned()));
                assert!(!r.narrowed.contains(&"late".to_owned()));
                assert!(r.committed(), "and the transaction still acknowledges");
            } else {
                assert!(got.unwrap_err().contains("fenced"), "{r:?}");
                assert!(
                    t.rt.tree().node("late").is_none()
                        || t.rt.tree().state("late") != Some(State::Active)
                );
            }
            kill_recorded(&t.rt);
        }
    }
}

// ---- kill at every durable boundary ----------------------------------------------------------------------------

/// Run by the kill tests as a child process of this test binary. It builds the tree over the directory
/// in FASTENV_TIGHTEN_DIR, tightens, and SIGKILLs itself at the boundary named in FASTENV_TIGHTEN_KILL_AT.
#[test]
fn tighten_helper() {
    let Ok(base) = std::env::var("FASTENV_TIGHTEN_DIR") else {
        return;
    };
    let base = PathBuf::from(base);
    let scenario = std::env::var("FASTENV_TIGHTEN_SCENARIO").unwrap();
    let kill_at = std::env::var("FASTENV_TIGHTEN_KILL_AT").unwrap_or_default();
    let d = dirs_in(base.clone(), None);
    let calls = Arc::new(AtomicUsize::new(0));
    let rt = open_rt(&d, Box::new(LimitCgroups), identity_subtree());
    let root = start_root(&d, &rt, &calls);
    populate(&d, &rt, &root);
    let tn = Tightener::open(&d.tightening).unwrap();
    #[cfg(debug_assertions)]
    if std::env::var("FASTENV_TIGHTEN_DEFEAT").as_deref() == Ok("drop-fence") {
        tn.set_defeat(fastenv::ns::nest::tighten::Defeat::DropFence);
    }
    let log = base.join("boundaries.txt");
    tn.set_boundary_hook(move |b| {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        writeln!(f, "{b}").unwrap();
        f.sync_all().unwrap();
        if b == kill_at {
            // SAFETY: this process kills itself, as a daemon crash would.
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
        }
    });
    let cur = rt.policy_of("root").unwrap();
    let next = match scenario.as_str() {
        "resource" => with_bounds(cur, B3),
        "delegation" => with_grant(cur, "work", |g| g.delegable = false),
        other => panic!("scenario {other}"),
    };
    let r = tn.tighten(&rt, &[], req("t1", "root", next)).unwrap();
    std::fs::write(base.join("outcome.txt"), format!("{:?}", r.outcome)).unwrap();
}

fn run_helper(
    base: &Path,
    scenario: &str,
    kill_at: &str,
    defeat: &str,
) -> std::process::ExitStatus {
    let exe = std::env::current_exe().unwrap();
    Command::new(exe)
        .args([
            "--exact",
            "tighten_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FASTENV_TIGHTEN_DIR", base)
        .env("FASTENV_TIGHTEN_SCENARIO", scenario)
        .env("FASTENV_TIGHTEN_KILL_AT", kill_at)
        .env("FASTENV_TIGHTEN_DEFEAT", defeat)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
}

fn reopen(base: &Path) -> (Dirs, NestRuntime, Tightener) {
    let d = dirs_in(base.to_path_buf(), None);
    let rt = open_rt(&d, Box::new(LimitCgroups), identity_subtree());
    let tn = Tightener::open(&d.tightening).unwrap();
    (d, rt, tn)
}

fn boundaries_of(base: &Path) -> Vec<String> {
    std::fs::read_to_string(base.join("boundaries.txt"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn kill_at_every_boundary(scenario: &str) {
    // A complete run names every durable boundary in order.
    let probe = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(probe.path()).unwrap();
    let status = run_helper(&base, scenario, "", "");
    assert!(status.success(), "the unkilled helper finishes: {status:?}");
    let all = boundaries_of(&base);
    assert!(all.len() >= 8, "{all:?}");
    assert_eq!(all.first().map(String::as_str), Some("begun"));
    assert_eq!(all.last().map(String::as_str), Some("released"));
    {
        let (_d, rt, _tn) = reopen(&base);
        kill_recorded(&rt);
    }
    let new_bounds = B3;
    for kill_at in &all {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let status = run_helper(&base, scenario, kill_at, "");
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(libc::SIGKILL),
            "the controller really died at {kill_at}: {status:?}"
        );
        assert_eq!(boundaries_of(&base).last(), Some(kill_at));
        let (_d, rt, tn) = reopen(&base);
        let ids = ["root", "c1", "g1", "c2"];
        let committed_boundary = matches!(kill_at.as_str(), "committed" | "released");
        let v = tn.view(&rt, "root");
        // The actual subtree before recovery: every process is still running, because nothing is
        // adopted and nothing has been ended by a daemon that is gone, except what the transaction had
        // already ended before the kill.
        let running: Vec<&str> = ids.iter().copied().filter(|i| alive(&rt, i)).collect();
        // Effective policy and pending state, from the journals alone.
        if committed_boundary {
            assert_eq!(v.effective.as_ref().unwrap().version, 2, "{kill_at}");
        } else {
            assert_eq!(
                v.effective.as_ref().map(|p| p.version),
                Some(1),
                "{kill_at}: no narrower policy is advertised before it is committed"
            );
            assert_eq!(
                v.requested.as_ref().map(|p| p.version),
                Some(2),
                "{kill_at}"
            );
            assert_eq!(v.pending_txn.as_deref(), Some("t1"), "{kill_at}");
        }
        // The fence is the tree's, durable: it is up from the boundary that wrote it until `released`.
        let fence_written = !matches!(kill_at.as_str(), "begun");
        let fence_lifted = kill_at == "released";
        assert_eq!(
            rt.tree().policy_fence_of("root").is_some(),
            fence_written && !fence_lifted,
            "{kill_at}: fence"
        );
        if fence_written && !fence_lifted {
            let late = rt.tree().reserve("late", Some("c1"), 4);
            assert!(
                matches!(
                    late,
                    Err(TreeRefusal::PolicyFenced { .. } | TreeRefusal::ParentNotActive { .. })
                ),
                "{kill_at}: nothing is admitted under the fenced subtree: {late:?}"
            );
        }
        // No false success: if the narrower policy is advertised, no live scope exceeds it.
        if v.effective.as_ref().map(|p| p.version) == Some(2) {
            for id in ids {
                if running.contains(&id) {
                    if let Some(n) = rt.tree().node(id).and_then(|n| n.cgroup) {
                        if scenario == "resource" && id != "root" {
                            let l = cgroups::read_limits(&n).unwrap();
                            assert!(
                                l.pids <= new_bounds.pids && l.memory_bytes <= new_bounds.memory_bytes,
                                "{kill_at}: {id} runs with ceilings {l:?} outside the committed {new_bounds:?}"
                            );
                        }
                    }
                    assert!(
                        scenario != "delegation" || !matches!(id, "c1" | "g1" | "c2"),
                        "{kill_at}: {id} runs holding a delegation the committed parent no longer has"
                    );
                }
            }
        }
        // Recovery: re-fence first, end every open scope, then commit only what is observed.
        let reports = tn.recover(&rt, &[]).unwrap();
        for r in &reports {
            assert!(r.committed(), "{kill_at}: {r:?}");
        }
        for id in ids {
            assert!(!alive(&rt, id), "{kill_at}: {id} is gone after recovery");
        }
        let v = tn.view(&rt, "root");
        assert_eq!(v.effective.unwrap().version, 2, "{kill_at}");
        assert!(!v.fenced && v.pending_txn.is_none(), "{kill_at}");
        assert!(tn.unresolved().is_empty(), "{kill_at}");
        assert!(rt.inventory().clean(), "{kill_at}: {:?}", rt.inventory());
        kill_recorded(&rt);
        drop(running);
    }
}

#[test]
fn killing_the_controller_at_every_durable_boundary_of_a_resource_tightening_keeps_the_fence_and_never_overstates(
) {
    kill_at_every_boundary("resource");
}

#[test]
fn killing_the_controller_at_every_durable_boundary_of_a_delegation_tightening_keeps_the_fence_and_never_overstates(
) {
    kill_at_every_boundary("delegation");
}

#[test]
fn a_restart_with_a_scope_that_cannot_be_observed_ended_keeps_the_fence_and_names_the_residual() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    // Kill after the fence and before anything is enforced.
    let status = run_helper(&base, "delegation", "fenced", "");
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    let sees = Arc::new(AtomicBool::new(false));
    let mut inner = IdentitySubtree::new().unwrap();
    inner.settle = Duration::from_secs(5);
    let d = dirs_in(base.clone(), None);
    let rt = open_rt(
        &d,
        Box::new(LimitCgroups),
        Box::new(Blind {
            inner,
            sees: sees.clone(),
        }),
    );
    let tn = Tightener::open(&d.tightening).unwrap();
    let reports = tn.recover(&rt, &[]).unwrap();
    let Completion::Pending { residual } = &reports[0].outcome else {
        panic!("the observer is down, so nothing may be called enforced: {reports:?}");
    };
    assert!(!residual.is_empty());
    let v = tn.view(&rt, "root");
    assert_eq!(
        v.effective.unwrap().version,
        1,
        "the narrower policy is not committed"
    );
    assert!(v.fenced, "the fence survives the restart");
    assert_eq!(v.pending_txn.as_deref(), Some("t1"));
    assert!(
        !v.residual.is_empty(),
        "the residual authority is exposed: {:?}",
        v.residual
    );
    // The observer comes back: the same journal finishes the same transaction.
    sees.store(true, Ordering::SeqCst);
    let done = tn.recover(&rt, &[]).unwrap();
    assert!(done[0].committed(), "{done:?}");
    assert!(!tn.view(&rt, "root").fenced);
    kill_recorded(&rt);
}

#[cfg(debug_assertions)]
#[test]
fn defeat_a_dropped_fence_leaves_admission_open_after_a_crash() {
    for (defeat, fenced) in [("", true), ("drop-fence", false)] {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        run_helper(&base, "delegation", "fenced", defeat);
        let (_d, rt, tn) = reopen(&base);
        assert_eq!(
            tn.unresolved(),
            ["t1"],
            "the transaction is pending either way"
        );
        let late = rt.tree().reserve("late", Some("c1"), 4);
        if fenced {
            assert!(
                matches!(late, Err(TreeRefusal::PolicyFenced { .. })),
                "{late:?}"
            );
        } else {
            // The persisted fence is gone: a descendant can be reserved under the scope being
            // tightened while its transaction is pending.
            assert!(late.is_ok(), "{late:?}");
        }
        kill_recorded(&rt);
    }
}

// ---- grant tier -----------------------------------------------------------------------------------------------

const GRANT_PATH: &str = "/usr/local/libexec/fastenv/fastenv-ns";
const GRANT_REASON: &str =
    "FASTENV_HOST_GRANT=1 and a root-installed fastenv-ns that lists nest-scope are required";

struct CgGuard(PathBuf);

impl Drop for CgGuard {
    fn drop(&mut self) {
        let _ = cgroups::kill_subtree(&self.0);
        cgroups::settle(&self.0, Duration::from_secs(5));
        let _ = cgroups::remove_subtree(&self.0);
    }
}

/// Tighten the ceilings of a real root scope with real nested children through the installed launcher.
/// The installed launcher may or may not list `nest-narrow`. Either way the transaction must end with
/// every scope either narrowed and read back, or ended and observed empty by the kernel's recursive view.
#[test]
fn grant_host_tightening_a_real_scope_ends_in_narrowed_or_observed_empty() {
    use fastenv::ns::{Bind, RunSpec};
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("grant_host_tightening_a_real_scope_ends_in_narrowed_or_observed_empty: {GRANT_REASON}"));
        return;
    }
    let probe = fastenv::grant::probe();
    assert!(
        probe.is_ok(),
        "FASTENV_HOST_GRANT=1, yet the probe refuses: {}",
        probe.unwrap_err()
    );
    let out = Command::new(GRANT_PATH).arg("features").output().unwrap();
    let features = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.status.success() || !features.split_whitespace().any(|f| f == "nest-scope") {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("grant_host_tightening_a_real_scope_ends_in_narrowed_or_observed_empty: the fastenv-ns installed at {GRANT_PATH} does not list `nest-scope`"));
        return;
    }
    let narrow = features.split_whitespace().any(|f| f == "nest-narrow");
    eprintln!("installed launcher features: {features}(nest-narrow: {narrow})");
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    let Some(delegated) =
        fastenv::run_cgroup::delegation_root(&cgroup, Path::new("/sys/fs/cgroup"))
    else {
        fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), "grant_host_tightening_a_real_scope_ends_in_narrowed_or_observed_empty: this process is not under a delegated user@UID.service cgroup");
        return;
    };
    let need = fastenv::run_cgroup::Limits {
        memory: Some(1),
        pids: Some(1),
        ..Default::default()
    };
    if let Err(e) = fastenv::run_cgroup::check_controllers(&delegated, &need) {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!("grant_host_tightening_a_real_scope_ends_in_narrowed_or_observed_empty: {e}"),
        );
        return;
    }
    for top in ["bin", "sbin", "lib", "lib64"] {
        let p = Path::new("/").join(top);
        if p.exists() && !p.is_symlink() {
            fastenv::conformance::record_skip(env!("CARGO_CRATE_NAME"), &format!("grant_host_tightening_a_real_scope_ends_in_narrowed_or_observed_empty: /{top} is a directory here; this rig builds each root from a merged /usr"));
            return;
        }
    }
    let big = Bounds {
        memory_bytes: 1 << 30,
        pids: 1024,
    };
    let cg = cgroups::create_scope(
        &delegated,
        &format!("fastenv-pt-{}", std::process::id()),
        &big,
    )
    .unwrap();
    let _guard = CgGuard(cg.aggregate.clone());
    let tmp = tempfile::tempdir().unwrap();
    let t = std::fs::canonicalize(tmp.path()).unwrap();
    for dname in ["work", "roots", "scopes"] {
        std::fs::create_dir_all(t.join(dname)).unwrap();
    }
    let mkroot = |dir: &Path| {
        std::fs::create_dir_all(dir).unwrap();
        for top in ["bin", "sbin", "lib", "lib64"] {
            if let Ok(to) = std::fs::read_link(Path::new("/").join(top)) {
                let _ = std::os::unix::fs::symlink(to, dir.join(top));
            }
        }
    };
    let root = t.join("roots/l1");
    mkroot(&root);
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
            grant("work", Path::new("/work"), Access::ReadWrite, true),
            grant("usr", Path::new("/usr"), Access::ReadOnly, true),
            grant("scopes", Path::new("/scopes"), Access::ReadWrite, true),
        ],
    };
    let ro = |s: &Path| Bind {
        source: s.into(),
        target: s.into(),
        read_only: true,
    };
    let spec = RunSpec {
        root,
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
        command: vec!["/bin/sh".into(), "-c".into(), "sleep 300".into()],
        map_user: None,
        barrier: true,
        relay: None,
        pinned_root: false,
    };
    let rt = NestRuntime::open(
        &t.join("journal"),
        Box::new(KernelCgroups),
        Box::new(fastenv::ns::nest::tree::CgroupSubtree {
            settle: Duration::from_secs(20),
        }),
        NestLimits {
            max_depth: 3,
            max_live_scopes: 16,
        },
        EPOCH,
    )
    .unwrap();
    let l1 = rt
        .launch_root(
            "l1",
            Path::new(GRANT_PATH),
            &cg.aggregate,
            &spec,
            policy.clone(),
        )
        .unwrap();
    mkroot(&t.join("scopes/l2"));
    let child = ChildLaunch {
        id: "l2".into(),
        incarnation: uuid(2),
        request: ChildRequest {
            root: "/scopes/l2".into(),
            binds: vec![
                bind(
                    "usr",
                    Path::new("/usr"),
                    Path::new("/usr"),
                    Access::ReadOnly,
                    true,
                ),
                bind(
                    "work",
                    Path::new("/work"),
                    Path::new("/work"),
                    Access::ReadWrite,
                    true,
                ),
            ],
            bounds: Bounds {
                memory_bytes: 64 << 20,
                pids: 32,
            },
            network: Network::PrivateLoopback,
            identity: ChildIdentity { map_user: None },
            capabilities: vec![],
            credentials: vec![],
            nest_depth: 0,
            required: vec![
                Restriction::NoNewPrivs,
                Restriction::EmptyCapabilities,
                Restriction::FilesystemConfinement,
                Restriction::NamespaceDenial,
                Restriction::PrivateLoopbackOnly,
            ],
        },
        command: vec!["/bin/sh".into(), "-c".into(), "sleep 300".into()],
        cwd: "/".into(),
        own_spawner: false,
    };
    let l2 = rt.launch_child(&l1, &intent(1), child).expect("l2 starts");
    let tn = Tightener::open(&t.join("tightening")).unwrap();
    let r = tn
        .tighten(
            &rt,
            &[],
            req(
                "t1",
                "l1",
                with_bounds(
                    policy,
                    Bounds {
                        memory_bytes: 96 << 20,
                        pids: 48,
                    },
                ),
            ),
        )
        .unwrap();
    assert!(r.committed(), "{r:?}");
    // Every scope is either narrowed and read back from the kernel, or ended and observed empty.
    for (id, cgdir) in [
        ("l1", cg.aggregate.join("l1")),
        ("l2", l2.cgroup.aggregate.clone()),
    ] {
        match rt.tree().state(id) {
            Some(State::Closed) => assert_eq!(
                cgroups::observe_subtree(&cgdir),
                SubtreeState::RecursivelyEmpty,
                "{id} ended"
            ),
            Some(State::Active) => {
                let l = cgroups::read_limits(&cgdir).unwrap();
                assert!(l.pids <= 48 || id == "l2", "{id}: {l:?}");
                assert!(l.memory_bytes <= 96 << 20 || id == "l2", "{id}: {l:?}");
            }
            other => panic!("{id} is {other:?}"),
        }
    }
    if !narrow {
        eprintln!("the installed launcher does not list nest-narrow: the transaction ended the scopes (escalation path), in-place narrowing was not exercised");
        assert_eq!(rt.tree().state("l1"), Some(State::Closed));
    }
    assert!(matches!(
        rt.cancel("l1")
            .map(|r| r.outcomes.iter().all(|(_, o)| *o == Outcome::Closed)),
        Ok(true)
    ));
}
