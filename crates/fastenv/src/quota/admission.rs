// quota/admission.rs — atomic, ancestor-charged resource reservations.
//
// Canonical docs:
//   - docs/technical/runtime-architecture/04-fastenv-service.md ("Admission and quotas")
//   - crates/fastenv/docs/service-seam.md ("Admission and volumes, as implemented")
//
// The ledger is the one place that decides whether work fits. A reservation names a
// holder (an incarnation, a pull, a stream, a log, a state record), a grant node and
// an amount in every dimension of `Resources`. Rules, all fail closed:
//
//   1. A reservation is charged to its node AND every ancestor up to the domain, in one
//      step. If any one of them lacks room the whole reservation is refused and
//      nothing is charged. A child grant therefore cannot create capacity by
//      delegation: its siblings and its parent see its usage.
//   2. The domain keeps a control-plane reserve and a cleanup/denial headroom out of
//      what work may use. Work is limited to capacity - control_plane - headroom.
//      Terminal events, denial records and cleanup draw only from the headroom pool,
//      which work can never reach. A headroom that cannot hold one record and one log
//      line is refused at open.
//   3. Prepared, running and stopping workloads all hold their reservation. The
//      amount is released only by `release` (or `reconcile` with a complete live set).
//      A phase never moves backwards.
//   4. A reservation is durable before `reserve` returns Ok. If the state cannot be
//      written the reservation is refused (`persistence-failed`) and nothing is
//      charged. If a release cannot be written the reservation stays charged: capacity
//      is never freed on an outcome that is not durable.
//   5. A workload with no memory, pids, cpu or disk limit, a limit of zero, a cgroup
//      controller that is absent, or a disk guarantee the host has not proven, is
//      refused before any charge.
//
// What this is not: it does not create cgroups (`run_cgroup`), it does not enforce a
// disk bound (`StorageCapability` never reports `Hard` today), and no server calls it
// yet. Usage is recomputed from the reservations on every check, never kept as a
// counter that could drift from them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::durable::{Store, StoreError};
use crate::backend::{Limits as SpecLimits, Refusal};
use crate::run_cgroup::{self, Limits as CgroupLimits};

/// The id of the domain node every grant descends from.
pub const DOMAIN: &str = "domain";

// ---- dimensions ---------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dim {
    MemoryBytes,
    CpuMillis,
    Pids,
    /// Incarnations in prepared, running or stopping.
    Containers,
    Pulls,
    ExpandedBytes,
    WritableBytes,
    LogBytes,
    Records,
    Streams,
    Connections,
    NetworkBufferBytes,
}

impl Dim {
    pub const ALL: [Dim; 12] = [
        Dim::MemoryBytes,
        Dim::CpuMillis,
        Dim::Pids,
        Dim::Containers,
        Dim::Pulls,
        Dim::ExpandedBytes,
        Dim::WritableBytes,
        Dim::LogBytes,
        Dim::Records,
        Dim::Streams,
        Dim::Connections,
        Dim::NetworkBufferBytes,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Dim::MemoryBytes => "memory_bytes",
            Dim::CpuMillis => "cpu_millis",
            Dim::Pids => "pids",
            Dim::Containers => "containers",
            Dim::Pulls => "pulls",
            Dim::ExpandedBytes => "expanded_bytes",
            Dim::WritableBytes => "writable_bytes",
            Dim::LogBytes => "log_bytes",
            Dim::Records => "records",
            Dim::Streams => "streams",
            Dim::Connections => "connections",
            Dim::NetworkBufferBytes => "network_buffer_bytes",
        }
    }

    /// The request field a refusal names for this dimension.
    fn field(self) -> String {
        match self {
            Dim::MemoryBytes => "limits.memory_bytes".to_owned(),
            Dim::CpuMillis => "limits.cpus".to_owned(),
            Dim::Pids => "limits.pids".to_owned(),
            Dim::WritableBytes => "limits.disk_bytes".to_owned(),
            other => format!("admission.{}", other.name()),
        }
    }
}

/// An amount in every dimension. A missing dimension is zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Resources {
    pub memory_bytes: u64,
    pub cpu_millis: u64,
    pub pids: u64,
    pub containers: u64,
    pub pulls: u64,
    pub expanded_bytes: u64,
    pub writable_bytes: u64,
    pub log_bytes: u64,
    pub records: u64,
    pub streams: u64,
    pub connections: u64,
    pub network_buffer_bytes: u64,
}

