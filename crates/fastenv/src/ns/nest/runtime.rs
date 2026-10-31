// ns/nest/runtime.rs — the host's recursive-containment operation: launch a bounded child scope inside
// a live parent, cancel a subtree, recover after a restart, and audit what is really running.
//
// Canonical docs:
//   - docs/technical/fastenv-nesting.md ("Mandatory contract: authority can only narrow", "Cancellation
//     that follows ownership")
//   - crates/fastenv/docs/prd.md ("native nesting cannot amplify authority")
//   - crates/fastenv/docs/scout/native-containment-findings.md (the mechanism this composes)
//
// Plan: fastenv-recursive-containment
// Intent: one operation that places a child inside the enclosing PID namespace, cgroup and lifetime of an
//         exact parent, with filesystem, network and credential authority rebuilt independently of the
//         request, explicit depth and overhead bounds, and a cancellation that reports success only
//         when the whole subtree is observed empty.
// Approach: composition of the scout's parts, adding no privilege. The caller names a parent by id. The
//           runtime, not the caller, supplies the parent's committed policy (from its own registry), the
//           parent's order channel and the parent's cgroup aggregate, so a request cannot substitute
//           any of them. `admit` is layer 1; the parent's spawner re-checks against the policy it
//           pinned (layer 2) and the kernel applies the ancestor cgroup ceilings (layer 3). A child is
//           reserved against the parent's generation and released inside the tree's critical section,
//           so it is either in the subtree a closure terminates or refused. Nothing reparents a scope:
//           its cgroup path derives from the parent's recorded aggregate and no operation rewrites it.
//           Emptiness is `cgroups::observe_subtree` over every directory, never an immediate
//           `cgroup.procs`. `inventory` re-reads the kernel independently of the `Subtree` the runtime
//           was given, so a lying observer is caught by the audit.
// Status: logic and wiring run at fixture tier in tests/recursive_containment.rs (advisory component
//         evidence). The real-namespace run needs a grant host; see that file for what ran.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::authority::{admit, child_policy, Approval, Bounds, ChildRequest, NestRefusal, Policy};
use super::cgroups::{self, ScopeCgroup};
use super::host::{launch_root, wait_prepared, ChildEnds, Link};
use super::tree::{CloseReport, Identity, NodeView, ScopeTree, State, Subtree, TreeRefusal};
use super::wire::{Reply, SpawnOrder};
use crate::backend::IncarnationId;
use crate::containment::{DescendantIntent, RecursiveContainment, SubtreeState};
use crate::ns::{RunSpec, BARRIER_RELEASE};
use std::collections::BTreeSet;

/// The kernel's limit on nested PID (and user) namespaces. See pid_namespaces(7).
pub const KERNEL_NS_LEVELS: u32 = 32;

/// Explicit bounds on what recursion costs. Both are checked before anything is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NestLimits {
    /// The deepest scope the runtime admits, a root being depth 1.
    pub max_depth: u32,
    /// Scopes the runtime keeps live at once, all trees together. Each live scope costs a PID 1, a
    /// namespace set, two cgroup directories and, with a spawner, one more process and one socket.
    pub max_live_scopes: usize,
}

impl Default for NestLimits {
    fn default() -> NestLimits {
        NestLimits {
            max_depth: 4,
            max_live_scopes: 64,
        }
    }
}

/// How the runtime makes and removes cgroups. The kernel implementation is the production one.
pub trait CgroupDriver: Send + Sync {
    fn create(
        &self,
        parent_aggregate: &Path,
        name: &str,
        bounds: &Bounds,
    ) -> io::Result<ScopeCgroup>;
    fn open_procs(&self, scope: &ScopeCgroup) -> io::Result<File>;
    /// Remove the aggregate and everything below it, deepest first.
    fn remove(&self, aggregate: &Path) -> io::Result<()>;
    /// Lower an existing aggregate's ceilings in place. The default is `Unsupported`: a driver that
    /// cannot do it makes a ceiling reduction unsupported, never silently done.
    fn set_limits(&self, _aggregate: &Path, _bounds: &Bounds) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this cgroup driver cannot change an aggregate's ceilings",
        ))
    }
    /// The ceilings the aggregate holds now, read back. The default is `Unsupported`.
    fn read_limits(&self, _aggregate: &Path) -> io::Result<Bounds> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this cgroup driver cannot read an aggregate's ceilings",
        ))
    }
    /// What the aggregate's whole subtree uses now. The default is `Unsupported`.
    fn read_usage(&self, _aggregate: &Path) -> io::Result<Bounds> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this cgroup driver cannot read an aggregate's usage",
        ))
    }
    /// True when the driver is the kernel's cgroup filesystem, so PID-namespace placement can be read
    /// from `/proc`. A fixture driver says false and the placement check is reported as not observed.
    fn kernel(&self) -> bool;
}

pub struct KernelCgroups;

impl CgroupDriver for KernelCgroups {
    fn create(&self, parent: &Path, name: &str, bounds: &Bounds) -> io::Result<ScopeCgroup> {
        cgroups::create_scope(parent, name, bounds)
    }
    fn open_procs(&self, scope: &ScopeCgroup) -> io::Result<File> {
        cgroups::open_procs(scope)
    }
    fn remove(&self, aggregate: &Path) -> io::Result<()> {
        cgroups::remove_subtree(aggregate)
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
        true
    }
}

