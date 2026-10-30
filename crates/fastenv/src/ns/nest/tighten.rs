// ns/nest/tighten.rs — the policy-tightening transaction: narrow an active scope's boundary across all
// of its descendants, and say so only once the narrower boundary is observed.
//
// Canonical docs:
//   - crates/fastenv/docs/prd.md ("Policy tightening is a versioned transaction")
//   - docs/technical/fastenv-nesting.md ("Revocation is an observed transaction", "Mandatory contract:
//     authority can only narrow")
//   - crates/fastenv/docs/service-seam.md ("Policy tightening, as implemented")
//
// Plan: fastenv-policy-tightening-transaction
// Intent: a request to narrow scope S is recorded, fenced, enforced on every descendant, verified from
//         the places that enforce it, and only then committed. Requested, effective and pending states
//         are separate and visible. A restart keeps the fence and says what authority is left.
// Approach: the transaction has its own small journal (`tightening.jsonl`, one fsynced line per step).
//   1. Begin       the requested policy (version = the committed version + 1) is durable. Nothing is
//                  fenced yet, and the committed policy is still the one in force.
//   2. Fence       the scope tree fences S and everything below it (`ScopeTree::fence_policy`, durable in
//                  the tree's journal): no reserve, no activation of a prepared child, no delegation.
//                  Each plane (child tokens, relays, credentials, controller leases) fences the
//                  mediated operations of the subtree.
//   3. Enforce     descendants are narrowed in place where that is possible (cgroup ceilings lowered,
//                  the spawner's pinned policy replaced with `Order::Narrow`), deepest first. A
//                  descendant that holds a mount, a grant's access, a delegation or a depth the new
//                  boundary does not allow cannot be narrowed in place (its mounts are fixed in its
//                  namespace), so it is terminated with its subtree and observed empty. A narrowing the
//                  runtime cannot do (a cgroup driver or a spawner that does not list `nest-narrow`) is
//                  escalated to termination too, never skipped. Mediated authority that cannot be
//                  narrowed in place (a signed token, a relay grant, a prepared credential, a controller
//                  lease) is revoked for every scope whose policy changed. Then S itself is narrowed.
//   4. Verify      read back from the enforcing parts: the spawner's reported version (a ping), the
//                  cgroup ceilings and usage, the scope tree's state and the kernel's recursive emptiness
//                  for each terminated scope, and each plane's own residual. Usage above a new ceiling is
//                  not a success: that scope is terminated and observed empty instead.
//   5. Commit      the narrower policy is committed (durable), then the fence is released (durable).
// Anything not observed leaves the transaction pending with the residual authority named, the fence up,
// and the committed policy unchanged. A restart replays the journal, re-fences before anything else runs,
// ends every open scope (the runtime adopts nothing), and commits only what it then observes.
//
// What is not claimed: data a descendant already copied out, effects it already completed, and a
// credential already consumed by a workload are not revoked (the report lists them as not claimed).
// A plane that is not supplied is not "passed": a request that requires it is refused as unsupported.
//
// Status: logic, journal and recovery run at fixture tier in tests/policy_tightening.rs (advisory
// component evidence, with real processes that are really killed). The grant-tier test is listed in
// ci/not-run-in-ci.tsv.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::authority::Policy;
use super::runtime::{NarrowError, NestRuntime};
use super::tree::{Outcome, State, TreeRefusal};
use crate::containment::SubtreeState;

/// The four mediated planes the transaction reconciles. A request may require any of them by name.
pub const PLANE_CHILD_TOKENS: &str = "child-tokens";
pub const PLANE_RELAYS: &str = "relays";
pub const PLANE_CREDENTIALS: &str = "credentials";
pub const PLANE_CONTROLLER_EXPIRY: &str = "controller-expiry";

/// What a plane is told about one transaction.
#[derive(Debug, Clone)]
pub struct Narrowing {
    pub txn: String,
    /// The scope being tightened.
    pub scope: String,
    /// S and every scope below it in the tree, live or not.
    pub subtree: Vec<String>,
    /// The scopes whose mediated authority must be withdrawn: the terminated, the narrowed, and S.
    pub revoke_scopes: Vec<String>,
}