impl Resources {
    pub fn get(&self, d: Dim) -> u64 {
        match d {
            Dim::MemoryBytes => self.memory_bytes,
            Dim::CpuMillis => self.cpu_millis,
            Dim::Pids => self.pids,
            Dim::Containers => self.containers,
            Dim::Pulls => self.pulls,
            Dim::ExpandedBytes => self.expanded_bytes,
            Dim::WritableBytes => self.writable_bytes,
            Dim::LogBytes => self.log_bytes,
            Dim::Records => self.records,
            Dim::Streams => self.streams,
            Dim::Connections => self.connections,
            Dim::NetworkBufferBytes => self.network_buffer_bytes,
        }
    }

    pub fn with(mut self, d: Dim, v: u64) -> Resources {
        *match d {
            Dim::MemoryBytes => &mut self.memory_bytes,
            Dim::CpuMillis => &mut self.cpu_millis,
            Dim::Pids => &mut self.pids,
            Dim::Containers => &mut self.containers,
            Dim::Pulls => &mut self.pulls,
            Dim::ExpandedBytes => &mut self.expanded_bytes,
            Dim::WritableBytes => &mut self.writable_bytes,
            Dim::LogBytes => &mut self.log_bytes,
            Dim::Records => &mut self.records,
            Dim::Streams => &mut self.streams,
            Dim::Connections => &mut self.connections,
            Dim::NetworkBufferBytes => &mut self.network_buffer_bytes,
        } = v;
        self
    }

    pub fn is_zero(&self) -> bool {
        *self == Resources::default()
    }

    /// Per-dimension sum, or the dimension that overflowed.
    fn checked_add(&self, o: &Resources) -> Result<Resources, Dim> {
        let mut out = *self;
        for d in Dim::ALL {
            let v = self.get(d).checked_add(o.get(d)).ok_or(d)?;
            out = out.with(d, v);
        }
        Ok(out)
    }

    /// Per-dimension `self - o`, or the dimension that would go negative.
    fn checked_sub(&self, o: &Resources) -> Result<Resources, Dim> {
        let mut out = *self;
        for d in Dim::ALL {
            let v = self.get(d).checked_sub(o.get(d)).ok_or(d)?;
            out = out.with(d, v);
        }
        Ok(out)
    }

    /// The first dimension in which `self` exceeds `limit`.
    fn exceeds(&self, limit: &Resources) -> Option<Dim> {
        Dim::ALL.into_iter().find(|d| self.get(*d) > limit.get(*d))
    }
}

// ---- configuration, nodes and reservations -------------------------------------

/// What one trust domain has, and what work may never touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainConfig {
    pub capacity: Resources,
    /// Held for the service itself (journal, relays, supervision).
    pub control_plane: Resources,
    /// Held for terminal events, denial records and cleanup.
    pub headroom: Resources,
}

impl DomainConfig {
    /// What work may use: capacity minus both reserves.
    pub fn work_budget(&self) -> Result<Resources, AdmissionError> {
        let held = self
            .control_plane
            .checked_add(&self.headroom)
            .map_err(|d| invalid("domain", &format!("reserves overflow in {}", d.name())))?;
        self.capacity.checked_sub(&held).map_err(|d| {
            invalid(
                "domain",
                &format!(
                    "the control-plane reserve and the headroom exceed the capacity in {}",
                    d.name()
                ),
            )
        })
    }