/// How the runtime approves a request against a parent's policy. `admit` is the production one. A
/// different function is a controlled-fixture act: it is how the defeat run forges an admitted wider
/// request, and the parent's spawner must still refuse what it returns.
pub type Admission = fn(&Policy, String, ChildRequest) -> Result<Approval, NestRefusal>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchRefusal {
    BadScopeId(String),
    UnknownParent(String),
    /// The parent is not `Active` at the generation it was verified at: admission is closed.
    ParentNotLive(String),
    /// A policy-tightening transaction fences the parent: no launch or delegation proceeds under it.
    PolicyFenced {
        scope: String,
        txn: String,
    },
    WrongIncarnation,
    WrongEpoch,
    /// The intent's `max_depth` is shallower than the deepest level this request may reach.
    BeyondIntent {
        deepest: u32,
        intent_max: u64,
    },
    /// The configured or kernel namespace depth would be passed.
    DepthRefused {
        deepest: u32,
        allowed: u32,
    },
    Overhead {
        live: usize,
        max: usize,
    },
    ParentHasNoSpawner(String),
    Admission(NestRefusal),
    Tree(TreeRefusal),
    Cgroup(String),
    /// The parent's spawner refused the order. The code is the independent layer's.
    Spawner {
        code: String,
        detail: String,
    },
    /// The child never reached its barrier, or was not placed where the contract says.
    NotHeld(String),
    Io(String),
}

impl LaunchRefusal {
    pub fn code(&self) -> String {
        match self {
            LaunchRefusal::BadScopeId(_) => "bad-scope-id".into(),
            LaunchRefusal::UnknownParent(_) => "unknown-parent".into(),
            LaunchRefusal::ParentNotLive(_) => "parent-not-live".into(),
            LaunchRefusal::PolicyFenced { .. } => "policy-fenced".into(),
            LaunchRefusal::WrongIncarnation => "wrong-incarnation".into(),
            LaunchRefusal::WrongEpoch => "wrong-epoch".into(),
            LaunchRefusal::BeyondIntent { .. } => "beyond-intent".into(),
            LaunchRefusal::DepthRefused { .. } => "depth-refused".into(),
            LaunchRefusal::Overhead { .. } => "overhead-refused".into(),
            LaunchRefusal::ParentHasNoSpawner(_) => "parent-has-no-spawner".into(),
            LaunchRefusal::Admission(r) => format!("admission:{}", r.code()),
            LaunchRefusal::Tree(_) => "tree".into(),
            LaunchRefusal::Cgroup(_) => "cgroup".into(),
            LaunchRefusal::Spawner { code, .. } => format!("spawner:{code}"),
            LaunchRefusal::NotHeld(_) => "not-held".into(),
            LaunchRefusal::Io(_) => "io".into(),
        }
    }
}

impl std::fmt::Display for LaunchRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.code())?;
        match self {
            LaunchRefusal::BadScopeId(s)
            | LaunchRefusal::UnknownParent(s)
            | LaunchRefusal::ParentNotLive(s)
            | LaunchRefusal::ParentHasNoSpawner(s)
            | LaunchRefusal::Cgroup(s)
            | LaunchRefusal::NotHeld(s)
            | LaunchRefusal::Io(s) => write!(f, ": {s}"),
            LaunchRefusal::BeyondIntent {
                deepest,
                intent_max,
            } => {
                write!(f, ": level {deepest} is past the intent's {intent_max}")
            }
            LaunchRefusal::DepthRefused { deepest, allowed } => {
                write!(f, ": level {deepest} is past the allowed {allowed}")
            }
            LaunchRefusal::Overhead { live, max } => {
                write!(f, ": {live} scopes are live, the bound is {max}")
            }
            LaunchRefusal::PolicyFenced { scope, txn } => {
                write!(
                    f,
                    ": {scope} is fenced by policy-tightening transaction {txn}"
                )
            }
            LaunchRefusal::Admission(r) => write!(f, ": {r}"),
            LaunchRefusal::Tree(r) => write!(f, ": {r}"),
            LaunchRefusal::Spawner { detail, .. } => write!(f, ": {detail}"),
            _ => Ok(()),
        }
    }
}

impl std::error::Error for LaunchRefusal {}

impl From<TreeRefusal> for LaunchRefusal {
    fn from(r: TreeRefusal) -> LaunchRefusal {
        LaunchRefusal::Tree(r)
    }
}

/// A parent the runtime has checked is `Active` right now. It is a claim on a generation, not
/// authority: the launch checks it again inside the tree's critical section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedParent {
    id: String,
    generation: u64,
    incarnation: String,
}

