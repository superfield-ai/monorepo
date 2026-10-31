// ns/nest/tree.rs — the host's scope registry: serialized activation, closure and recovery.
//
// Canonical docs:
//   - docs/technical/fastenv-nesting.md, "Cancellation that follows ownership" and the close-versus-
//     spawn paragraph under "Inheritance contract to make explicit"
//   - crates/fastenv/docs/prd.md ("Policy tightening is a versioned transaction": the fence half)
//
// One mutex orders every state change of the tree. A child is *reserved* against a live parent
// generation, then *activated*: the irreversible release of its held payload (the prepare barrier
// write) happens inside the same critical section that checks the parent is still `Active` at that
// generation. `close` takes the same lock, marks the whole subtree `Closing` and bumps every
// generation, so an activation is ordered either before the closure (and is in the subtree that
// closure terminates) or after it (and is refused). The ordering is recorded as a sequence number the
// tests read; it is not inferred from timestamps.
//
// A state is written to the journal before it is acted on. `Activating` is journaled before the
// release, so a crash between the two leaves a scope the recovery treats as possibly released. After a
// crash nothing is adopted: the host's channels died with it, so every scope that was not `Closed` is
// closed and its subtree terminated and observed empty. A process is signalled only when its recorded
// identity (boot id, pid and start time) still matches the one the host reads now.
//
// What this is not: the version 1 journal (`crate::journal`), which owns request and incarnation
// state for the daemon. This is a scout's own small journal for the nested-scope relation, so the
// prototype does not change the daemon's records.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::cgroups;
use crate::containment::SubtreeState;
use crate::recovery::{observe_proc, Pin, ProcessProbe};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Created, payload held at its barrier, never released.
    Reserved,
    /// The release is about to be, or has been, written. Possibly running.
    Activating,
    Active,
    /// Admission is closed. The subtree is being terminated and observed.
    Closing,
    /// Observed recursively empty.
    Closed,
    /// Never released, and now never will be.
    Cancelled,
}

impl State {
    fn terminal(self) -> bool {
        matches!(self, State::Closed | State::Cancelled)
    }
}

/// Where and when a process started, so a reused pid is not mistaken for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub boot_id: String,
    pub pid: u32,
    /// Field 22 of `/proc/<pid>/stat`.
    pub start_time: u64,
}