    fn validate(&self) -> Result<(), AdmissionError> {
        self.work_budget()?;
        if self.headroom.records == 0 || self.headroom.log_bytes == 0 {
            return Err(invalid(
                "headroom",
                "the headroom must hold at least one record and one log byte, or a denial \
                 and a terminal event could not be kept",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Workload,
    Pull,
    Stream,
    Log,
    State,
    /// One incarnation's bounded TCP relay: its setup-time pairs, the buffer
    /// each one holds in each direction, and the agent process inside the job
    /// (`relay::Setup::open`).
    Relay,
}

/// The lifecycle phase a workload reservation is held in. All three are charged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Prepared,
    Running,
    Stopping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// Counted against the grant chain and the work budget.
    Work,
    /// Drawn from the headroom pool only. For denial records, terminal events, cleanup.
    Cleanup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reservation {
    pub holder: String,
    pub node: String,
    pub kind: Kind,
    pub class: Class,
    pub phase: Option<Phase>,
    pub amount: Resources,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Node {
    parent: Option<String>,
    limits: Resources,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct State {
    version: u32,
    config: DomainConfig,
    nodes: BTreeMap<String, Node>,
    reservations: BTreeMap<String, Reservation>,
}

/// A request to reserve.
#[derive(Debug, Clone)]
pub struct ReserveRequest {
    pub holder: String,
    pub node: String,
    pub kind: Kind,
    pub class: Class,
    pub amount: Resources,
}

// ---- refusals ----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionError {
    /// A budget on the chain from the node to the domain lacks room.
    Exhausted {
        node: String,
        dim: Dim,
        limit: u64,
        in_use: u64,
        requested: u64,
    },
    /// The cleanup headroom lacks room.
    HeadroomExhausted {
        dim: Dim,
        limit: u64,
        in_use: u64,
        requested: u64,
    },
    /// A required cgroup controller is absent.
    CgroupUnavailable { detail: String },
    /// A workload limit is missing or zero.
    UnboundedLimit { field: String },
    /// A hard disk guarantee the host has not proven.
    UnsupportedDiskGuarantee,
    /// A malformed id, a wider child, a duplicate, an empty reservation, a backward phase.
    Invalid { field: String, reason: String },
    /// A holder is already reserved with different terms.
    HolderConflict { holder: String },
    /// The state cannot be written. New work is refused.
    PersistenceFailed(String),
    /// The state file does not parse. Nothing is reset.
    Corrupt(String),
    /// Another process holds the ledger.
    Locked(String),
    /// A reconcile without a complete live inventory.
    InventoryIncomplete,
}

fn invalid(field: &str, reason: &str) -> AdmissionError {
    AdmissionError::Invalid {
        field: field.to_owned(),
        reason: reason.to_owned(),
    }
}

impl AdmissionError {
    /// The refusal a `Backend` reports. Every variant is a refusal by name.
    pub fn refusal(&self) -> Refusal {
        match self {
            AdmissionError::Exhausted {
                node,
                dim,
                limit,
                in_use,
                requested,
            } => Refusal::new(
                &dim.field(),
                &format!(
                    "budget-exhausted: grant {node} {} has {in_use} of {limit} in use, {requested} requested",
                    dim.name()
                ),
                None,
            ),
            AdmissionError::HeadroomExhausted {
                dim,
                limit,
                in_use,
                requested,
            } => Refusal::new(
                &dim.field(),
                &format!(
                    "headroom-exhausted: cleanup {} has {in_use} of {limit} in use, {requested} requested",
                    dim.name()
                ),
                None,
            ),
            AdmissionError::CgroupUnavailable { detail } => Refusal::new(
                "limits",
                &format!("cgroup-unavailable: {detail}"),
                Some("cgroup-controllers"),
            ),
            AdmissionError::UnboundedLimit { field } => {
                Refusal::new(field, "unbounded-limit: a workload must declare a limit above zero", None)
            }
            AdmissionError::UnsupportedDiskGuarantee => Refusal::new(
                "limits.disk_bytes",
                "unsupported-disk-guarantee: the host has not proven a hard disk bound",
                Some("disk:hard"),
            ),
            AdmissionError::Invalid { field, reason } => Refusal::new(field, reason, None),
            AdmissionError::HolderConflict { holder } => Refusal::new(
                "holder",
                &format!("holder-conflict: {holder} is reserved with different terms"),
                None,
            ),
            AdmissionError::PersistenceFailed(m) => {
                Refusal::new("journal", &format!("persistence-failed: {m}"), None)
            }
            AdmissionError::Corrupt(m) => Refusal::new("journal", &format!("corrupt: {m}"), None),
            AdmissionError::Locked(m) => Refusal::new("journal", &format!("locked: {m}"), None),
            AdmissionError::InventoryIncomplete => Refusal::new(
                "reconcile",
                "inventory-incomplete: reservations are released only against a complete live set",
                None,
            ),
        }
    }
}

impl std::fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.refusal())
    }
}

impl std::error::Error for AdmissionError {}

fn from_store(e: StoreError) -> AdmissionError {
    match e {
        StoreError::Locked(p) => AdmissionError::Locked(p.display().to_string()),
        StoreError::Corrupt(m) => AdmissionError::Corrupt(m),
        StoreError::Io(e) => AdmissionError::PersistenceFailed(e.to_string()),
    }
}

// ---- audit ----------------------------------------------------------------------

/// A broken invariant found by `Ledger::audit`, which recomputes from the reservations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Violation {
    /// A node's subtree uses more than its limit.
    Oversubscribed {
        node: String,
        dim: Dim,
        used: u64,
        limit: u64,
    },
    /// The cleanup pool uses more than the headroom.
    HeadroomOversubscribed { dim: Dim, used: u64, limit: u64 },
    /// A grant's limit is wider than its parent's.
    ChildWiderThanParent { node: String, dim: Dim },
    /// A reservation names a node that does not exist.
    OrphanReservation { holder: String },
}

/// Test-only removal of an enforcement mechanism, as in `journal::Defeat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Defeat {
    None,
    /// Charge and check only the reservation's own node, not its ancestors.
    SkipAncestors,
}