impl VerifiedParent {
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// What the caller asks for. Nothing in it is authority.
#[derive(Debug, Clone)]
pub struct ChildLaunch {
    /// The scope id, `[A-Za-z0-9_-]+`, unique across the whole tree for ever.
    pub id: String,
    /// The child's incarnation, bound into its approval and its policy.
    pub incarnation: String,
    pub request: ChildRequest,
    pub command: Vec<String>,
    pub cwd: PathBuf,
    /// The child may create children of its own.
    pub own_spawner: bool,
}

/// A child held at its barrier whose claim on the parent is not yet spent (`prepare_child`).
pub struct PreparedChild {
    res: super::tree::Reservation,
    barrier: File,
    scope: Arc<LiveScope>,
    id: String,
    depth: u32,
    cg: ScopeCgroup,
    policy: Policy,
    pid_levels: Option<(usize, usize)>,
}

impl PreparedChild {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn policy(&self) -> &Policy {
        &self.policy
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildScope {
    pub id: String,
    pub depth: u32,
    pub cgroup: ScopeCgroup,
    pub policy: Policy,
    /// PID-namespace nesting read from `/proc`: `Some((parent_level, child_level))` with child =
    /// parent + 1, or `None` when the driver is not the kernel's and nothing was observed.
    pub pid_levels: Option<(usize, usize)>,
}

impl LiveScope {
    fn policy(&self) -> Policy {
        self.policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

struct LiveScope {
    /// The scope's committed effective policy. A policy-tightening commit replaces it.
    policy: Mutex<Policy>,
    /// Child grant name -> the grant of the parent it was resolved beneath. Empty for a root.
    lineage: Vec<(String, String)>,
    /// The scope's spawner understands `Order::Narrow` (launcher feature `nest-narrow`).
    narrowable: AtomicBool,
    cg: ScopeCgroup,
    link: Option<Link>,
    /// The host's ends that must outlive the launch: the status pipe and the released barrier.
    held: Mutex<Vec<File>>,
    process: Mutex<Option<Child>>,
}

pub struct NestRuntime {
    tree: ScopeTree,
    cgroups: Box<dyn CgroupDriver>,
    subtree: Box<dyn Subtree>,
    limits: NestLimits,
    epoch: NonZeroU64,
    admission: Admission,
    timeout: Duration,
    reply_pid_identity: bool,
    narrow_capable: bool,
    scopes: Mutex<BTreeMap<String, Arc<LiveScope>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NarrowError {
    UnknownScope(String),
    Cgroup(String),
    /// The scope has a spawner that does not serve `nest-narrow`: its pinned policy cannot be narrowed.
    SpawnerCannotNarrow(String),
    Spawner(String),
}

impl std::fmt::Display for NarrowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NarrowError::UnknownScope(s) => write!(f, "no live scope {s}"),
            NarrowError::Cgroup(e) => write!(f, "the ceilings were not lowered: {e}"),
            NarrowError::SpawnerCannotNarrow(s) => write!(
                f,
                "scope {s}'s spawner does not list nest-narrow: its pinned policy cannot be narrowed in place"
            ),
            NarrowError::Spawner(e) => write!(f, "the spawner did not narrow: {e}"),
        }
    }
}

impl std::error::Error for NarrowError {}

/// A scope read back from what enforces it. See `NestRuntime::observe_scope`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeObservation {
    pub host_policy: Policy,
    /// `None` when the scope has no spawner. `Some(Err)` when the ping failed.
    pub spawner_version: Option<Result<u64, String>>,
    pub limits: Result<Bounds, String>,
    pub usage: Result<Bounds, String>,
}

/// The number of PID namespace levels `pid` is in, from its `NSpid` line.
pub fn pid_levels(pid: u32) -> io::Result<usize> {
    nspid_levels(&std::fs::read_to_string(format!("/proc/{pid}/status"))?)
}

fn nspid_levels(status: &str) -> io::Result<usize> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("NSpid:"))
        .map(|v| v.split_whitespace().count())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no NSpid line"))
}

fn leaf_pids(leaf: &Path) -> io::Result<Vec<u32>> {
    Ok(std::fs::read_to_string(leaf.join("cgroup.procs"))?
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect())
}

impl NestRuntime {
    /// Open the runtime over the journal in `dir`. Nothing in the journal is adopted: call `recover`.
    /// Refuses limits the kernel's namespace depth cannot honour from this process's own depth.
    pub fn open(
        dir: &Path,
        cgroups: Box<dyn CgroupDriver>,
        subtree: Box<dyn Subtree>,
        limits: NestLimits,
        epoch: NonZeroU64,
    ) -> Result<NestRuntime, LaunchRefusal> {
        if limits.max_depth == 0 || limits.max_live_scopes == 0 {
            return Err(LaunchRefusal::DepthRefused {
                deepest: limits.max_depth,
                allowed: 0,
            });
        }
        let host = pid_levels(std::process::id()).map_err(|e| LaunchRefusal::Io(e.to_string()))?;
        let allowed = KERNEL_NS_LEVELS.saturating_sub(host as u32);
        if limits.max_depth > allowed {
            return Err(LaunchRefusal::DepthRefused {
                deepest: limits.max_depth,
                allowed,
            });
        }
        let tree = ScopeTree::open(dir).map_err(|e| LaunchRefusal::Io(e.to_string()))?;
        Ok(NestRuntime {
            tree,
            cgroups,
            subtree,
            limits,
            epoch,
            admission: admit,
            timeout: Duration::from_secs(10),
            reply_pid_identity: false,
            narrow_capable: false,
            scopes: Mutex::new(BTreeMap::new()),
        })
    }

    /// Replace layer 1. A controlled-fixture act; see `Admission`.
    pub fn with_admission(mut self, admission: Admission) -> NestRuntime {
        self.admission = admission;
        self
    }

    /// Record the pid a spawner replies with as the scope's process identity. Valid only where no PID
    /// namespace separates the spawner from the host, so it is a fixture-tier setting.
    pub fn with_reply_pid_identity(mut self) -> NestRuntime {
        self.reply_pid_identity = true;
        self
    }