/// A mediated surface the transaction fences, enforces and observes. Implementations live beside the
/// authority they wrap (`crate::tighten_planes`). All calls are idempotent: a restart repeats them.
pub trait Plane: Sync {
    fn name(&self) -> &'static str;
    /// Refuse new mediated operations for the subtree. Existing ones go on until `enforce`.
    fn fence(&self, n: &Narrowing) -> Result<(), String>;
    /// Withdraw the mediated authority of `n.revoke_scopes`.
    fn enforce(&self, n: &Narrowing) -> Result<(), String>;
    /// Authority still held by `n.revoke_scopes`, read from the authority itself. `Err` is not observed.
    fn residual(&self, n: &Narrowing) -> Result<Vec<String>, String>;
    /// Things this plane cannot withdraw and the transaction therefore does not claim to.
    fn not_claimed(&self, n: &Narrowing) -> Vec<String>;
    /// Lift the fence once the transaction commits.
    fn release(&self, n: &Narrowing) -> Result<(), String>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Residual {
    /// A scope the transaction had to end is not observed ended.
    Scope { id: String, why: String },
    /// A scope that should now be narrower is not observed narrower.
    NotNarrowed { id: String, why: String },
    /// A plane still shows authority, or could not be read.
    Plane { plane: String, detail: String },
}

impl std::fmt::Display for Residual {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Residual::Scope { id, why } => write!(f, "scope {id} is not observed ended: {why}"),
            Residual::NotNarrowed { id, why } => {
                write!(f, "scope {id} is not observed narrower: {why}")
            }
            Residual::Plane { plane, detail } => write!(f, "plane {plane}: {detail}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Begun,
    Fenced,
    Enforced,
    Verified,
    Committed,
    Released,
}

/// What a caller asks for. The requested policy is the whole narrower policy of the scope: the same
/// incarnation and depth, grants by name. The version is assigned by the transaction.
#[derive(Debug, Clone)]
pub struct TightenRequest {
    pub txn: String,
    pub scope: String,
    pub requested: Policy,
    /// Planes that must be wired for this transaction to run. Naming one that is not supplied is a
    /// refusal as unsupported, never a pass.
    pub require_planes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TightenRefusal {
    UnknownScope(String),
    /// The requested policy is not narrower: the transaction never widens.
    Widens(String),
    /// Another unresolved transaction covers this scope or something below or above it.
    Conflict {
        txn: String,
    },
    DuplicateTxn(String),
    PlaneUnsupported(String),
    Journal(String),
    Tree(TreeRefusal),
}

impl std::fmt::Display for TightenRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TightenRefusal::UnknownScope(s) => write!(f, "no live scope {s}"),
            TightenRefusal::Widens(w) => write!(f, "a tightening never widens: {w}"),
            TightenRefusal::Conflict { txn } => {
                write!(
                    f,
                    "transaction {txn} is unresolved over an overlapping subtree"
                )
            }
            TightenRefusal::DuplicateTxn(t) => write!(f, "transaction {t} already exists"),
            TightenRefusal::PlaneUnsupported(p) => {
                write!(
                    f,
                    "plane {p} is required and not wired: unsupported, not passed"
                )
            }
            TightenRefusal::Journal(e) => write!(f, "the tightening journal refused: {e}"),
            TightenRefusal::Tree(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for TightenRefusal {}

impl From<io::Error> for TightenRefusal {
    fn from(e: io::Error) -> Self {
        TightenRefusal::Journal(e.to_string())
    }
}
impl From<TreeRefusal> for TightenRefusal {
    fn from(e: TreeRefusal) -> Self {
        TightenRefusal::Tree(e)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Completion {
    /// Enforced, verified, committed, fence released.
    Committed,
    /// Not complete. The fence is up, the committed policy is the previous one, residual is named.
    Pending { residual: Vec<Residual> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TightenReport {
    pub txn: String,
    pub scope: String,
    pub outcome: Completion,
    pub narrowed: Vec<String>,
    pub terminated: Vec<String>,
    /// Scopes whose mediated authority was withdrawn.
    pub revoked: Vec<String>,
    /// What this transaction does not claim to have withdrawn.
    pub not_claimed: Vec<String>,
}

impl TightenReport {
    pub fn committed(&self) -> bool {
        self.outcome == Completion::Committed
    }
}

/// What a caller can read at any time. The three policies are separate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyView {
    pub scope: String,
    /// The committed effective policy. During a transaction it is still the previous one.
    pub effective: Option<Policy>,
    /// The requested policy of an unresolved transaction.
    pub requested: Option<Policy>,
    pub pending_txn: Option<String>,
    pub phase: Option<Phase>,
    /// What is known to remain outside the requested boundary.
    pub residual: Vec<Residual>,
    /// The scope tree holds a policy fence over this scope.
    pub fenced: bool,
}

/// Debug-only switches that turn one protection off so a test can show it is load-bearing.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// Acknowledge the new policy before enforcing or observing anything.
    AckBeforeEnforcement,
    /// Do not write the fence (and do not re-fence on recovery): admission stays open.
    DropFence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "rec", rename_all = "snake_case")]
enum Rec {
    Begin {
        txn: String,
        scope: String,
        from: Policy,
        requested: Policy,
        planes: Vec<String>,
    },
    Fenced {
        txn: String,
        subtree: Vec<String>,
    },
    Narrowed {
        txn: String,
        scope: String,
        from: Policy,
        to: Policy,
    },
    Terminated {
        txn: String,
        scope: String,
    },
    Pending {
        txn: String,
        residual: Vec<Residual>,
    },
    Enforced {
        txn: String,
    },
    Verified {
        txn: String,
    },
    Committed {
        txn: String,
    },
    Released {
        txn: String,
    },
}

#[derive(Debug, Clone)]
struct Txn {
    id: String,
    scope: String,
    from: Policy,
    requested: Policy,
    planes: Vec<String>,
    phase: Phase,
    subtree: Vec<String>,
    narrowed: Vec<(String, Policy, Policy)>,
    terminated: Vec<String>,
    residual: Vec<Residual>,
}

impl Txn {
    fn resolved(&self) -> bool {
        self.phase == Phase::Released
    }
}

struct Inner {
    journal: File,
    txns: BTreeMap<String, Txn>,
    order: Vec<String>,
}

impl Inner {
    fn apply(&mut self, r: &Rec) {
        match r {
            Rec::Begin {
                txn,
                scope,
                from,
                requested,
                planes,
            } => {
                self.order.push(txn.clone());
                self.txns.insert(
                    txn.clone(),
                    Txn {
                        id: txn.clone(),
                        scope: scope.clone(),
                        from: from.clone(),
                        requested: requested.clone(),
                        planes: planes.clone(),
                        phase: Phase::Begun,
                        subtree: Vec::new(),
                        narrowed: Vec::new(),
                        terminated: Vec::new(),
                        residual: Vec::new(),
                    },
                );
            }
            Rec::Fenced { txn, subtree } => {
                if let Some(t) = self.txns.get_mut(txn) {
                    t.phase = t.phase.max(Phase::Fenced);
                    t.subtree = subtree.clone();
                }
            }
            Rec::Narrowed {
                txn,
                scope,
                from,
                to,
            } => {
                if let Some(t) = self.txns.get_mut(txn) {
                    t.narrowed.retain(|(s, _, _)| s != scope);
                    t.narrowed.push((scope.clone(), from.clone(), to.clone()));
                }
            }
            Rec::Terminated { txn, scope } => {
                if let Some(t) = self.txns.get_mut(txn) {
                    if !t.terminated.contains(scope) {
                        t.terminated.push(scope.clone());
                    }
                }
            }
            Rec::Pending { txn, residual } => {
                if let Some(t) = self.txns.get_mut(txn) {
                    t.residual = residual.clone();
                }
            }
            Rec::Enforced { txn } => self.bump(txn, Phase::Enforced),
            Rec::Verified { txn } => {
                self.bump(txn, Phase::Verified);
                if let Some(t) = self.txns.get_mut(txn) {
                    t.residual.clear();
                }
            }
            Rec::Committed { txn } => self.bump(txn, Phase::Committed),
            Rec::Released { txn } => self.bump(txn, Phase::Released),
        }
    }

    fn bump(&mut self, txn: &str, to: Phase) {
        if let Some(t) = self.txns.get_mut(txn) {
            t.phase = t.phase.max(to);
        }
    }

    fn write(&mut self, r: Rec) -> io::Result<()> {
        let mut line = serde_json::to_vec(&r).map_err(io::Error::other)?;
        line.push(b'\n');
        self.journal.write_all(&line)?;
        self.journal.sync_data()?;
        self.apply(&r);
        Ok(())
    }
}

type Hook = Box<dyn Fn(&str) + Send + Sync>;

pub struct Tightener {
    inner: Mutex<Inner>,
    hook: Mutex<Option<Hook>>,
    #[cfg(debug_assertions)]
    defeat: Mutex<Defeat>,
}

/// What the plan decided for a drive, from live state.
struct Plan {
    /// Deepest first, the scope itself last. `(scope, from, to)`.
    narrow: Vec<(String, Policy, Policy)>,
    /// Roots of subtrees to end.
    terminate: BTreeSet<String>,
}

fn grant_loses_authority(cur: &Policy, next: &Policy) -> bool {
    cur.grants
        .iter()
        .any(|g| match next.grants.iter().find(|n| n.name == g.name) {
            None => true,
            Some(n) => n.access != g.access,
        })
}

/// True when `next` asks for nothing `cur` does not already hold.
fn check_narrower(cur: &Policy, next: &Policy) -> Result<(), String> {
    if next.incarnation != cur.incarnation || next.depth != cur.depth {
        return Err("the incarnation and depth are the scope's own".into());
    }
    if next.max_depth > cur.max_depth || next.max_depth < next.depth {
        return Err(format!(
            "max_depth {} against the committed {} (depth {})",
            next.max_depth, cur.max_depth, next.depth
        ));
    }
    if next.bounds.memory_bytes == 0
        || next.bounds.pids == 0
        || next.bounds.memory_bytes > cur.bounds.memory_bytes
        || next.bounds.pids > cur.bounds.pids
    {
        return Err("a ceiling is zero or larger than the committed one".into());
    }
    let mut seen = BTreeSet::new();
    for g in &next.grants {
        if !seen.insert(&g.name) {
            return Err(format!("grant {} is named twice", g.name));
        }
        let Some(old) = cur.grants.iter().find(|o| o.name == g.name) else {
            return Err(format!("grant {} is not held", g.name));
        };
        if old.path != g.path || !old.access.allows(g.access) || (g.delegable && !old.delegable) {
            return Err(format!("grant {} is wider than the one held", g.name));
        }
    }
    Ok(())
}

fn min_bounds(
    a: super::authority::Bounds,
    b: super::authority::Bounds,
) -> super::authority::Bounds {
    super::authority::Bounds {
        memory_bytes: a.memory_bytes.min(b.memory_bytes),
        pids: a.pids.min(b.pids),
    }
}

impl Tightener {
    /// Open the transaction journal in `dir`, replaying `tightening.jsonl`. Nothing is enforced and
    /// nothing is fenced here: call `recover` after a restart.
    pub fn open(dir: &Path) -> io::Result<Tightener> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("tightening.jsonl");
        let mut inner = Inner {
            journal: File::open("/dev/null")?,
            txns: BTreeMap::new(),
            order: Vec::new(),
        };
        if path.exists() {
            let lines: Vec<String> = io::BufReader::new(File::open(&path)?)
                .lines()
                .collect::<Result<_, _>>()?;
            let last = lines.len().saturating_sub(1);
            for (n, line) in lines.iter().enumerate() {
                match serde_json::from_str::<Rec>(line) {
                    Ok(r) => inner.apply(&r),
                    Err(_) if n == last => {}
                    Err(e) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("tightening.jsonl line {}: {e}", n + 1),
                        ))
                    }
                }
            }
        }
        inner.journal = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Tightener {
            inner: Mutex::new(inner),
            hook: Mutex::new(None),
            #[cfg(debug_assertions)]
            defeat: Mutex::new(Defeat::None),
        })
    }