// ---- storage capability and workload admission -----------------------------------

/// What the host has proven about bounding disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageCapability {
    /// Usage is polled. A writer can pass its budget between two polls.
    Observed,
    /// A kernel- or filesystem-enforced byte and inode bound (rootless tmpfs in
    /// user namespace, or verified project quota partition).
    Hard,
}

impl StorageCapability {
    /// The capability this crate has proven on an unadorned host directory tree.
    pub const PROVEN_TODAY: StorageCapability = StorageCapability::Observed;

    pub fn is_hard(self) -> bool {
        self == StorageCapability::Hard
    }

    pub fn from_mechanism(mechanism: super::bounded_scratch::StorageMechanism) -> Self {
        match mechanism {
            super::bounded_scratch::StorageMechanism::RootlessTmpfs
            | super::bounded_scratch::StorageMechanism::ProjectQuota => StorageCapability::Hard,
            _ => StorageCapability::Observed,
        }
    }

    pub fn from_enforcement_mode(mode: super::bounded_scratch::EnforcementMode) -> Self {
        match mode {
            super::bounded_scratch::EnforcementMode::HardBound => StorageCapability::Hard,
            super::bounded_scratch::EnforcementMode::ObservedPollingDefeat => {
                StorageCapability::Observed
            }
        }
    }
}

/// What the caller asks of disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskGuarantee {
    Observed,
    Hard,
}

/// The reservation a workload's limits ask for. Every bound must be present and above
/// zero, or the workload would be unbounded in that dimension.
pub fn workload_request(limits: &SpecLimits) -> Result<Resources, AdmissionError> {
    let need = |v: Option<u64>, field: &str| match v {
        Some(n) if n > 0 => Ok(n),
        _ => Err(AdmissionError::UnboundedLimit {
            field: field.to_owned(),
        }),
    };
    let memory = need(limits.memory_bytes, "limits.memory_bytes")?;
    let pids = need(limits.pids, "limits.pids")?;
    let disk = need(limits.disk_bytes, "limits.disk_bytes")?;
    let cpus = match limits.cpus {
        Some(c) if c.is_finite() && c > 0.0 => c,
        _ => {
            return Err(AdmissionError::UnboundedLimit {
                field: "limits.cpus".to_owned(),
            })
        }
    };
    Ok(Resources {
        memory_bytes: memory,
        pids,
        writable_bytes: disk,
        cpu_millis: (cpus * 1000.0).ceil() as u64,
        containers: 1,
        ..Resources::default()
    })
}

// ---- the ledger -------------------------------------------------------------------

pub struct Ledger {
    store: Store,
    state: Mutex<State>,
    defeat_skip_ancestors: AtomicBool,
}

impl std::fmt::Debug for Ledger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ledger")
            .field("dir", &self.store.dir())
            .finish()
    }
}

fn valid_id(field: &str, id: &str) -> Result<(), AdmissionError> {
    let ok = !id.is_empty()
        && id.len() <= 200
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-' | '/'));
    if ok {
        Ok(())
    } else {
        Err(invalid(
            field,
            "an id is 1 to 200 characters of letters, digits and . _ : - /",
        ))
    }
}

impl State {
    fn chain(&self, node: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = Some(node.to_owned());
        while let Some(n) = cur {
            cur = self.nodes.get(&n).and_then(|x| x.parent.clone());
            out.push(n);
            if out.len() > 4096 {
                break;
            }
        }
        out
    }

    /// Work usage of `node`'s whole subtree, recomputed.
    fn subtree_usage(&self, node: &str) -> Result<Resources, Dim> {
        let mut sum = Resources::default();
        for r in self.reservations.values() {
            if r.class == Class::Work && self.chain(&r.node).iter().any(|n| n == node) {
                sum = sum.checked_add(&r.amount)?;
            }
        }
        Ok(sum)
    }

    fn cleanup_usage(&self) -> Result<Resources, Dim> {
        let mut sum = Resources::default();
        for r in self
            .reservations
            .values()
            .filter(|r| r.class == Class::Cleanup)
        {
            sum = sum.checked_add(&r.amount)?;
        }
        Ok(sum)
    }
}