    /// Say that root scopes adopted through `adopt_root` serve `Order::Narrow`. A fixture-tier setting:
    /// scopes through `launch_root` read the launcher's `features` instead.
    pub fn with_spawner_narrowing(mut self) -> NestRuntime {
        self.narrow_capable = true;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> NestRuntime {
        self.timeout = timeout;
        self
    }

    /// The controller epoch intents are checked against.
    pub fn epoch(&self) -> NonZeroU64 {
        self.epoch
    }

    pub fn tree(&self) -> &ScopeTree {
        &self.tree
    }

    fn scopes(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Arc<LiveScope>>> {
        self.scopes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Check that `id` is a registered scope and `Active`, and hold its generation.
    pub fn verify_parent(&self, id: &str) -> Result<VerifiedParent, LaunchRefusal> {
        let scope = self
            .scopes()
            .get(id)
            .cloned()
            .ok_or_else(|| LaunchRefusal::UnknownParent(id.to_owned()))?;
        let node = self
            .tree
            .node(id)
            .ok_or_else(|| LaunchRefusal::UnknownParent(id.to_owned()))?;
        if node.state != State::Active {
            return Err(LaunchRefusal::ParentNotLive(format!(
                "{id} is {:?}",
                node.state
            )));
        }
        Ok(VerifiedParent {
            id: id.to_owned(),
            generation: node.generation,
            incarnation: scope.policy().incarnation.clone(),
        })
    }

    /// Launch a root scope through the launcher at `launcher`, with a cgroup made under `cg_root`.
    pub fn launch_root(
        &self,
        id: &str,
        launcher: &Path,
        cg_root: &Path,
        spec: &RunSpec,
        policy: Policy,
    ) -> Result<VerifiedParent, LaunchRefusal> {
        check_id(id)?;
        if policy.depth != 1 || policy.max_depth > self.limits.max_depth {
            return Err(LaunchRefusal::DepthRefused {
                deepest: policy.max_depth,
                allowed: self.limits.max_depth,
            });
        }
        self.check_overhead()?;
        let cg = self
            .cgroups
            .create(cg_root, id, &policy.bounds)
            .map_err(|e| LaunchRefusal::Cgroup(e.to_string()))?;
        let mut spec = spec.clone();
        spec.cgroup = Some(cg.leaf.clone());
        let (child, ends) = launch_root(launcher, &spec, &policy, self.timeout)
            .map_err(|e| LaunchRefusal::NotHeld(e.to_string()))?;
        let v = self.adopt_root(id, policy, cg, ends, Some(child))?;
        let narrow = std::process::Command::new(launcher)
            .arg("features")
            .output()
            .is_ok_and(|o| {
                o.status.success()
                    && String::from_utf8_lossy(&o.stdout)
                        .split_whitespace()
                        .any(|f| f == "nest-narrow")
            });
        if let Some(s) = self.scopes().get(id) {
            s.narrowable.store(narrow, Ordering::SeqCst);
        }
        Ok(v)
    }

    /// Register a root scope someone already launched and hold at its barrier, then activate it. The
    /// fixture tier uses this with a spawner served in a thread.
    pub fn adopt_root(
        &self,
        id: &str,
        policy: Policy,
        cg: ScopeCgroup,
        mut ends: ChildEnds,
        process: Option<Child>,
    ) -> Result<VerifiedParent, LaunchRefusal> {
        check_id(id)?;
        if policy.depth != 1 || policy.max_depth > self.limits.max_depth {
            return Err(LaunchRefusal::DepthRefused {
                deepest: policy.max_depth,
                allowed: self.limits.max_depth,
            });
        }
        let res = self.tree.reserve(id, None, self.limits.max_depth)?;
        if let Some(c) = &process {
            if let Ok(Some(identity)) = Identity::observe(c.id()) {
                self.tree.bind_identity(&res, identity)?;
            }
        }
        self.tree.bind_cgroup(&res, cg.aggregate.clone())?;
        let incarnation = policy.incarnation.clone();
        let barrier = std::mem::replace(&mut ends.barrier, File::open("/dev/null").unwrap());
        let scope = Arc::new(LiveScope {
            policy: Mutex::new(policy),
            lineage: Vec::new(),
            narrowable: AtomicBool::new(self.narrow_capable),
            cg,
            link: ends.order.take(),
            held: Mutex::new(vec![ends.status]),
            process: Mutex::new(process),
        });
        self.scopes().insert(id.to_owned(), scope.clone());
        let released = self
            .tree
            .activate(res, || (&barrier).write_all(&[BARRIER_RELEASE]));
        if let Err(e) = released {
            self.scopes().remove(id);
            return Err(e.into());
        }
        scope
            .held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(barrier);
        let node = self.tree.node(id).expect("just activated");
        Ok(VerifiedParent {
            id: id.to_owned(),
            generation: node.generation,
            incarnation,
        })
    }

    fn check_overhead(&self) -> Result<(), LaunchRefusal> {
        let live = self.scopes().len();
        if live >= self.limits.max_live_scopes {
            return Err(LaunchRefusal::Overhead {
                live,
                max: self.limits.max_live_scopes,
            });
        }
        Ok(())
    }

    /// Create a child scope inside `parent`, held at its barrier, then release it. See the module
    /// comment for what is checked and by which layer.
    pub fn launch_child(
        &self,
        parent: &VerifiedParent,
        intent: &DescendantIntent,
        launch: ChildLaunch,
    ) -> Result<ChildScope, LaunchRefusal> {
        let prepared = self.prepare_child(parent, intent, launch)?;
        self.activate_child(prepared)
    }

    /// The first half of `launch_child`: every check, the reservation, the cgroup and the order to the
    /// parent's spawner, ending with the child held at its barrier. Nothing of the child runs. The
    /// returned claim is spent by `activate_child` or `cancel_child`. The served `nest_prepare` frame
    /// is this call.
    pub fn prepare_child(
        &self,
        parent: &VerifiedParent,
        intent: &DescendantIntent,
        launch: ChildLaunch,
    ) -> Result<PreparedChild, LaunchRefusal> {
        self.prepare_child_with(parent, intent, launch, self.admission)
    }

    /// `prepare_child` with another layer 1. A controlled-fixture act (see `Admission`): the served
    /// frames' defeat run uses it to show the parent's own spawner and the binding checks are what
    /// hold when layer 1 trusts the request.
    pub fn prepare_child_with(
        &self,
        parent: &VerifiedParent,
        intent: &DescendantIntent,
        launch: ChildLaunch,
        admission: Admission,
    ) -> Result<PreparedChild, LaunchRefusal> {
        check_id(&launch.id)?;
        let ps = self
            .scopes()
            .get(&parent.id)
            .cloned()
            .ok_or_else(|| LaunchRefusal::UnknownParent(parent.id.clone()))?;
        let parent_policy = ps.policy();
        if let Some(txn) = self.tree.policy_fence_of(&parent.id) {
            return Err(LaunchRefusal::PolicyFenced {
                scope: parent.id.clone(),
                txn,
            });
        }
        if intent.parent_incarnation.as_str() != parent_policy.incarnation
            || parent.incarnation != parent_policy.incarnation
        {
            return Err(LaunchRefusal::WrongIncarnation);
        }
        if intent.controller_epoch != self.epoch {
            return Err(LaunchRefusal::WrongEpoch);
        }
        let node = self
            .tree
            .node(&parent.id)
            .ok_or_else(|| LaunchRefusal::UnknownParent(parent.id.clone()))?;
        if node.state != State::Active || node.generation != parent.generation {
            return Err(LaunchRefusal::ParentNotLive(format!(
                "{} is {:?} at generation {}, verified at {}",
                parent.id, node.state, node.generation, parent.generation
            )));
        }
        let depth = parent_policy.depth + 1;
        let deepest = depth.saturating_add(launch.request.nest_depth);
        if u64::from(deepest) > intent.max_depth.get() {
            return Err(LaunchRefusal::BeyondIntent {
                deepest,
                intent_max: intent.max_depth.get(),
            });
        }
        if deepest > self.limits.max_depth {
            return Err(LaunchRefusal::DepthRefused {
                deepest,
                allowed: self.limits.max_depth,
            });
        }
        self.check_overhead()?;
        let Some(link) = ps.link.as_ref() else {
            return Err(LaunchRefusal::ParentHasNoSpawner(parent.id.clone()));
        };
        // Layer 1, against the policy the runtime holds for the parent. The caller cannot supply one.
        let approval = admission(
            &parent_policy,
            launch.incarnation.clone(),
            launch.request.clone(),
        )
        .map_err(LaunchRefusal::Admission)?;
        let res = self
            .tree
            .reserve(&launch.id, Some(&parent.id), self.limits.max_depth)?;
        // The cgroup path derives from the parent's recorded aggregate.
        let cg = match self
            .cgroups
            .create(&ps.cg.aggregate, &launch.id, &approval.request.bounds)
        {
            Ok(cg) => cg,
            Err(e) => {
                let _ = self.tree.cancel(res);
                return Err(LaunchRefusal::Cgroup(e.to_string()));
            }
        };
        if let Err(e) = self.tree.bind_cgroup(&res, cg.aggregate.clone()) {
            let _ = self.tree.cancel(res);
            return Err(e.into());
        }
        let procs = match self.cgroups.open_procs(&cg) {
            Ok(p) => p,
            Err(e) => {
                let _ = self.tree.cancel(res);
                return Err(LaunchRefusal::Cgroup(e.to_string()));
            }
        };
        let policy = child_policy(&parent_policy, &approval);
        let lineage = super::authority::source_grants(&parent_policy, &approval.request);
        let order = SpawnOrder {
            scope: launch.id.clone(),
            approval,
            command: launch.command.clone(),
            cwd: launch.cwd.clone(),
            own_spawner: launch.own_spawner,
        };
        let (reply, ends) = match link.spawn(order, &procs, self.timeout) {
            Ok(x) => x,
            Err(e) => {
                let _ = self.tree.cancel(res);
                return Err(LaunchRefusal::Io(e.to_string()));
            }
        };
        let (Some(mut ends), Reply::Spawned { pid, .. }) = (ends, reply.clone()) else {
            let _ = self.tree.cancel(res);
            let _ = self.cgroups.remove(&cg.aggregate);
            return Err(match reply {
                Reply::Refused { code, detail, .. } => LaunchRefusal::Spawner { code, detail },
                other => LaunchRefusal::Io(format!("unexpected reply {other:?}")),
            });
        };
        if let Err(why) = wait_prepared(&mut ends, self.timeout) {
            let _ = self.tree.cancel(res);
            return Err(LaunchRefusal::NotHeld(why));
        }
        if self.reply_pid_identity {
            if let Ok(Some(identity)) = Identity::observe(pid as u32) {
                self.tree.bind_identity(&res, identity)?;
            }
        }
        let pid_levels = match self.observe_placement(&ps, &cg) {
            Ok(l) => l,
            Err(why) => {
                let _ = self.tree.cancel(res);
                return Err(LaunchRefusal::NotHeld(why));
            }
        };
        let barrier = std::mem::replace(&mut ends.barrier, File::open("/dev/null").unwrap());
        let scope = Arc::new(LiveScope {
            policy: Mutex::new(policy.clone()),
            lineage,
            narrowable: AtomicBool::new(ps.narrowable.load(Ordering::SeqCst)),
            cg: cg.clone(),
            link: ends.order.take(),
            held: Mutex::new(vec![ends.status]),
            process: Mutex::new(None),
        });
        self.scopes().insert(launch.id.clone(), scope.clone());
        Ok(PreparedChild {
            res,
            barrier,
            scope,
            id: launch.id,
            depth,
            cg,
            policy,
            pid_levels,
        })
    }

    /// The second half of `launch_child`: release the held child inside the tree's critical section.
    /// A parent that closed, a fence, or a failed release spends the claim and the child never runs.
    pub fn activate_child(&self, p: PreparedChild) -> Result<ChildScope, LaunchRefusal> {
        let PreparedChild {
            res,
            barrier,
            scope,
            id,
            depth,
            cg,
            policy,
            pid_levels,
        } = p;
        let released = self
            .tree
            .activate(res, || (&barrier).write_all(&[BARRIER_RELEASE]));
        if let Err(e) = released {
            self.scopes().remove(&id);
            return Err(e.into());
        }
        scope
            .held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(barrier);
        Ok(ChildScope {
            id,
            depth,
            cgroup: cg,
            policy,
            pid_levels,
        })
    }

    /// Give up a prepared child. Its barrier is never released: the held ends drop with it.
    pub fn cancel_child(&self, p: PreparedChild) -> Result<(), TreeRefusal> {
        let PreparedChild {
            res, scope, id, cg, ..
        } = p;
        self.scopes().remove(&id);
        drop(scope);
        let r = self.tree.cancel(res);
        let _ = self.cgroups.remove(&cg.aggregate);
        r
    }

    /// With the kernel's cgroups: the held child's processes are in its leaf, in a PID namespace
    /// exactly one level below the parent's processes. Anything else is not the contract.
    fn observe_placement(
        &self,
        parent: &LiveScope,
        child: &ScopeCgroup,
    ) -> Result<Option<(usize, usize)>, String> {
        if !self.cgroups.kernel() {
            return Ok(None);
        }
        let parent_pids = leaf_pids(&parent.cg.leaf).map_err(|e| e.to_string())?;
        let parent_level = parent_pids
            .iter()
            .filter_map(|p| pid_levels(*p).ok())
            .max()
            .ok_or("the parent's leaf holds no observable process")?;
        let child_pids = leaf_pids(&child.leaf).map_err(|e| e.to_string())?;
        let levels: Vec<usize> = child_pids
            .iter()
            .filter_map(|p| pid_levels(*p).ok())
            .collect();
        if levels.is_empty() {
            return Err("the child's leaf holds no observable process: it was not placed".into());
        }
        let deepest = *levels.iter().max().unwrap();
        // The launcher's own setup process may sit in the leaf at a shallower level, so the scope's
        // namespace is the deepest level present on both sides.
        if deepest != parent_level + 1 {
            return Err(format!(
                "the child's PID namespace is level {deepest}, the parent's {parent_level}: not exactly one level inside it"
            ));
        }
        Ok(Some((parent_level, deepest)))
    }

    // ---- what the policy-tightening transaction (`tighten`) reads and changes -----------------------

    /// The committed effective policy the runtime holds for a live scope.
    pub fn policy_of(&self, id: &str) -> Option<Policy> {
        self.scopes().get(id).map(|s| s.policy())
    }

    /// The processes of a live scope as the kernel's cgroup files list them, read at call time: its own
    /// leaf (`immediate`) and every process in a cgroup below its aggregate except that leaf
    /// (`descendants`). A directory that cannot be read is an error, never an empty answer.
    pub fn scope_processes(&self, id: &str) -> Option<io::Result<(Vec<u32>, Vec<u32>)>> {
        let scope = self.scopes().get(id).cloned()?;
        Some((|| {
            let immediate = leaf_pids(&scope.cg.leaf)?;
            let mut descendants = Vec::new();
            let mut stack = vec![scope.cg.aggregate.clone()];
            while let Some(dir) = stack.pop() {
                for e in std::fs::read_dir(&dir)? {
                    let path = e?.path();
                    if path.is_dir() && path != scope.cg.leaf {
                        descendants.extend(leaf_pids(&path)?);
                        stack.push(path);
                    }
                }
            }
            descendants.sort_unstable();
            descendants.dedup();
            Ok((immediate, descendants))
        })())
    }

    /// Child grant name -> the parent grant it was resolved beneath, for a live scope.
    pub fn lineage_of(&self, id: &str) -> Option<Vec<(String, String)>> {
        self.scopes().get(id).map(|s| s.lineage.clone())
    }

    /// The scope ids the runtime holds live, in id order.
    pub fn live_scope_ids(&self) -> Vec<String> {
        self.scopes().keys().cloned().collect()
    }

    /// Whether a live scope has a spawner, and whether that spawner can be narrowed in place.
    pub fn spawner_of(&self, id: &str) -> Option<(bool, bool)> {
        self.scopes()
            .get(id)
            .map(|s| (s.link.is_some(), s.narrowable.load(Ordering::SeqCst)))
    }

    /// Narrow a live scope in place: its cgroup ceilings, then its spawner's pinned policy, then the
    /// host's committed policy. Any step that cannot be done is an error and the later steps are not
    /// taken. `next` must be strictly narrower (the spawner and `Policy` checks refuse otherwise).
    pub fn narrow_scope(&self, id: &str, next: Policy) -> Result<(), NarrowError> {
        let scope = self
            .scopes()
            .get(id)
            .cloned()
            .ok_or_else(|| NarrowError::UnknownScope(id.to_owned()))?;
        let cur = scope.policy();
        if next.bounds != cur.bounds {
            self.cgroups
                .set_limits(&scope.cg.aggregate, &next.bounds)
                .map_err(|e| NarrowError::Cgroup(e.to_string()))?;
        }
        if let Some(link) = scope.link.as_ref() {
            if !scope.narrowable.load(Ordering::SeqCst) {
                return Err(NarrowError::SpawnerCannotNarrow(id.to_owned()));
            }
            match link
                .narrow(next.clone(), self.timeout)
                .map_err(|e| NarrowError::Spawner(e.to_string()))?
            {
                Ok(v) if v == next.version => {}
                Ok(v) => {
                    return Err(NarrowError::Spawner(format!(
                        "the spawner pins version {v}, expected {}",
                        next.version
                    )))
                }
                Err(why) => return Err(NarrowError::Spawner(why)),
            }
        }
        *scope.policy.lock().unwrap_or_else(|e| e.into_inner()) = next;
        Ok(())
    }

    /// Read a scope back from the places that enforce it, independently of what `narrow_scope` said:
    /// the version the spawner reports for what it pinned (a ping, not the reply to the narrowing), and
    /// the cgroup ceilings and usage the kernel reports. A part that cannot be read is an `Err` string,
    /// which the transaction treats as not observed.
    pub fn observe_scope(&self, id: &str) -> Option<ScopeObservation> {
        let scope = self.scopes().get(id).cloned()?;
        let spawner_version = scope.link.as_ref().map(|l| {
            l.ping(0x7167_6874, self.timeout)
                .map_err(|e| e.to_string())
                .and_then(|r| match r {
                    Reply::Pong { version, .. } => Ok(version),
                    other => Err(format!("unexpected reply {other:?}")),
                })
        });
        Some(ScopeObservation {
            host_policy: scope.policy(),
            spawner_version,
            limits: self
                .cgroups
                .read_limits(&scope.cg.aggregate)
                .map_err(|e| e.to_string()),
            usage: self
                .cgroups
                .read_usage(&scope.cg.aggregate)
                .map_err(|e| e.to_string()),
        })
    }

    /// Scope ids that are the scope or lie below it, from the tree, live or not.
    pub fn subtree_ids(&self, root: &str) -> Vec<String> {
        let snap = self.tree.snapshot();
        let mut out: BTreeSet<String> = BTreeSet::new();
        out.insert(root.to_owned());
        loop {
            let before = out.len();
            for n in &snap {
                if n.parent.as_ref().is_some_and(|p| out.contains(p)) {
                    out.insert(n.id.clone());
                }
            }
            if out.len() == before {
                break;
            }
        }
        out.into_iter().collect()
    }

    /// Close admission for `id` and everything below it, end the subtree, and report each scope as
    /// closed only when it is observed recursively empty. A scope that is not stays `Closing` and keeps
    /// its fence: calling again retries.
    pub fn cancel(&self, id: &str) -> Result<CloseReport, TreeRefusal> {
        let closure = self.tree.close(id)?;
        let report = self.tree.finish(&closure, &*self.subtree);
        self.reap(&closure.nodes, &report);
        Ok(report)
    }

    fn reap(&self, nodes: &[NodeView], report: &CloseReport) {
        for (id, outcome) in &report.outcomes {
            if *outcome != super::tree::Outcome::Closed {
                continue;
            }
            let scope = self.scopes().remove(id);
            if let Some(scope) = scope {
                if let Some(child) = scope
                    .process
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_mut()
                {
                    let _ = child.try_wait();
                }
            }
            if let Some(cg) = nodes
                .iter()
                .find(|n| &n.id == id)
                .and_then(|n| n.cgroup.clone())
            {
                let _ = self.cgroups.remove(&cg);
            }
        }
    }

    /// After a restart: nothing is adopted. Every scope not closed is closed, ended and observed; one
    /// that cannot be observed stays `Closing`, pending or failed, with its fence.
    pub fn recover(&self) -> Result<CloseReport, TreeRefusal> {
        let before = self.tree.snapshot();
        let report = self.tree.recover(&*self.subtree)?;
        self.reap(&before, &report);
        Ok(report)
    }

    /// The kernel's recursive answer for `id`, independent of the `Subtree` the runtime was given.
    pub fn observe_subtree(&self, id: &str) -> Result<SubtreeState, LaunchRefusal> {
        let node = self
            .tree
            .node(id)
            .ok_or_else(|| LaunchRefusal::UnknownParent(id.to_owned()))?;
        Ok(match node.cgroup {
            Some(aggregate) => cgroups::observe_subtree(&aggregate),
            None => SubtreeState::Unknown("no cgroup was recorded for this scope".into()),
        })
    }

    /// Audit the registry against the kernel. Every row is read from the cgroup directories directly.
    pub fn inventory(&self) -> Inventory {
        let nodes = self.tree.snapshot();
        let mut rows = Vec::new();
        let mut findings = Vec::new();
        for n in &nodes {
            let observed = match &n.cgroup {
                Some(a) => cgroups::observe_subtree(a),
                None => SubtreeState::Unknown("no cgroup recorded".into()),
            };
            let terminal = matches!(n.state, State::Closed | State::Cancelled);
            match (&observed, terminal) {
                (SubtreeState::Live { processes }, true) => findings.push(Finding::Orphan {
                    id: n.id.clone(),
                    state: n.state,
                    processes: *processes,
                }),
                (SubtreeState::Unknown(why), true) => findings.push(Finding::Unobserved {
                    id: n.id.clone(),
                    why: why.clone(),
                }),
                _ => {}
            }
            if let Some(p) = &n.parent {
                let parent = nodes.iter().find(|x| &x.id == p);
                if !terminal
                    && parent.is_some_and(|x| matches!(x.state, State::Closed | State::Cancelled))
                {
                    findings.push(Finding::OutlivesParent {
                        id: n.id.clone(),
                        parent: p.clone(),
                    });
                }
                let expected = parent.and_then(|x| x.cgroup.clone());
                let actual = n
                    .cgroup
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf);
                if expected.is_some() && actual.is_some() && expected != actual {
                    findings.push(Finding::PlacementEscape {
                        id: n.id.clone(),
                        parent: p.clone(),
                    });
                }
            }
            rows.push(InventoryRow {
                id: n.id.clone(),
                parent: n.parent.clone(),
                depth: n.depth,
                state: n.state,
                observed,
            });
        }
        Inventory { rows, findings }
    }
}

fn check_id(id: &str) -> Result<(), LaunchRefusal> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(LaunchRefusal::BadScopeId(id.to_owned()));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryRow {
    pub id: String,
    pub parent: Option<String>,
    pub depth: u32,
    pub state: State,
    pub observed: SubtreeState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// Recorded closed or cancelled, yet the kernel shows live processes below its cgroup.
    Orphan {
        id: String,
        state: State,
        processes: NonZeroU64,
    },
    /// Recorded closed or cancelled and the kernel could not be read.
    Unobserved { id: String, why: String },
    /// A live scope whose parent is closed: it is out of its enclosing lifetime.
    OutlivesParent { id: String, parent: String },
    /// A scope whose cgroup is not directly under its parent's aggregate.
    PlacementEscape { id: String, parent: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inventory {
    pub rows: Vec<InventoryRow>,
    pub findings: Vec<Finding>,
}

impl Inventory {
    pub fn clean(&self) -> bool {
        self.findings.is_empty()
    }
}

impl RecursiveContainment for NestRuntime {
    type VerifiedParent = VerifiedParent;
    type ChildScope = ChildScope;
    type Request = ChildLaunch;
    type Error = LaunchRefusal;

    fn launch_child(
        &self,
        parent: &VerifiedParent,
        intent: &DescendantIntent,
        request: ChildLaunch,
    ) -> Result<ChildScope, LaunchRefusal> {
        NestRuntime::launch_child(self, parent, intent, request)
    }

    fn observe_subtree(&self, parent: &VerifiedParent) -> Result<SubtreeState, LaunchRefusal> {
        NestRuntime::observe_subtree(self, &parent.id)
    }
}

/// An intent for a parent, for callers that hold its `IncarnationId`.
pub fn intent_for(
    parent_incarnation: IncarnationId,
    epoch: NonZeroU64,
    max_depth: u32,
) -> DescendantIntent {
    DescendantIntent {
        parent_incarnation,
        controller_epoch: epoch,
        authority_proposal: [0; 32],
        max_depth: NonZeroU64::new(u64::from(max_depth.max(1))).unwrap(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nspid_counts_one_entry_per_namespace_level() {
        assert_eq!(
            nspid_levels("Name:\tx\nNSpid:\t4242\t17\t1\nPid:\t4242\n").unwrap(),
            3
        );
        assert!(nspid_levels("Name:\tx\n").is_err());
    }

    #[test]
    fn scope_ids_are_cgroup_names() {
        assert!(check_id("db-1_a").is_ok());
        for bad in ["", "a/b", "..", "a b", &"x".repeat(65)] {
            assert!(check_id(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn limits_past_the_kernel_depth_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let r = NestRuntime::open(
            d.path(),
            Box::new(KernelCgroups),
            Box::new(super::super::tree::CgroupSubtree {
                settle: Duration::from_millis(1),
            }),
            NestLimits {
                max_depth: KERNEL_NS_LEVELS + 1,
                max_live_scopes: 4,
            },
            NonZeroU64::new(1).unwrap(),
        );
        assert!(matches!(r, Err(LaunchRefusal::DepthRefused { .. })));
    }
}