impl Identity {
    /// The identity of the live process `pid`, or `None` when there is none.
    pub fn observe(pid: u32) -> io::Result<Option<Identity>> {
        let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
            .trim()
            .to_owned();
        Ok(observe_proc(Path::new("/proc"), pid)?.map(|o| Identity {
            boot_id,
            pid,
            start_time: o.start_time,
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeView {
    pub id: String,
    pub parent: Option<String>,
    pub depth: u32,
    pub state: State,
    pub generation: u64,
    pub identity: Option<Identity>,
    pub cgroup: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeRefusal {
    DuplicateScope(String),
    UnknownScope(String),
    ParentNotActive {
        parent: String,
        state: State,
    },
    DepthExceeded {
        depth: u32,
        max_depth: u32,
    },
    NotReserved {
        scope: String,
        state: State,
    },
    ParentGenerationChanged {
        parent: String,
    },
    ReleaseFailed(String),
    Journal(String),
    /// A policy-tightening transaction has fenced this scope: no launch, delegation or activation
    /// proceeds under it until the transaction commits or is released.
    PolicyFenced {
        scope: String,
        txn: String,
    },
}

impl std::fmt::Display for TreeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TreeRefusal::DuplicateScope(s) => write!(f, "scope {s} already exists"),
            TreeRefusal::UnknownScope(s) => write!(f, "no scope {s}"),
            TreeRefusal::ParentNotActive { parent, state } => {
                write!(
                    f,
                    "parent {parent} is {state:?}, not active: admission is closed"
                )
            }
            TreeRefusal::DepthExceeded { depth, max_depth } => {
                write!(f, "depth {depth} is past the maximum {max_depth}")
            }
            TreeRefusal::NotReserved { scope, state } => {
                write!(f, "scope {scope} is {state:?}, not reserved")
            }
            TreeRefusal::ParentGenerationChanged { parent } => {
                write!(
                    f,
                    "parent {parent} closed or changed after this child was reserved"
                )
            }
            TreeRefusal::ReleaseFailed(e) => write!(f, "the release was not delivered: {e}"),
            TreeRefusal::Journal(e) => write!(f, "the journal refused the record: {e}"),
            TreeRefusal::PolicyFenced { scope, txn } => write!(
                f,
                "scope {scope} is fenced by policy-tightening transaction {txn}: admission, delegation and activation are closed"
            ),
        }
    }
}

impl std::error::Error for TreeRefusal {}

impl From<io::Error> for TreeRefusal {
    fn from(e: io::Error) -> TreeRefusal {
        TreeRefusal::Journal(e.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "rec", rename_all = "snake_case")]
enum Record {
    Reserve {
        id: String,
        parent: Option<String>,
        depth: u32,
        parent_generation: u64,
    },
    Identity {
        id: String,
        identity: Identity,
    },
    Cgroup {
        id: String,
        aggregate: PathBuf,
    },
    Activating {
        id: String,
    },
    Active {
        id: String,
    },
    Cancelled {
        id: String,
    },
    Closing {
        ids: Vec<String>,
    },
    Closed {
        id: String,
    },
    /// A policy-tightening transaction fenced these scopes (the scope and everything below it).
    PolicyFence {
        txn: String,
        ids: Vec<String>,
    },
    /// The transaction committed or was abandoned: its fence is lifted.
    PolicyRelease {
        txn: String,
    },
}

/// An ordered fact the tests read: what happened, and its place in the one total order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Activated { id: String, seq: u64 },
    Fenced { id: String, seq: u64 },
    Refused { id: String, seq: u64 },
}

struct Node {
    parent: Option<String>,
    depth: u32,
    state: State,
    generation: u64,
    identity: Option<Identity>,
    cgroup: Option<PathBuf>,
}

struct Inner {
    nodes: BTreeMap<String, Node>,
    journal: File,
    seq: u64,
    events: Vec<Event>,
    /// transaction -> the scopes it fences. Persisted in the journal, replayed by `open`.
    policy_fences: BTreeMap<String, BTreeSet<String>>,
}

/// A claim on a parent generation. Not `Clone`: it is spent by `activate` or `cancel`.
#[derive(Debug)]
pub struct Reservation {
    id: String,
    parent: Option<String>,
    parent_generation: u64,
}

impl Reservation {
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// The fenced set a `close` returned, children before their parents.
#[derive(Debug, Clone)]
pub struct Closure {
    pub root: String,
    pub nodes: Vec<NodeView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Closed,
    /// Terminated as asked, still not observed empty.
    Pending(SubtreeState),
    /// The termination or observation itself failed.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseReport {
    pub outcomes: Vec<(String, Outcome)>,
}

impl CloseReport {
    /// True only when every node of the closure was observed empty.
    pub fn complete(&self) -> bool {
        self.outcomes.iter().all(|(_, o)| *o == Outcome::Closed)
    }
}

/// How a scope's processes are ended and observed. The cgroup implementation is the real one.
pub trait Subtree: Send + Sync {
    fn terminate(&self, node: &NodeView) -> io::Result<()>;
    fn observe(&self, node: &NodeView) -> SubtreeState;
}

/// The kernel's view: `cgroup.kill` on the aggregate, emptiness read from every directory below it.
pub struct CgroupSubtree {
    pub settle: Duration,
}

impl Subtree for CgroupSubtree {
    fn terminate(&self, node: &NodeView) -> io::Result<()> {
        match &node.cgroup {
            Some(aggregate) if aggregate.exists() => cgroups::kill_subtree(aggregate),
            Some(_) => Ok(()),
            // Reserved scopes get their cgroup before any process is launched, so one without a
            // cgroup never held a process. Any other scope without one cannot be ended: failed.
            None if matches!(node.state, State::Reserved | State::Cancelled)
                && node.identity.is_none() =>
            {
                Ok(())
            }
            None => Err(io::Error::other(
                "no cgroup was recorded for this scope, so it cannot be killed as a subtree",
            )),
        }
    }

    fn observe(&self, node: &NodeView) -> SubtreeState {
        match &node.cgroup {
            Some(aggregate) => cgroups::settle(aggregate, self.settle),
            None if matches!(node.state, State::Reserved | State::Cancelled)
                && node.identity.is_none() =>
            {
                SubtreeState::RecursivelyEmpty
            }
            None => SubtreeState::Unknown("no cgroup was recorded for this scope".to_owned()),
        }
    }
}

/// The fixture's view: one recorded process per scope, found again by its start time and ended through
/// a pidfd. It can end only that process. It does not see descendants that have left it, which is the
/// gap the PID namespace and the cgroup close and a fixture therefore cannot.
pub struct IdentitySubtree {
    probe: crate::recovery::LinuxProbe,
    boot_id: String,
    /// How long `observe` waits for a killed process to be gone. A kill is a request, not a result.
    pub settle: Duration,
}

impl IdentitySubtree {
    pub fn new() -> io::Result<IdentitySubtree> {
        let probe = crate::recovery::LinuxProbe::new(Path::new("/sys/fs/cgroup"), "");
        let boot_id = probe.boot_id()?;
        Ok(IdentitySubtree {
            probe,
            boot_id,
            settle: Duration::from_secs(3),
        })
    }

    /// The pin, when the process at `identity` is the one that was recorded.
    fn proven(&self, identity: &Identity) -> io::Result<Option<Box<dyn Pin>>> {
        if identity.boot_id != self.boot_id {
            return Ok(None);
        }
        let Some(pin) = self.probe.pin(identity.pid)? else {
            return Ok(None);
        };
        match pin.observed()? {
            Some(o) if o.start_time == identity.start_time => Ok(Some(pin)),
            _ => Ok(None),
        }
    }
}

impl Subtree for IdentitySubtree {
    fn terminate(&self, node: &NodeView) -> io::Result<()> {
        match node
            .identity
            .as_ref()
            .map(|i| self.proven(i))
            .transpose()?
            .flatten()
        {
            Some(pin) => pin.kill(),
            None => Ok(()),
        }
    }

    fn observe(&self, node: &NodeView) -> SubtreeState {
        let Some(identity) = &node.identity else {
            return SubtreeState::Unknown(
                "no process identity was recorded for this scope".to_owned(),
            );
        };
        let until = std::time::Instant::now() + self.settle;
        loop {
            match self.proven(identity) {
                Ok(None) => return SubtreeState::RecursivelyEmpty,
                Err(e) => return SubtreeState::Unknown(e.to_string()),
                Ok(Some(_)) if std::time::Instant::now() >= until => {
                    return SubtreeState::Live {
                        processes: std::num::NonZeroU64::new(1).unwrap(),
                    }
                }
                Ok(Some(_)) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }
}

pub struct ScopeTree {
    inner: Mutex<Inner>,
}

fn append(journal: &mut File, r: &Record) -> io::Result<()> {
    let mut line = serde_json::to_vec(r).map_err(io::Error::other)?;
    line.push(b'\n');
    journal.write_all(&line)?;
    journal.sync_data()
}

fn view(id: &str, n: &Node) -> NodeView {
    NodeView {
        id: id.to_owned(),
        parent: n.parent.clone(),
        depth: n.depth,
        state: n.state,
        generation: n.generation,
        identity: n.identity.clone(),
        cgroup: n.cgroup.clone(),
    }
}

impl Inner {
    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    fn descendants(&self, root: &str) -> Vec<String> {
        // Post-order: every child before its parent.
        let mut out = Vec::new();
        fn go(nodes: &BTreeMap<String, Node>, id: &str, out: &mut Vec<String>) {
            for (cid, c) in nodes {
                if c.parent.as_deref() == Some(id) {
                    go(nodes, cid, out);
                }
            }
            out.push(id.to_owned());
        }
        go(&self.nodes, root, &mut out);
        out
    }

    /// The transaction fencing `id`, when one does.
    fn fenced_by(&self, id: &str) -> Option<&String> {
        self.policy_fences
            .iter()
            .find(|(_, ids)| ids.contains(id))
            .map(|(txn, _)| txn)
    }

    fn apply(&mut self, r: &Record) {
        match r {
            Record::PolicyFence { txn, ids } => {
                self.policy_fences
                    .entry(txn.clone())
                    .or_default()
                    .extend(ids.iter().cloned());
            }
            Record::PolicyRelease { txn } => {
                self.policy_fences.remove(txn);
            }
            Record::Reserve {
                id, parent, depth, ..
            } => {
                self.nodes.insert(
                    id.clone(),
                    Node {
                        parent: parent.clone(),
                        depth: *depth,
                        state: State::Reserved,
                        generation: 1,
                        identity: None,
                        cgroup: None,
                    },
                );
            }
            Record::Identity { id, identity } => {
                if let Some(n) = self.nodes.get_mut(id) {
                    n.identity = Some(identity.clone());
                }
            }
            Record::Cgroup { id, aggregate } => {
                if let Some(n) = self.nodes.get_mut(id) {
                    n.cgroup = Some(aggregate.clone());
                }
            }
            Record::Activating { id } => self.set(id, State::Activating),
            Record::Active { id } => self.set(id, State::Active),
            Record::Cancelled { id } => self.set(id, State::Cancelled),
            Record::Closed { id } => self.set(id, State::Closed),
            Record::Closing { ids } => {
                for id in ids {
                    if let Some(n) = self.nodes.get_mut(id) {
                        n.generation += 1;
                        if !n.state.terminal() {
                            n.state = State::Closing;
                        }
                    }
                }
            }
        }
    }

    fn set(&mut self, id: &str, state: State) {
        if let Some(n) = self.nodes.get_mut(id) {
            n.state = state;
        }
    }

    fn record(&mut self, r: Record) -> Result<(), TreeRefusal> {
        append(&mut self.journal, &r)?;
        self.apply(&r);
        Ok(())
    }
}

impl ScopeTree {
    /// Open the tree in `dir`, replaying `scopes.jsonl`. A scope that was not `Closed` stays as the
    /// journal left it: a `Closing` scope keeps its fence, and nothing is `Active` in anyone's mind but
    /// the journal's until `recover` has closed it.
    pub fn open(dir: &Path) -> io::Result<ScopeTree> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("scopes.jsonl");
        let mut inner = Inner {
            nodes: BTreeMap::new(),
            journal: File::open("/dev/null")?,
            seq: 0,
            events: Vec::new(),
            policy_fences: BTreeMap::new(),
        };
        if path.exists() {
            let lines: Vec<String> = io::BufReader::new(File::open(&path)?)
                .lines()
                .collect::<Result<_, _>>()?;
            let last = lines.len().saturating_sub(1);
            for (n, line) in lines.iter().enumerate() {
                match serde_json::from_str::<Record>(line) {
                    Ok(r) => inner.apply(&r),
                    // A torn final line is a crash mid-append; any other bad line is not ours to guess at.
                    Err(_) if n == last => {}
                    Err(e) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("scopes.jsonl line {}: {e}", n + 1),
                        ))
                    }
                }
            }
        }
        inner.journal = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(ScopeTree {
            inner: Mutex::new(inner),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reserve a scope against a live parent. `parent: None` reserves a root.
    pub fn reserve(
        &self,
        id: &str,
        parent: Option<&str>,
        max_depth: u32,
    ) -> Result<Reservation, TreeRefusal> {
        let mut g = self.lock();
        if g.nodes.contains_key(id) {
            return Err(TreeRefusal::DuplicateScope(id.to_owned()));
        }
        let (depth, parent_generation) = match parent {
            None => (1, 0),
            Some(p) => {
                let pn = g
                    .nodes
                    .get(p)
                    .ok_or_else(|| TreeRefusal::UnknownScope(p.to_owned()))?;
                if pn.state != State::Active {
                    return Err(TreeRefusal::ParentNotActive {
                        parent: p.to_owned(),
                        state: pn.state,
                    });
                }
                if let Some(txn) = g.fenced_by(p) {
                    return Err(TreeRefusal::PolicyFenced {
                        scope: p.to_owned(),
                        txn: txn.clone(),
                    });
                }
                (pn.depth + 1, pn.generation)
            }
        };
        if depth > max_depth {
            return Err(TreeRefusal::DepthExceeded { depth, max_depth });
        }
        g.record(Record::Reserve {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            depth,
            parent_generation,
        })?;
        Ok(Reservation {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            parent_generation,
        })
    }

    /// Record the process the scope's launcher is. Needed before activation so a crash can find it.
    pub fn bind_identity(&self, r: &Reservation, identity: Identity) -> Result<(), TreeRefusal> {
        self.lock().record(Record::Identity {
            id: r.id.clone(),
            identity,
        })
    }

    pub fn bind_cgroup(&self, r: &Reservation, aggregate: PathBuf) -> Result<(), TreeRefusal> {
        self.lock().record(Record::Cgroup {
            id: r.id.clone(),
            aggregate,
        })
    }

    /// Release the held payload, ordered against closure. `release` runs inside the critical section,
    /// after the parent is checked live at the generation the child was reserved against and after
    /// `Activating` is journaled. If it returns an error the scope is `Cancelled` and stays in the
    /// inventory a closure terminates.
    pub fn activate<T>(
        &self,
        r: Reservation,
        release: impl FnOnce() -> io::Result<T>,
    ) -> Result<T, TreeRefusal> {
        let mut g = self.lock();
        let state = g
            .nodes
            .get(&r.id)
            .map(|n| n.state)
            .ok_or_else(|| TreeRefusal::UnknownScope(r.id.clone()))?;
        if state != State::Reserved {
            let seq = g.next_seq();
            g.events.push(Event::Refused {
                id: r.id.clone(),
                seq,
            });
            return Err(TreeRefusal::NotReserved {
                scope: r.id.clone(),
                state,
            });
        }
        // A policy fence holds a prepared child at its barrier: it is in the transaction's inventory,
        // and it is released only after the transaction commits, or never if it is terminated.
        let fenced = g
            .fenced_by(&r.id)
            .or_else(|| r.parent.as_deref().and_then(|p| g.fenced_by(p)))
            .cloned();
        if let Some(txn) = fenced {
            // The reservation is spent by this call, so the held child is never released.
            g.record(Record::Cancelled { id: r.id.clone() })?;
            let seq = g.next_seq();
            g.events.push(Event::Refused {
                id: r.id.clone(),
                seq,
            });
            return Err(TreeRefusal::PolicyFenced {
                scope: r.id.clone(),
                txn,
            });
        }
        if let Some(p) = &r.parent {
            let live = g.nodes.get(p).is_some_and(|pn| {
                pn.state == State::Active && pn.generation == r.parent_generation
            });
            if !live {
                g.record(Record::Cancelled { id: r.id.clone() })?;
                let seq = g.next_seq();
                g.events.push(Event::Refused {
                    id: r.id.clone(),
                    seq,
                });
                let state = g.nodes.get(p).map(|pn| pn.state);
                return Err(match state {
                    Some(state) if state != State::Active => TreeRefusal::ParentNotActive {
                        parent: p.clone(),
                        state,
                    },
                    _ => TreeRefusal::ParentGenerationChanged { parent: p.clone() },
                });
            }
        }
        g.record(Record::Activating { id: r.id.clone() })?;
        match release() {
            Ok(v) => {
                g.record(Record::Active { id: r.id.clone() })?;
                let seq = g.next_seq();
                g.events.push(Event::Activated {
                    id: r.id.clone(),
                    seq,
                });
                Ok(v)
            }
            Err(e) => {
                g.record(Record::Cancelled { id: r.id.clone() })?;
                Err(TreeRefusal::ReleaseFailed(e.to_string()))
            }
        }
    }

    /// Give up a reservation that will not be activated. The caller closes the barrier.
    pub fn cancel(&self, r: Reservation) -> Result<(), TreeRefusal> {
        let mut g = self.lock();
        match g.nodes.get(&r.id).map(|n| n.state) {
            Some(State::Reserved) => g.record(Record::Cancelled { id: r.id }),
            _ => Ok(()),
        }
    }

    /// Close admission for a scope and everything below it, then return the inventory to terminate. No
    /// activation is ordered after this returns. Calling it again for a scope already `Closing`
    /// returns the same inventory, so a retry after a failed or pending termination is the same call.
    pub fn close(&self, id: &str) -> Result<Closure, TreeRefusal> {
        let mut g = self.lock();
        if !g.nodes.contains_key(id) {
            return Err(TreeRefusal::UnknownScope(id.to_owned()));
        }
        let ids = g.descendants(id);
        let open: Vec<String> = ids
            .iter()
            .filter(|i| {
                !g.nodes[i.as_str()].state.terminal() && g.nodes[i.as_str()].state != State::Closing
            })
            .cloned()
            .collect();
        if !open.is_empty() {
            g.record(Record::Closing { ids: open.clone() })?;
            for i in &open {
                let seq = g.next_seq();
                g.events.push(Event::Fenced { id: i.clone(), seq });
            }
        }
        let nodes = ids
            .iter()
            .filter(|i| g.nodes[i.as_str()].state != State::Closed)
            .map(|i| view(i, &g.nodes[i.as_str()]))
            .collect();
        Ok(Closure {
            root: id.to_owned(),
            nodes,
        })
    }

    /// Terminate every scope of the closure and mark it `Closed` only once observed recursively empty.
    /// A scope that cannot be terminated or observed stays `Closing`: the report says pending or failed
    /// and the fence stays.
    pub fn finish(&self, closure: &Closure, subtree: &dyn Subtree) -> CloseReport {
        let mut outcomes = Vec::new();
        for node in &closure.nodes {
            let current = {
                let g = self.lock();
                view(&node.id, &g.nodes[&node.id])
            };
            let outcome = match subtree.terminate(&current) {
                Err(e) => Outcome::Failed(e.to_string()),
                Ok(()) => match subtree.observe(&current) {
                    SubtreeState::RecursivelyEmpty => match self.lock().record(Record::Closed {
                        id: node.id.clone(),
                    }) {
                        Ok(()) => Outcome::Closed,
                        Err(e) => Outcome::Failed(e.to_string()),
                    },
                    SubtreeState::Unknown(why) => Outcome::Failed(why),
                    live => Outcome::Pending(live),
                },
            };
            outcomes.push((node.id.clone(), outcome));
        }
        CloseReport { outcomes }
    }

    /// After a restart: nothing is adopted. Every scope that is not `Closed` or `Cancelled` is closed and
    /// its processes ended and observed. A recorded process is only signalled if `subtree` proves it is
    /// the one recorded.
    pub fn recover(&self, subtree: &dyn Subtree) -> Result<CloseReport, TreeRefusal> {
        let roots: Vec<String> = {
            let g = self.lock();
            g.nodes
                .iter()
                .filter(|(_, n)| !n.state.terminal())
                .filter(|(_, n)| {
                    n.parent
                        .as_ref()
                        .is_none_or(|p| g.nodes.get(p).is_none_or(|pn| pn.state.terminal()))
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        let mut outcomes = Vec::new();
        for root in roots {
            let closure = self.close(&root)?;
            outcomes.extend(self.finish(&closure, subtree).outcomes);
        }
        // A cancelled scope may still have a held process. End it too.
        let cancelled: Vec<NodeView> = {
            let g = self.lock();
            g.nodes
                .iter()
                .filter(|(_, n)| n.state == State::Cancelled && n.identity.is_some())
                .map(|(i, n)| view(i, n))
                .collect()
        };
        for node in cancelled {
            let outcome = match subtree.terminate(&node) {
                Err(e) => Outcome::Failed(e.to_string()),
                Ok(()) => match subtree.observe(&node) {
                    SubtreeState::RecursivelyEmpty => Outcome::Closed,
                    SubtreeState::Unknown(why) => Outcome::Failed(why),
                    live => Outcome::Pending(live),
                },
            };
            outcomes.push((node.id, outcome));
        }
        Ok(CloseReport { outcomes })
    }

    /// Fence `root` and everything below it for a policy-tightening transaction, durably, before this
    /// returns. Every prepared (`Reserved`) and activated scope is in the inventory returned. Calling it
    /// again for the same transaction extends the fence to scopes that appeared since, so a retry after
    /// a restart is the same call.
    pub fn fence_policy(&self, txn: &str, root: &str) -> Result<Vec<NodeView>, TreeRefusal> {
        let mut g = self.lock();
        if !g.nodes.contains_key(root) {
            return Err(TreeRefusal::UnknownScope(root.to_owned()));
        }
        let ids = g.descendants(root);
        let have = g.policy_fences.get(txn);
        let new: Vec<String> = ids
            .iter()
            .filter(|i| !have.is_some_and(|h| h.contains(*i)))
            .cloned()
            .collect();
        if !new.is_empty() {
            g.record(Record::PolicyFence {
                txn: txn.to_owned(),
                ids: new,
            })?;
        }
        Ok(ids.iter().map(|i| view(i, &g.nodes[i.as_str()])).collect())
    }

    /// Lift a transaction's fence, durably. Only the transaction commit (or an explicit abandon) calls it.
    pub fn release_policy_fence(&self, txn: &str) -> Result<(), TreeRefusal> {
        let mut g = self.lock();
        if g.policy_fences.contains_key(txn) {
            g.record(Record::PolicyRelease {
                txn: txn.to_owned(),
            })?;
        }
        Ok(())
    }

    /// Transaction -> the scopes it fences now.
    pub fn policy_fences(&self) -> BTreeMap<String, Vec<String>> {
        self.lock()
            .policy_fences
            .iter()
            .map(|(t, ids)| (t.clone(), ids.iter().cloned().collect()))
            .collect()
    }

    /// The transaction fencing `id`, when one does.
    pub fn policy_fence_of(&self, id: &str) -> Option<String> {
        self.lock().fenced_by(id).cloned()
    }

    pub fn state(&self, id: &str) -> Option<State> {
        self.lock().nodes.get(id).map(|n| n.state)
    }

    pub fn node(&self, id: &str) -> Option<NodeView> {
        self.lock().nodes.get(id).map(|n| view(id, n))
    }

    pub fn snapshot(&self) -> Vec<NodeView> {
        let g = self.lock();
        g.nodes.iter().map(|(i, n)| view(i, n)).collect()
    }

    pub fn events(&self) -> Vec<Event> {
        self.lock().events.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> (tempfile::TempDir, ScopeTree) {
        let dir = tempfile::tempdir().unwrap();
        let t = ScopeTree::open(dir.path()).unwrap();
        (dir, t)
    }

    #[test]
    fn a_child_is_reserved_only_against_an_active_parent_and_inside_the_depth() {
        let (_d, t) = tree();
        let root = t.reserve("r", None, 3).unwrap();
        assert!(matches!(
            t.reserve("c", Some("r"), 3),
            Err(TreeRefusal::ParentNotActive { .. })
        ));
        t.activate(root, || Ok(())).unwrap();
        let c = t.reserve("c", Some("r"), 3).unwrap();
        t.activate(c, || Ok(())).unwrap();
        let g = t.reserve("g", Some("c"), 3).unwrap();
        t.activate(g, || Ok(())).unwrap();
        assert_eq!(
            t.reserve("x", Some("g"), 3).unwrap_err(),
            TreeRefusal::DepthExceeded {
                depth: 4,
                max_depth: 3
            }
        );
        assert_eq!(
            t.reserve("c", Some("r"), 3).unwrap_err(),
            TreeRefusal::DuplicateScope("c".into())
        );
    }

    #[test]
    fn closure_fences_the_subtree_and_a_reserved_child_can_never_be_released() {
        let (_d, t) = tree();
        let r = t.reserve("r", None, 3).unwrap();
        t.activate(r, || Ok(())).unwrap();
        let held = t.reserve("c", Some("r"), 3).unwrap();
        let closure = t.close("r").unwrap();
        assert_eq!(
            closure
                .nodes
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            ["c", "r"],
            "children first"
        );
        let mut released = false;
        let err = t.activate(held, || {
            released = true;
            Ok(())
        });
        assert!(err.is_err());
        assert!(!released, "the release must not run after closure");
        assert!(matches!(
            t.reserve("late", Some("r"), 3),
            Err(TreeRefusal::ParentNotActive {
                state: State::Closing,
                ..
            })
        ));
    }

    #[test]
    fn a_failed_release_cancels_and_a_torn_journal_tail_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        {
            let t = ScopeTree::open(dir.path()).unwrap();
            let r = t.reserve("r", None, 2).unwrap();
            let err = t
                .activate(r, || {
                    Err::<(), _>(io::Error::from_raw_os_error(libc::EPIPE))
                })
                .unwrap_err();
            assert!(matches!(err, TreeRefusal::ReleaseFailed(_)));
            assert_eq!(t.state("r"), Some(State::Cancelled));
        }
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.path().join("scopes.jsonl"))
            .unwrap();
        f.write_all(b"{\"rec\":\"clos").unwrap();
        let t = ScopeTree::open(dir.path()).unwrap();
        assert_eq!(t.state("r"), Some(State::Cancelled));
        // A bad line in the middle is not a torn tail.
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.path().join("scopes.jsonl"))
            .unwrap();
        f.write_all(b"\n{\"rec\":\"reserve\",\"id\":\"z\",\"parent\":null,\"depth\":1,\"parent_generation\":0}\n").unwrap();
        assert!(ScopeTree::open(dir.path()).is_err());
    }

    #[test]
    fn a_closing_fence_and_a_possibly_released_scope_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        {
            let t = ScopeTree::open(dir.path()).unwrap();
            let r = t.reserve("r", None, 3).unwrap();
            t.activate(r, || Ok(())).unwrap();
            let c = t.reserve("c", Some("r"), 3).unwrap();
            // Crash inside the release: Activating is journaled, Active never is.
            let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = t.activate(c, || -> io::Result<()> {
                    panic!("daemon dies mid-release")
                });
            }));
            assert!(crashed.is_err());
            t.close("r").unwrap();
        }
        let t = ScopeTree::open(dir.path()).unwrap();
        assert_eq!(t.state("r"), Some(State::Closing), "the fence is still up");
        assert!(matches!(
            t.reserve("late", Some("r"), 3),
            Err(TreeRefusal::ParentNotActive { .. })
        ));
        // `c` was Activating when the fence was written, so the fence holds it too, as possibly running.
        assert_eq!(t.state("c"), Some(State::Closing));
    }
}