impl Ledger {
    /// Open or create the ledger in `dir`. A stored ledger with another config is
    /// refused: a changed capacity is an explicit decision, never an implicit reopen.
    pub fn open(dir: &Path, config: DomainConfig) -> Result<Ledger, AdmissionError> {
        config.validate()?;
        let (store, stored) = Store::open::<State>(dir, "admission").map_err(from_store)?;
        let state = match stored {
            Some(s) => {
                if s.version != 1 {
                    return Err(AdmissionError::Corrupt(format!(
                        "unknown state version {}",
                        s.version
                    )));
                }
                if s.config != config {
                    return Err(invalid(
                        "domain",
                        "config-changed: the stored domain configuration differs from the one given",
                    ));
                }
                s
            }
            None => {
                let mut nodes = BTreeMap::new();
                nodes.insert(
                    DOMAIN.to_owned(),
                    Node {
                        parent: None,
                        limits: config.work_budget()?,
                    },
                );
                let s = State {
                    version: 1,
                    config,
                    nodes,
                    reservations: BTreeMap::new(),
                };
                store.write(&s).map_err(from_store)?;
                s
            }
        };
        Ok(Ledger {
            store,
            state: Mutex::new(state),
            defeat_skip_ancestors: AtomicBool::new(false),
        })
    }

    /// Test-only: remove one enforcement mechanism so a defeat run can show the audit
    /// catches the violation it allows.
    pub fn set_defeat(&self, d: Defeat) {
        self.defeat_skip_ancestors
            .store(d == Defeat::SkipAncestors, Ordering::SeqCst);
    }