    /// Called with a boundary name after each durable step. A test uses it to kill the process there.
    pub fn set_boundary_hook(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
        *self.hook.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(hook));
    }

    #[cfg(debug_assertions)]
    pub fn set_defeat(&self, d: Defeat) {
        *self.defeat.lock().unwrap_or_else(|e| e.into_inner()) = d;
    }

    #[cfg(debug_assertions)]
    fn defeat(&self) -> Defeat {
        *self.defeat.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn boundary(&self, name: &str) {
        if let Some(h) = self.hook.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            h(name);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self, r: Rec) -> Result<(), TightenRefusal> {
        self.lock().write(r).map_err(TightenRefusal::from)
    }

    fn txn(&self, id: &str) -> Option<Txn> {
        self.lock().txns.get(id).cloned()
    }

    /// Unresolved transactions, in the order they began.
    pub fn unresolved(&self) -> Vec<String> {
        let g = self.lock();
        g.order
            .iter()
            .filter(|t| g.txns.get(*t).is_some_and(|x| !x.resolved()))
            .cloned()
            .collect()
    }

    /// Request a tightening and drive it as far as it can go now.
    pub fn tighten(
        &self,
        rt: &NestRuntime,
        planes: &[&dyn Plane],
        req: TightenRequest,
    ) -> Result<TightenReport, TightenRefusal> {
        for need in &req.require_planes {
            if !planes.iter().any(|p| p.name() == need) {
                return Err(TightenRefusal::PlaneUnsupported(need.clone()));
            }
        }
        if self.txn(&req.txn).is_some() {
            return Err(TightenRefusal::DuplicateTxn(req.txn));
        }
        let cur = rt
            .policy_of(&req.scope)
            .ok_or_else(|| TightenRefusal::UnknownScope(req.scope.clone()))?;
        let mut requested = req.requested.clone();
        check_narrower(&cur, &requested).map_err(TightenRefusal::Widens)?;
        requested.version = cur.version + 1;
        let mine: BTreeSet<String> = rt.subtree_ids(&req.scope).into_iter().collect();
        for other in self.unresolved() {
            let Some(t) = self.txn(&other) else { continue };
            if mine.contains(&t.scope) || rt.subtree_ids(&t.scope).contains(&req.scope) {
                return Err(TightenRefusal::Conflict { txn: other });
            }
        }
        self.write(Rec::Begin {
            txn: req.txn.clone(),
            scope: req.scope.clone(),
            from: cur,
            requested,
            planes: planes.iter().map(|p| p.name().to_owned()).collect(),
        })?;
        self.boundary("begun");
        self.drive(rt, planes, &req.txn)
    }

    /// Drive every unresolved transaction again in this process, without restarting the runtime. This is
    /// the retry after a report that said pending.
    pub fn retry(
        &self,
        rt: &NestRuntime,
        planes: &[&dyn Plane],
    ) -> Result<Vec<TightenReport>, TightenRefusal> {
        let mut out = Vec::new();
        for txn in self.unresolved() {
            out.push(self.drive(rt, planes, &txn)?);
        }
        Ok(out)
    }

    /// After a restart: re-fence every unresolved transaction before anything else runs, then end every
    /// open scope (the runtime adopts nothing), then drive each transaction on what is observed.
    pub fn recover(
        &self,
        rt: &NestRuntime,
        planes: &[&dyn Plane],
    ) -> Result<Vec<TightenReport>, TightenRefusal> {
        self.refence(rt, planes)?;
        rt.recover()?;
        self.retry(rt, planes)
    }

    /// Put every unresolved transaction's fence back. Idempotent.
    pub fn refence(&self, rt: &NestRuntime, planes: &[&dyn Plane]) -> Result<(), TightenRefusal> {
        #[cfg(debug_assertions)]
        if self.defeat() == Defeat::DropFence {
            return Ok(());
        }
        for id in self.unresolved() {
            let Some(t) = self.txn(&id) else { continue };
            if t.phase < Phase::Fenced && rt.tree().node(&t.scope).is_none() {
                continue;
            }
            let nodes = rt.tree().fence_policy(&id, &t.scope)?;
            let n = Narrowing {
                txn: id.clone(),
                scope: t.scope.clone(),
                subtree: nodes.iter().map(|n| n.id.clone()).collect(),
                revoke_scopes: Vec::new(),
            };
            for p in planes {
                let _ = p.fence(&n);
            }
        }
        Ok(())
    }

    /// The committed, requested and pending state of `scope`.
    pub fn view(&self, rt: &NestRuntime, scope: &str) -> PolicyView {
        let g = self.lock();
        let mut effective: Option<Policy> = None;
        let mut requested = None;
        let mut pending_txn = None;
        let mut phase = None;
        let mut residual = Vec::new();
        for id in &g.order {
            let t = &g.txns[id];
            let committed = t.phase >= Phase::Committed;
            if t.scope == scope {
                if committed {
                    effective = Some(t.requested.clone());
                } else if effective.is_none() {
                    effective = Some(t.from.clone());
                }
                if !t.resolved() {
                    requested = Some(t.requested.clone());
                    pending_txn = Some(t.id.clone());
                    phase = Some(t.phase);
                    residual = t.residual.clone();
                }
            } else if let Some((_, from, to)) = t.narrowed.iter().find(|(s, _, _)| s == scope) {
                effective = Some(if committed { to.clone() } else { from.clone() });
                if !t.resolved() {
                    pending_txn.get_or_insert(t.id.clone());
                    phase.get_or_insert(t.phase);
                    residual.extend(
                        t.residual
                            .iter()
                            .filter(|r| match r {
                                Residual::Scope { id, .. } | Residual::NotNarrowed { id, .. } => {
                                    id == scope
                                }
                                Residual::Plane { .. } => false,
                            })
                            .cloned(),
                    );
                }
            }
        }
        drop(g);
        PolicyView {
            scope: scope.to_owned(),
            effective: effective.or_else(|| rt.policy_of(scope)),
            requested,
            pending_txn,
            phase,
            residual,
            fenced: rt.tree().policy_fence_of(scope).is_some(),
        }
    }

    // ---- the state machine -----------------------------------------------------------------------

    fn plan(&self, rt: &NestRuntime, t: &Txn) -> Plan {
        let mut narrow = Vec::new();
        let mut terminate = BTreeSet::new();
        let root = &t.scope;
        let Some(cur) = rt.policy_of(root) else {
            // The scope itself is not live: everything of the subtree still open is ended.
            let ids = if t.subtree.is_empty() {
                rt.subtree_ids(root)
            } else {
                t.subtree.clone()
            };
            terminate.extend(ids);
            return Plan { narrow, terminate };
        };
        // The scope's own mounts live in its namespace: removing or downgrading a grant cannot be done
        // in place, so the scope is ended with everything below it.
        if grant_loses_authority(&cur, &t.requested) {
            terminate.insert(root.clone());
            return Plan { narrow, terminate };
        }
        let tree = rt.tree().snapshot();
        let mut frontier = vec![(root.clone(), t.requested.clone())];
        if cur.version < t.requested.version {
            narrow.push((root.clone(), cur.clone(), t.requested.clone()));
        }
        while let Some((parent, parent_to)) = frontier.pop() {
            for n in tree.iter().filter(|n| n.parent.as_deref() == Some(&parent)) {
                let Some(dcur) = rt.policy_of(&n.id) else {
                    continue;
                };
                let lineage = rt.lineage_of(&n.id).unwrap_or_default();
                let violates = dcur.depth > parent_to.max_depth
                    || lineage.iter().any(|(dname, pname)| {
                        let Some(dg) = dcur.grants.iter().find(|g| &g.name == dname) else {
                            return false;
                        };
                        match parent_to.grants.iter().find(|g| &g.name == pname) {
                            None => true,
                            Some(pg) => {
                                !pg.access.allows(dg.access) || (dg.delegable && !pg.delegable)
                            }
                        }
                    });
                if violates {
                    terminate.insert(n.id.clone());
                    continue;
                }
                let mut to = dcur.clone();
                to.bounds = min_bounds(dcur.bounds, parent_to.bounds);
                to.max_depth = dcur.max_depth.min(parent_to.max_depth);
                if to.bounds != dcur.bounds || to.max_depth != dcur.max_depth {
                    to.version = dcur.version + 1;
                    narrow.push((n.id.clone(), dcur, to.clone()));
                    frontier.push((n.id.clone(), to));
                }
            }
        }
        // Deepest first, the scope itself last.
        narrow.sort_by_key(|a| std::cmp::Reverse(a.2.depth));
        Plan { narrow, terminate }
    }

    fn drive(
        &self,
        rt: &NestRuntime,
        planes: &[&dyn Plane],
        id: &str,
    ) -> Result<TightenReport, TightenRefusal> {
        let t = self
            .txn(id)
            .ok_or_else(|| TightenRefusal::UnknownScope(id.to_owned()))?;
        let mut report = TightenReport {
            txn: t.id.clone(),
            scope: t.scope.clone(),
            outcome: Completion::Committed,
            narrowed: Vec::new(),
            terminated: Vec::new(),
            revoked: Vec::new(),
            not_claimed: Vec::new(),
        };
        if t.phase >= Phase::Committed {
            self.release(rt, planes, &t)?;
            return Ok(report);
        }
        // A plane the transaction recorded must be wired to finish it: a restart that lost one cannot
        // observe what it was to withdraw, so the transaction stays pending.
        let missing: Vec<Residual> = t
            .planes
            .iter()
            .filter(|n| !planes.iter().any(|p| p.name() == n.as_str()))
            .map(|n| Residual::Plane {
                plane: n.clone(),
                detail: "recorded by the transaction and not wired now: not observed".into(),
            })
            .collect();
        if !missing.is_empty() {
            return self.pending(report, t, missing);
        }

        // ---- fence
        #[cfg(debug_assertions)]
        let drop_fence = self.defeat() == Defeat::DropFence;
        #[cfg(not(debug_assertions))]
        let drop_fence = false;
        let nodes = if drop_fence {
            Vec::new()
        } else {
            let nodes = rt.tree().fence_policy(id, &t.scope)?;
            self.boundary("tree-fenced");
            nodes
        };
        let subtree: Vec<String> = if drop_fence {
            rt.subtree_ids(&t.scope)
        } else {
            nodes.iter().map(|n| n.id.clone()).collect()
        };
        let mut narrowing = Narrowing {
            txn: id.to_owned(),
            scope: t.scope.clone(),
            subtree: subtree.clone(),
            revoke_scopes: Vec::new(),
        };
        let mut residual = Vec::new();
        if !drop_fence {
            for p in planes {
                if let Err(e) = p.fence(&narrowing) {
                    residual.push(Residual::Plane {
                        plane: p.name().into(),
                        detail: format!("fence: {e}"),
                    });
                }
            }
        }
        if !residual.is_empty() {
            return self.pending(report, t, residual);
        }
        self.write(Rec::Fenced {
            txn: id.to_owned(),
            subtree: subtree.clone(),
        })?;
        self.boundary("fenced");

        #[cfg(debug_assertions)]
        if self.defeat() == Defeat::AckBeforeEnforcement {
            // The defeated transaction acknowledges before anything is enforced or observed.
            self.write(Rec::Verified { txn: id.to_owned() })?;
            self.write(Rec::Committed { txn: id.to_owned() })?;
            self.release(rt, planes, &t)?;
            return Ok(report);
        }

        // ---- enforce
        let plan = self.plan(rt, &t);
        let mut terminate = plan.terminate.clone();
        // Earlier narrowing of this transaction (a retry) is verified again with the new.
        let mut narrowed_ok: Vec<(String, Policy)> = t
            .narrowed
            .iter()
            .map(|(s, _, to)| (s.clone(), to.clone()))
            .collect();
        let (root_step, desc_steps): (Vec<_>, Vec<_>) = plan
            .narrow
            .iter()
            .cloned()
            .partition(|(s, _, _)| s == &t.scope);
        for (scope, from, to) in desc_steps {
            match rt.narrow_scope(&scope, to.clone()) {
                Ok(()) => {
                    self.write(Rec::Narrowed {
                        txn: id.to_owned(),
                        scope: scope.clone(),
                        from,
                        to: to.clone(),
                    })?;
                    narrowed_ok.push((scope.clone(), to));
                    report.narrowed.push(scope.clone());
                    self.boundary(&format!("narrowed:{scope}"));
                }
                Err(NarrowError::UnknownScope(_)) => {}
                // Where safe in-place enforcement is unavailable the workload is ended, not skipped.
                Err(_) => {
                    terminate.insert(scope);
                }
            }
        }
        // Remove anything below a terminate root: ending the root ends them.
        let live_terminate: Vec<String> = {
            let all = terminate.clone();
            all.iter()
                .filter(|s| {
                    !rt.tree()
                        .node(s)
                        .and_then(|n| n.parent)
                        .is_some_and(|p| all.contains(&p))
                })
                .cloned()
                .collect()
        };
        for root in live_terminate {
            let report_c = rt.cancel(&root)?;
            for (sid, outcome) in &report_c.outcomes {
                match outcome {
                    Outcome::Closed => {
                        self.write(Rec::Terminated {
                            txn: id.to_owned(),
                            scope: sid.clone(),
                        })?;
                        if !report.terminated.contains(sid) {
                            report.terminated.push(sid.clone());
                        }
                    }
                    Outcome::Pending(s) => residual.push(Residual::Scope {
                        id: sid.clone(),
                        why: format!("terminated as asked, observed {s:?}"),
                    }),
                    Outcome::Failed(why) => residual.push(Residual::Scope {
                        id: sid.clone(),
                        why: why.clone(),
                    }),
                }
            }
            self.boundary(&format!("terminated:{root}"));
        }
        self.boundary("descendants-enforced");
        let ended: BTreeSet<String> = report.terminated.iter().cloned().collect();
        // The scope itself, after its descendants.
        let root_to = if ended.contains(&t.scope) || terminate.contains(&t.scope) {
            None
        } else {
            root_step
                .first()
                .map(|(_, from, to)| (from.clone(), to.clone()))
        };
        let _ = &root_step;
        if let Some((from, to)) = &root_to {
            match rt.narrow_scope(&t.scope, to.clone()) {
                Ok(()) => {
                    self.write(Rec::Narrowed {
                        txn: id.to_owned(),
                        scope: t.scope.clone(),
                        from: from.clone(),
                        to: to.clone(),
                    })?;
                    narrowed_ok.push((t.scope.clone(), to.clone()));
                    report.narrowed.push(t.scope.clone());
                    self.boundary("root-narrowed");
                }
                Err(e) => {
                    // The scope itself cannot be narrowed in place: end it.
                    let c = rt.cancel(&t.scope)?;
                    for (sid, o) in &c.outcomes {
                        if *o == Outcome::Closed {
                            self.write(Rec::Terminated {
                                txn: id.to_owned(),
                                scope: sid.clone(),
                            })?;
                            if !report.terminated.contains(sid) {
                                report.terminated.push(sid.clone());
                            }
                        } else {
                            residual.push(Residual::Scope {
                                id: sid.clone(),
                                why: format!("{e}; ending it was not observed: {o:?}"),
                            });
                        }
                    }
                }
            }
        }

        // ---- planes: withdraw what cannot be narrowed in place
        let mut revoke: BTreeSet<String> = report.narrowed.iter().cloned().collect();
        revoke.extend(report.terminated.iter().cloned());
        revoke.extend(terminate.iter().cloned());
        revoke.insert(t.scope.clone());
        if !t.subtree.is_empty() || !subtree.is_empty() {
            // Only scopes of this subtree.
            let all: BTreeSet<&String> = subtree.iter().collect();
            revoke.retain(|s| all.contains(s));
        }
        // A scope whose ancestor was terminated is gone with it.
        for s in &subtree {
            if rt.policy_of(s).is_none() {
                revoke.insert(s.clone());
            }
        }
        narrowing.revoke_scopes = revoke.iter().cloned().collect();
        report.revoked = narrowing.revoke_scopes.clone();
        for p in planes {
            if let Err(e) = p.enforce(&narrowing) {
                residual.push(Residual::Plane {
                    plane: p.name().into(),
                    detail: format!("enforce: {e}"),
                });
            }
            report.not_claimed.extend(p.not_claimed(&narrowing));
        }
        self.write(Rec::Enforced { txn: id.to_owned() })?;
        self.boundary("planes-enforced");

        // ---- verify: from the places that enforce, never from what the enforcing call said
        for (scope, to) in &narrowed_ok {
            if report.terminated.contains(scope) {
                continue;
            }
            let Some(obs) = rt.observe_scope(scope) else {
                // Not live any more: judged below as a scope that must be ended.
                continue;
            };
            let mut why = Vec::new();
            if &obs.host_policy != to {
                why.push("the host still holds the previous policy".to_owned());
            }
            match &obs.spawner_version {
                None => {}
                Some(Ok(v)) if *v == to.version => {}
                Some(Ok(v)) => why.push(format!(
                    "the spawner reports pinned version {v}, expected {}",
                    to.version
                )),
                Some(Err(e)) => why.push(format!("the spawner was not read: {e}")),
            }
            match &obs.limits {
                Ok(l) if l.memory_bytes <= to.bounds.memory_bytes && l.pids <= to.bounds.pids => {}
                Ok(l) => why.push(format!(
                    "the cgroup holds ceilings {l:?}, the policy {:?}",
                    to.bounds
                )),
                Err(e) => why.push(format!("the cgroup ceilings were not read: {e}")),
            }
            match &obs.usage {
                Ok(u) if u.memory_bytes <= to.bounds.memory_bytes && u.pids <= to.bounds.pids => {}
                Ok(u) => {
                    // Usage over a new ceiling is not enforcement: end the scope and observe it.
                    let c = rt.cancel(scope)?;
                    let mut ended_ok = true;
                    for (sid, o) in &c.outcomes {
                        if *o == Outcome::Closed {
                            self.write(Rec::Terminated {
                                txn: id.to_owned(),
                                scope: sid.clone(),
                            })?;
                            if !report.terminated.contains(sid) {
                                report.terminated.push(sid.clone());
                            }
                        } else {
                            ended_ok = false;
                        }
                    }
                    if !ended_ok {
                        why.push(format!(
                            "usage {u:?} is over the new ceiling and the scope was not observed ended"
                        ));
                    }
                }
                Err(e) => why.push(format!("usage was not read: {e}")),
            }
            if !why.is_empty() {
                residual.push(Residual::NotNarrowed {
                    id: scope.clone(),
                    why: why.join("; "),
                });
            }
        }
        for sid in &subtree {
            if narrowed_ok.iter().any(|(s, _)| s == sid) && rt.policy_of(sid).is_some() {
                continue;
            }
            if rt.policy_of(sid).is_some()
                && !terminate.contains(sid)
                && !report.terminated.contains(sid)
            {
                // A live scope the plan left alone: it must be within the committed boundary already,
                // which the plan established. Nothing to read here.
                continue;
            }
            // A scope that should be gone.
            if residual
                .iter()
                .any(|r| matches!(r, Residual::Scope { id, .. } if id == sid))
            {
                continue;
            }
            match rt.tree().state(sid) {
                Some(State::Closed) | Some(State::Cancelled) => {}
                other => {
                    residual.push(Residual::Scope {
                        id: sid.clone(),
                        why: format!("its state is {other:?}, not closed"),
                    });
                    continue;
                }
            }
            match rt.observe_subtree(sid) {
                Ok(SubtreeState::RecursivelyEmpty) => {}
                Ok(other) => residual.push(Residual::Scope {
                    id: sid.clone(),
                    why: format!("the kernel's recursive view is {other:?}"),
                }),
                Err(e) => residual.push(Residual::Scope {
                    id: sid.clone(),
                    why: e.to_string(),
                }),
            }
        }
        for p in planes {
            match p.residual(&narrowing) {
                Ok(left) => residual.extend(left.into_iter().map(|detail| Residual::Plane {
                    plane: p.name().into(),
                    detail,
                })),
                Err(e) => residual.push(Residual::Plane {
                    plane: p.name().into(),
                    detail: format!("not observed: {e}"),
                }),
            }
        }
        if !residual.is_empty() {
            return self.pending(report, t, residual);
        }
        self.write(Rec::Verified { txn: id.to_owned() })?;
        self.boundary("verified");

        // ---- commit, then release the fence
        self.write(Rec::Committed { txn: id.to_owned() })?;
        self.boundary("committed");
        self.release(rt, planes, &t)?;
        Ok(report)
    }

    fn release(
        &self,
        rt: &NestRuntime,
        planes: &[&dyn Plane],
        t: &Txn,
    ) -> Result<(), TightenRefusal> {
        let n = Narrowing {
            txn: t.id.clone(),
            scope: t.scope.clone(),
            subtree: if t.subtree.is_empty() {
                rt.subtree_ids(&t.scope)
            } else {
                t.subtree.clone()
            },
            revoke_scopes: Vec::new(),
        };
        for p in planes {
            let _ = p.release(&n);
        }
        rt.tree().release_policy_fence(&t.id)?;
        self.write(Rec::Released { txn: t.id.clone() })?;
        self.boundary("released");
        Ok(())
    }

    fn pending(
        &self,
        mut report: TightenReport,
        t: Txn,
        residual: Vec<Residual>,
    ) -> Result<TightenReport, TightenRefusal> {
        self.write(Rec::Pending {
            txn: t.id.clone(),
            residual: residual.clone(),
        })?;
        self.boundary("pending");
        report.outcome = Completion::Pending { residual };
        Ok(report)
    }
}