    /// Test hook: make the next writes fail.
    pub fn set_write_failure(&self, on: bool) {
        self.store.set_write_failure(on);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A poisoned lock means a panic mid-update. The state in memory was only ever
        // replaced after a successful write, so it is still a state that was stored.
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn commit(&self, guard: &mut State, next: State) -> Result<(), AdmissionError> {
        self.store.write(&next).map_err(from_store)?;
        *guard = next;
        Ok(())
    }

    /// Add a grant under `parent`. Its limits may not exceed the parent's in any
    /// dimension. A grant has no capacity of its own: its use is charged up its chain.
    pub fn add_grant(
        &self,
        parent: &str,
        id: &str,
        limits: Resources,
    ) -> Result<(), AdmissionError> {
        valid_id("grant", id)?;
        let mut g = self.lock();
        let Some(p) = g.nodes.get(parent) else {
            return Err(invalid(
                "grant",
                "unknown-parent: the parent grant does not exist",
            ));
        };
        if g.nodes.contains_key(id) {
            return Err(invalid("grant", "already-exists: the grant id is taken"));
        }
        if let Some(d) = limits.exceeds(&p.limits) {
            return Err(invalid(
                "grant",
                &format!(
                    "wider-than-parent: {} {} exceeds the parent's {}",
                    d.name(),
                    limits.get(d),
                    p.limits.get(d)
                ),
            ));
        }
        let mut next = g.clone();
        next.nodes.insert(
            id.to_owned(),
            Node {
                parent: Some(parent.to_owned()),
                limits,
            },
        );
        self.commit(&mut g, next)
    }

    /// Reserve atomically. Idempotent for a repeated identical request.
    pub fn reserve(&self, req: ReserveRequest) -> Result<Reservation, AdmissionError> {
        valid_id("holder", &req.holder)?;
        if req.amount.is_zero() {
            return Err(invalid(
                "reservation",
                "empty: a reservation must ask for something",
            ));
        }
        let mut g = self.lock();
        if !g.nodes.contains_key(&req.node) {
            return Err(invalid("grant", "unknown-grant: the grant does not exist"));
        }
        let node = if req.class == Class::Cleanup {
            DOMAIN.to_owned()
        } else {
            req.node.clone()
        };
        let wanted = Reservation {
            holder: req.holder.clone(),
            node,
            kind: req.kind,
            class: req.class,
            phase: (req.kind == Kind::Workload).then_some(Phase::Prepared),
            amount: req.amount,
        };
        if let Some(existing) = g.reservations.get(&req.holder) {
            let same = existing.node == wanted.node
                && existing.kind == wanted.kind
                && existing.class == wanted.class
                && existing.amount == wanted.amount;
            return if same {
                Ok(existing.clone())
            } else {
                Err(AdmissionError::HolderConflict { holder: req.holder })
            };
        }
        let overflow = |d: Dim| invalid("reservation", &format!("overflow in {}", d.name()));
        match wanted.class {
            Class::Work => {
                let chain = if self.defeat_skip_ancestors.load(Ordering::SeqCst) {
                    vec![wanted.node.clone()]
                } else {
                    g.chain(&wanted.node)
                };
                for n in chain {
                    let limit = g.nodes[&n].limits;
                    let used = g.subtree_usage(&n).map_err(overflow)?;
                    let total = used.checked_add(&wanted.amount).map_err(overflow)?;
                    if let Some(dim) = total.exceeds(&limit) {
                        return Err(AdmissionError::Exhausted {
                            node: n,
                            dim,
                            limit: limit.get(dim),
                            in_use: used.get(dim),
                            requested: wanted.amount.get(dim),
                        });
                    }
                }
            }
            Class::Cleanup => {
                let limit = g.config.headroom;
                let used = g.cleanup_usage().map_err(overflow)?;
                let total = used.checked_add(&wanted.amount).map_err(overflow)?;
                if let Some(dim) = total.exceeds(&limit) {
                    return Err(AdmissionError::HeadroomExhausted {
                        dim,
                        limit: limit.get(dim),
                        in_use: used.get(dim),
                        requested: wanted.amount.get(dim),
                    });
                }
            }
        }
        let mut next = g.clone();
        next.reservations.insert(req.holder, wanted.clone());
        self.commit(&mut g, next)?;
        Ok(wanted)
    }

    /// Move a workload reservation forward: prepared, running, stopping. The charge is
    /// unchanged. A move backwards, or on a holder that is not a workload, is refused.
    pub fn set_phase(&self, holder: &str, to: Phase) -> Result<(), AdmissionError> {
        let mut g = self.lock();
        let Some(r) = g.reservations.get(holder) else {
            return Err(invalid(
                "holder",
                "unknown-holder: nothing is reserved for it",
            ));
        };
        let Some(from) = r.phase else {
            return Err(invalid(
                "holder",
                "not-a-workload: only a workload has a phase",
            ));
        };
        if to < from {
            return Err(invalid(
                "phase",
                &format!("phase-backwards: {from:?} cannot move to {to:?}"),
            ));
        }
        if to == from {
            return Ok(());
        }
        let mut next = g.clone();
        if let Some(r) = next.reservations.get_mut(holder) {
            r.phase = Some(to);
        }
        self.commit(&mut g, next)
    }

    /// Release an incarnation's reservation, once its cgroup cleanup is
    /// confirmed: only [`crate::recovery::confirm_cleanup`] and
    /// [`crate::recovery::confirm_members_gone`] build the proof. Returns false
    /// if there was none. If the release cannot be made durable the reservation
    /// stays charged and this returns an error: capacity is never freed on an
    /// outcome that is not stored.
    pub fn release(
        &self,
        holder: &str,
        _cleaned: &crate::recovery::CleanupProof,
    ) -> Result<bool, AdmissionError> {
        self.release_holder(holder)
    }

    /// Release the reservation of a holder that owns no cgroup: a replica, a
    /// relay budget, a stream slot, a log spool, a volume. An incarnation never
    /// takes this path (`tests/release_confirms_cleanup.rs` names every caller).
    pub fn release_uncgrouped(&self, holder: &str) -> Result<bool, AdmissionError> {
        self.release_holder(holder)
    }

    /// Lower one holder's charge to `to`, for a holder whose need has shrunk:
    /// a closed log spool keeps only the bytes it still holds. Every dimension
    /// of `to` must be at most the current charge, so a shrink can never take
    /// capacity and is never refused by a budget. A raise is refused as
    /// `shrink-raises` and changes nothing. Returns false if nothing is
    /// reserved for `holder`. If the lower charge cannot be made durable the
    /// old charge stays: capacity is never freed on an outcome that is not
    /// stored.
    pub fn shrink(&self, holder: &str, to: Resources) -> Result<bool, AdmissionError> {
        let mut g = self.lock();
        let Some(r) = g.reservations.get(holder) else {
            return Ok(false);
        };
        if let Some(d) = to.exceeds(&r.amount) {
            return Err(invalid(
                "reservation",
                &format!(
                    "shrink-raises: {} {} is above the charged {}",
                    d.name(),
                    to.get(d),
                    r.amount.get(d)
                ),
            ));
        }
        if to == r.amount {
            return Ok(true);
        }
        let mut next = g.clone();
        if let Some(r) = next.reservations.get_mut(holder) {
            r.amount = to;
        }
        self.commit(&mut g, next)?;
        Ok(true)
    }

    fn release_holder(&self, holder: &str) -> Result<bool, AdmissionError> {
        let mut g = self.lock();
        if !g.reservations.contains_key(holder) {
            return Ok(false);
        }
        let mut next = g.clone();
        next.reservations.remove(holder);
        self.commit(&mut g, next)?;
        Ok(true)
    }

    /// After a crash: release every reservation whose holder is not in `live`. The
    /// caller must have built `live` from a complete inventory (the journal's live
    /// incarnations, open pulls and streams, existing volumes). An incomplete inventory
    /// releases nothing. Returns the holders released.
    pub fn reconcile(
        &self,
        live: &BTreeSet<String>,
        inventory_complete: bool,
    ) -> Result<Vec<String>, AdmissionError> {
        if !inventory_complete {
            return Err(AdmissionError::InventoryIncomplete);
        }
        let mut g = self.lock();
        let gone: Vec<String> = g
            .reservations
            .keys()
            .filter(|h| !live.contains(*h))
            .cloned()
            .collect();
        if gone.is_empty() {
            return Ok(gone);
        }
        let mut next = g.clone();
        for h in &gone {
            next.reservations.remove(h);
        }
        self.commit(&mut g, next)?;
        Ok(gone)
    }

    /// Work usage of a grant's subtree.
    pub fn usage(&self, node: &str) -> Option<Resources> {
        let g = self.lock();
        g.nodes
            .contains_key(node)
            .then(|| g.subtree_usage(node).ok())?
    }

    pub fn cleanup_usage(&self) -> Resources {
        self.lock().cleanup_usage().unwrap_or_default()
    }

    pub fn reservation(&self, holder: &str) -> Option<Reservation> {
        self.lock().reservations.get(holder).cloned()
    }

    pub fn holders(&self) -> BTreeSet<String> {
        self.lock().reservations.keys().cloned().collect()
    }

    /// Recompute every invariant from the reservations. Empty means the ledger holds.
    pub fn audit(&self) -> Vec<Violation> {
        let g = self.lock();
        let mut out = Vec::new();
        for (id, n) in &g.nodes {
            if let Some(p) = n.parent.as_ref().and_then(|p| g.nodes.get(p)) {
                if let Some(dim) = n.limits.exceeds(&p.limits) {
                    out.push(Violation::ChildWiderThanParent {
                        node: id.clone(),
                        dim,
                    });
                }
            }
            match g.subtree_usage(id) {
                Ok(used) => {
                    if let Some(dim) = used.exceeds(&n.limits) {
                        out.push(Violation::Oversubscribed {
                            node: id.clone(),
                            dim,
                            used: used.get(dim),
                            limit: n.limits.get(dim),
                        });
                    }
                }
                Err(dim) => out.push(Violation::Oversubscribed {
                    node: id.clone(),
                    dim,
                    used: u64::MAX,
                    limit: n.limits.get(dim),
                }),
            }
        }
        match g.cleanup_usage() {
            Ok(used) => {
                if let Some(dim) = used.exceeds(&g.config.headroom) {
                    out.push(Violation::HeadroomOversubscribed {
                        dim,
                        used: used.get(dim),
                        limit: g.config.headroom.get(dim),
                    });
                }
            }
            Err(dim) => out.push(Violation::HeadroomOversubscribed {
                dim,
                used: u64::MAX,
                limit: g.config.headroom.get(dim),
            }),
        }
        for r in g.reservations.values() {
            if !g.nodes.contains_key(&r.node) {
                out.push(Violation::OrphanReservation {
                    holder: r.holder.clone(),
                });
            }
        }
        out
    }

    /// Admit a workload: cgroup controllers, then the disk guarantee, then the
    /// reservation. Nothing is charged unless all three pass. `cgroup_root` is the
    /// delegated cgroup the incarnation's run cgroup would be made under.
    #[allow(clippy::too_many_arguments)]
    pub fn admit_workload(
        &self,
        holder: &str,
        node: &str,
        limits: &SpecLimits,
        cgroup_root: &Path,
        guarantee: DiskGuarantee,
        storage: StorageCapability,
    ) -> Result<Reservation, AdmissionError> {
        let amount = workload_request(limits)?;
        let cg = CgroupLimits {
            memory: limits.memory_bytes,
            pids: limits.pids,
            cpus: limits.cpus,
            cpu_weight: None,
        };
        run_cgroup::check_controllers(cgroup_root, &cg).map_err(|r| {
            AdmissionError::CgroupUnavailable {
                detail: r.to_string(),
            }
        })?;
        if guarantee == DiskGuarantee::Hard && storage != StorageCapability::Hard {
            return Err(AdmissionError::UnsupportedDiskGuarantee);
        }
        self.reserve(ReserveRequest {
            holder: holder.to_owned(),
            node: node.to_owned(),
            kind: Kind::Workload,
            class: Class::Work,
            amount,
        })
    }

    /// Check admission for a profile against proven storage capability.
    /// Refuses hostile-writer profiles (e.g. `native-agent-proxy`, `ci-isolated`)
    /// unless hard storage bounds are proven.
    pub fn admit_profile(
        &self,
        profile: &str,
        storage: StorageCapability,
    ) -> Result<(), AdmissionError> {
        if super::is_hostile_writer_profile(profile) && !storage.is_hard() {
            return Err(AdmissionError::UnsupportedDiskGuarantee);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn res(log_bytes: u64, records: u64) -> Resources {
        Resources {
            log_bytes,
            records,
            ..Resources::default()
        }
    }

    fn all(v: u64) -> Resources {
        Dim::ALL
            .into_iter()
            .fold(Resources::default(), |r, d| r.with(d, v))
    }

    fn log(holder: &str, amount: Resources) -> ReserveRequest {
        ReserveRequest {
            holder: holder.to_owned(),
            node: "grant".to_owned(),
            kind: Kind::Log,
            class: Class::Work,
            amount,
        }
    }

    #[test]
    fn shrink_lowers_a_charge_and_never_refuses() {
        let tmp = tempfile::tempdir().expect("a temporary directory");
        let config = DomainConfig {
            capacity: all(1 << 20),
            control_plane: all(1 << 10),
            headroom: all(1 << 10),
        };
        let l = Ledger::open(tmp.path(), config).expect("open the ledger");
        // The grant holds exactly two spools of 1000 bytes.
        l.add_grant(DOMAIN, "grant", all(1 << 12).with(Dim::LogBytes, 2000))
            .expect("the grant");
        l.reserve(log("log:a", res(1000, 1))).expect("a");
        l.reserve(log("log:b", res(1000, 1))).expect("b");
        let full = l.reserve(log("log:c", res(1000, 1))).expect_err("full");
        assert!(
            matches!(
                full,
                AdmissionError::Exhausted {
                    dim: Dim::LogBytes,
                    ..
                }
            ),
            "{full:?}"
        );

        // With the budget exhausted, a shrink still succeeds: it takes nothing.
        assert!(l.shrink("log:a", res(40, 1)).expect("lowered"));
        assert_eq!(l.reservation("log:a").unwrap().amount, res(40, 1));
        assert_eq!(l.usage("grant").unwrap().log_bytes, 1040);
        // The capacity it gave back admits new work.
        l.reserve(log("log:c", res(900, 1)))
            .expect("the freed room fits");

        // A raise in any dimension is refused by name and changes nothing,
        // and it is never a budget refusal even with the budget full.
        let raise = l.shrink("log:a", res(41, 1)).expect_err("a raise");
        assert!(
            matches!(&raise, AdmissionError::Invalid { reason, .. } if reason.starts_with("shrink-raises")),
            "{raise:?}"
        );
        let raise = l
            .shrink("log:a", res(10, 2))
            .expect_err("a raise in records");
        assert!(
            !matches!(raise, AdmissionError::Exhausted { .. }),
            "{raise:?}"
        );
        assert_eq!(l.reservation("log:a").unwrap().amount, res(40, 1));

        // The same charge is a no-op; an unknown holder is reported, not refused.
        assert!(l.shrink("log:a", res(40, 1)).expect("same"));
        assert!(!l.shrink("log:nobody", res(0, 0)).expect("unknown"));

        // The lower charge is durable: a reopen sees it.
        drop(l);
        let l = Ledger::open(tmp.path(), config).expect("reopen");
        assert_eq!(l.reservation("log:a").unwrap().amount, res(40, 1));
        assert!(l.audit().is_empty(), "{:?}", l.audit());

        // A shrink whose lower charge cannot be stored keeps the old charge.
        l.set_write_failure(true);
        assert!(l.shrink("log:a", res(0, 1)).is_err());
        l.set_write_failure(false);
        assert_eq!(l.reservation("log:a").unwrap().amount, res(40, 1));
    }
}
