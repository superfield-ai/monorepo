//! Native nested service fixtures for CI (`ctl-nested-containers-via-fastenv`,
//! `docs/technical/ci-sandbox-backends.md`, "Native nested service fixtures").
//!
//! A CI job that needs a database or a mail server asks for child environments inside its own scope. This file
//! is ctl's side of that: it turns a service declaration into a scoped child request, asks the provider to run
//! it, and refuses to call anything done that the provider did not observe. ctl links neither fastenv nor
//! melt-runtime (`scripts/product-deps.toml`), so the types below mirror the documented wire shapes of
//! `crates/fastenv/src/ns/nest/{authority,wire}.rs` and the provider is the [`NestHost`] trait.
//!
//! Rules this file keeps:
//!
//! - **Recursive containment, not siblings.** A fixture is a child scope of the job scope. It is never a peer
//!   container with a parent label, never a Docker socket, never `--privileged`. [`translate`] refuses those.
//! - **No default further delegation.** A declaration's `nest_depth` defaults to 0. A fixture may create
//!   children only when its declaration says so and the parent policy allows the depth.
//! - **Two independent checks.** [`admit`] is the controller's check against the parent's committed policy.
//!   [`confine`] is the provider's spawner check against the policy it pinned. They share no code, so a wrong
//!   approval at the first is still refused at the second.
//! - **Every ancestor pays.** [`Ledger`] charges a child to its parent and to every ancestor in one step or not
//!   at all.
//! - **Fences.** A policy transaction or a cancel on any ancestor stops a prepared child from activating. The
//!   prepared child is cancelled, never released.
//! - **Cleanup is observed.** A scope is closed only when the provider's recursive inventory of the scope and
//!   every descendant is empty. An empty immediate cgroup is not enough.
//! - **Restart safe.** The scope table is journaled. [`Controller::recover`] ends every scope the table lists
//!   and adopts none.
//!
//! Evidence is advisory: a stateful provider double. See the design document, "Not observed".

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Memory and pids ceilings. Both are required.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NestBounds {
    pub memory_bytes: u64,
    pub pids: u64,
}

impl NestBounds {
    fn fits_in(&self, other: &NestBounds) -> bool {
        self.memory_bytes <= other.memory_bytes && self.pids <= other.pids
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NestAccess {
    ReadOnly,
    ReadWrite,
}

impl NestAccess {
    fn allows(self, wanted: NestAccess) -> bool {
        self == NestAccess::ReadWrite || wanted == NestAccess::ReadOnly
    }
    fn wire(self) -> &'static str {
        match self {
            NestAccess::ReadOnly => "read_only",
            NestAccess::ReadWrite => "read_write",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NestGrant {
    pub name: String,
    pub path: PathBuf,
    pub access: NestAccess,
    pub delegable: bool,
}

/// A scope's committed authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentPolicy {
    pub incarnation: String,
    pub version: u64,
    pub depth: u32,
    pub max_depth: u32,
    pub bounds: NestBounds,
    pub grants: Vec<NestGrant>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildBind {
    pub name: String,
    pub source: PathBuf,
    pub target: PathBuf,
    pub access: NestAccess,
    pub delegable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestNetwork {
    PrivateLoopback,
    HostNamespace,
    Egress(Vec<String>),
}

/// What a child asks for. Nothing here is authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildRequest {
    pub root: PathBuf,
    pub binds: Vec<ChildBind>,
    pub bounds: NestBounds,
    pub network: NestNetwork,
    pub capabilities: Vec<String>,
    pub credentials: Vec<String>,
    pub nest_depth: u32,
    pub map_user: Option<(u32, u32)>,
}

impl ParentPolicy {
    /// The JSON the provider's `narrow` order carries (`ns/nest/authority.rs` `Policy`).
    pub fn to_wire(&self) -> serde_json::Value {
        let grants: Vec<_> = self
            .grants
            .iter()
            .map(|g| {
                serde_json::json!({
                    "name": g.name, "path": g.path,
                    "access": g.access.wire(), "delegable": g.delegable,
                })
            })
            .collect();
        serde_json::json!({
            "incarnation": self.incarnation, "version": self.version,
            "depth": self.depth, "max_depth": self.max_depth,
            "bounds": {"memory_bytes": self.bounds.memory_bytes, "pids": self.bounds.pids},
            "grants": grants,
        })
    }
}

/// The controller's approval of one request, bound to the parent and its policy version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approval {
    pub parent_incarnation: String,
    pub policy_version: u64,
    pub child_incarnation: String,
    pub request: ChildRequest,
}

impl Approval {
    /// The JSON the provider's `spawn` order carries (`ns/nest/authority.rs` `Approval`).
    pub fn to_wire(&self) -> serde_json::Value {
        let r = &self.request;
        let binds: Vec<_> = r
            .binds
            .iter()
            .map(|b| {
                serde_json::json!({
                    "name": b.name, "source": b.source, "target": b.target,
                    "access": b.access.wire(), "delegable": b.delegable,
                })
            })
            .collect();
        let network = match &r.network {
            NestNetwork::PrivateLoopback => serde_json::json!("private_loopback"),
            NestNetwork::HostNamespace => serde_json::json!("host_namespace"),
            NestNetwork::Egress(d) => serde_json::json!({"egress": {"destinations": d}}),
        };
        serde_json::json!({
            "parent_incarnation": self.parent_incarnation,
            "policy_version": self.policy_version,
            "child_incarnation": self.child_incarnation,
            "request": {
                "root": r.root, "binds": binds,
                "bounds": {"memory_bytes": r.bounds.memory_bytes, "pids": r.bounds.pids},
                "network": network, "identity": {"map_user": r.map_user},
                "capabilities": r.capabilities, "credentials": r.credentials,
                "nest_depth": r.nest_depth,
                "required": ["no_new_privs", "empty_capabilities", "filesystem_confinement",
                             "namespace_denial", "private_loopback_only"],
            },
        })
    }
}

/// A named refusal. `code` is stable and carries which check answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestRefusal {
    Unsupported {
        field: String,
        reason: String,
    },
    StalePolicy {
        approved: u64,
        pinned: u64,
    },
    WrongParent,
    DepthExceeded,
    Widens {
        what: String,
    },
    OutsideGrant {
        path: PathBuf,
    },
    NotDelegable {
        grant: String,
    },
    AccessWidening {
        grant: String,
    },
    Budget {
        scope: String,
        dimension: &'static str,
    },
    PolicyFenced {
        scope: String,
    },
    Cancelled {
        scope: String,
    },
    UnknownScope(String),
    Provider(String),
}

impl NestRefusal {
    pub fn code(&self) -> &'static str {
        match self {
            NestRefusal::Unsupported { .. } => "unsupported",
            NestRefusal::StalePolicy { .. } => "stale-policy",
            NestRefusal::WrongParent => "wrong-parent",
            NestRefusal::DepthExceeded => "depth-exceeded",
            NestRefusal::Widens { .. } => "widens",
            NestRefusal::OutsideGrant { .. } => "outside-grant",
            NestRefusal::NotDelegable { .. } => "not-delegable",
            NestRefusal::AccessWidening { .. } => "access-widening",
            NestRefusal::Budget { .. } => "budget-exhausted",
            NestRefusal::PolicyFenced { .. } => "policy-fenced",
            NestRefusal::Cancelled { .. } => "cancelled",
            NestRefusal::UnknownScope(_) => "unknown-scope",
            NestRefusal::Provider(_) => "provider",
        }
    }
}

/// The kind of fixture. Both are loopback services in a private network namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceKind {
    Postgres,
    Mail,
}

/// A supported test-service launch declaration. The fields past `command` exist so that an unsupported
/// declaration is refused by name instead of being dropped.
#[derive(Debug, Clone)]
pub struct ServiceDecl {
    pub name: String,
    pub kind: ServiceKind,
    pub command: Vec<String>,
    pub memory_bytes: u64,
    pub pids: u64,
    /// Directories of the job's own grants the fixture sees. Data directory first.
    pub binds: Vec<ChildBind>,
    /// Where the fixture's root is built, inside a read-write delegable grant of the job.
    pub root: PathBuf,
    pub network: NestNetwork,
    /// Further levels the fixture may create. Default 0: no delegation.
    pub nest_depth: u32,
    pub privileged: bool,
    pub docker_socket: bool,
    pub host_network: bool,
    pub capabilities: Vec<String>,
    pub devices: Vec<String>,
    /// A peer container carrying only a parent label. It never counts as nesting.
    pub sibling_placement: bool,
}

impl ServiceDecl {
    /// A supported loopback fixture with the safe defaults.
    pub fn new(name: &str, kind: ServiceKind, command: &[&str], root: &str) -> ServiceDecl {
        ServiceDecl {
            name: name.into(),
            kind,
            command: command.iter().map(|s| s.to_string()).collect(),
            memory_bytes: 256 << 20,
            pids: 64,
            binds: Vec::new(),
            root: PathBuf::from(root),
            network: NestNetwork::PrivateLoopback,
            nest_depth: 0,
            privileged: false,
            docker_socket: false,
            host_network: false,
            capabilities: Vec::new(),
            devices: Vec::new(),
            sibling_placement: false,
        }
    }
}

/// The name of the supported monorepo CI service profile (`ctl-native-nested-real-run`).
pub const MONOREPO_CI_PROFILE: &str = "monorepo-ci";

/// The authority a monorepo CI job holds for its service fixtures: one read-write delegable scratch grant at
/// `base`, memory and pids ceilings for two fixtures, and exactly one level below the job.
pub fn monorepo_job_policy(base: &Path) -> ParentPolicy {
    ParentPolicy {
        incarnation: "job".into(),
        version: 1,
        depth: 1,
        max_depth: 2,
        bounds: NestBounds {
            memory_bytes: 8 << 30,
            pids: 2048,
        },
        grants: vec![NestGrant {
            name: "scratch".into(),
            path: base.to_path_buf(),
            access: NestAccess::ReadWrite,
            delegable: true,
        }],
    }
}

/// The monorepo CI profile: the Postgres fixture (`testpg`, image pin `postgres:16`) and the mail fixture
/// (`testmail`, image pin `greenmail/standalone:2.1.3`) of `.forgectl.yaml`, as loopback child scopes of the job
/// with no further delegation. The commands are the caller's: ctl does not decide what binary a fixture runs.
pub fn monorepo_ci_profile(base: &Path, postgres: &[&str], mail: &[&str]) -> Vec<ServiceDecl> {
    let mut pg = ServiceDecl::new("testpg", ServiceKind::Postgres, postgres, "");
    pg.root = base.join("testpg");
    pg.memory_bytes = 2 << 30;
    pg.pids = 256;
    pg.binds.push(ChildBind {
        name: "pgdata".into(),
        source: base.join("pgdata"),
        target: PathBuf::from("/var/lib/postgresql/data"),
        access: NestAccess::ReadWrite,
        delegable: false,
    });
    let mut ml = ServiceDecl::new("testmail", ServiceKind::Mail, mail, "");
    ml.root = base.join("testmail");
    ml.memory_bytes = 512 << 20;
    ml.pids = 128;
    vec![pg, ml]
}

fn unsupported(field: &str, reason: &str) -> NestRefusal {
    NestRefusal::Unsupported {
        field: field.into(),
        reason: reason.into(),
    }
}

/// Turn a declaration into a scoped child request. Refuses what native nesting cannot express. Authority is
/// decided later by [`admit`] and [`confine`].
pub fn translate(decl: &ServiceDecl) -> Result<ChildRequest, NestRefusal> {
    if decl.sibling_placement {
        return Err(unsupported(
            "sibling_placement",
            "a peer container with a parent label is not recursive containment",
        ));
    }
    if decl.docker_socket {
        return Err(unsupported(
            "docker_socket",
            "no runtime socket is mounted into a fixture",
        ));
    }
    if decl.privileged {
        return Err(unsupported("privileged", "a payload holds no privilege"));
    }
    if decl.host_network || decl.network == NestNetwork::HostNamespace {
        return Err(unsupported(
            "network",
            "the host network namespace is never offered",
        ));
    }
    if let NestNetwork::Egress(_) = decl.network {
        return Err(unsupported("network", "the mechanism builds loopback only"));
    }
    if !decl.capabilities.is_empty() {
        return Err(unsupported(
            "capabilities",
            "a payload keeps empty capability sets",
        ));
    }
    if !decl.devices.is_empty() {
        return Err(unsupported("devices", "no device is passed to a fixture"));
    }
    if decl.command.is_empty() {
        return Err(unsupported("command", "the fixture has no command"));
    }
    if decl.memory_bytes == 0 || decl.pids == 0 {
        return Err(unsupported("bounds", "memory and pids bounds are required"));
    }
    Ok(ChildRequest {
        root: decl.root.clone(),
        binds: decl.binds.clone(),
        bounds: NestBounds {
            memory_bytes: decl.memory_bytes,
            pids: decl.pids,
        },
        network: NestNetwork::PrivateLoopback,
        capabilities: Vec::new(),
        credentials: Vec::new(),
        nest_depth: decl.nest_depth,
        map_user: None,
    })
}

fn clean(p: &Path) -> Result<PathBuf, NestRefusal> {
    use std::path::Component;
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(unsupported("path", "a path must be clean and absolute"));
    }
    Ok(p.components().collect())
}

fn best_grant<'a>(grants: &'a [NestGrant], p: &Path) -> Option<&'a NestGrant> {
    grants
        .iter()
        .filter(|g| p.starts_with(&g.path))
        .max_by_key(|g| g.path.components().count())
}

/// Layer 1: the controller's approval against the parent's committed policy.
pub fn admit(
    parent: &ParentPolicy,
    child_incarnation: &str,
    request: ChildRequest,
) -> Result<Approval, NestRefusal> {
    let child_depth = parent.depth + 1;
    if child_depth > parent.max_depth || child_depth + request.nest_depth > parent.max_depth {
        return Err(NestRefusal::DepthExceeded);
    }
    if !request.bounds.fits_in(&parent.bounds) {
        return Err(NestRefusal::Widens {
            what: "bounds exceed the parent's".into(),
        });
    }
    if request.network != NestNetwork::PrivateLoopback {
        return Err(NestRefusal::Widens {
            what: "network".into(),
        });
    }
    if !request.capabilities.is_empty() || !request.credentials.is_empty() {
        return Err(NestRefusal::Widens {
            what: "capabilities or credentials".into(),
        });
    }
    check_grants(&parent.grants, &request)?;
    Ok(Approval {
        parent_incarnation: parent.incarnation.clone(),
        policy_version: parent.version,
        child_incarnation: child_incarnation.into(),
        request,
    })
}

fn check_grants(grants: &[NestGrant], request: &ChildRequest) -> Result<(), NestRefusal> {
    let root = clean(&request.root)?;
    match best_grant(grants, &root) {
        Some(g) if g.delegable && g.access == NestAccess::ReadWrite => {}
        Some(g) if !g.delegable => {
            return Err(NestRefusal::NotDelegable {
                grant: g.name.clone(),
            })
        }
        Some(g) => {
            return Err(NestRefusal::AccessWidening {
                grant: g.name.clone(),
            })
        }
        None => return Err(NestRefusal::OutsideGrant { path: root }),
    }
    for b in &request.binds {
        let src = clean(&b.source)?;
        let Some(g) = best_grant(grants, &src) else {
            return Err(NestRefusal::OutsideGrant { path: src });
        };
        if !g.delegable {
            return Err(NestRefusal::NotDelegable {
                grant: g.name.clone(),
            });
        }
        if !g.access.allows(b.access) {
            return Err(NestRefusal::AccessWidening {
                grant: g.name.clone(),
            });
        }
    }
    Ok(())
}

/// Layer 2: the provider spawner's check against the policy it pinned. It reads the approval's request and its
/// own pin, not the controller's verdict, and it does not call [`admit`].
pub fn confine(pinned: &ParentPolicy, approval: &Approval) -> Result<(), NestRefusal> {
    if approval.parent_incarnation != pinned.incarnation {
        return Err(NestRefusal::WrongParent);
    }
    if approval.policy_version != pinned.version {
        return Err(NestRefusal::StalePolicy {
            approved: approval.policy_version,
            pinned: pinned.version,
        });
    }
    let r = &approval.request;
    let b = &r.bounds;
    if b.memory_bytes > pinned.bounds.memory_bytes || b.pids > pinned.bounds.pids {
        return Err(NestRefusal::Widens {
            what: "bounds exceed the pinned ceiling".into(),
        });
    }
    if pinned.depth + 1 + r.nest_depth > pinned.max_depth {
        return Err(NestRefusal::DepthExceeded);
    }
    if r.network != NestNetwork::PrivateLoopback
        || !r.capabilities.is_empty()
        || !r.credentials.is_empty()
    {
        return Err(NestRefusal::Widens {
            what: "network, capability or credential".into(),
        });
    }
    check_grants(&pinned.grants, r)
}

/// The policy a child is born with.
pub fn child_policy(parent: &ParentPolicy, approval: &Approval) -> ParentPolicy {
    let r = &approval.request;
    ParentPolicy {
        incarnation: approval.child_incarnation.clone(),
        version: 1,
        depth: parent.depth + 1,
        max_depth: parent.depth + 1 + r.nest_depth,
        bounds: r.bounds,
        grants: r
            .binds
            .iter()
            .map(|b| NestGrant {
                name: b.name.clone(),
                path: b.target.clone(),
                access: b.access,
                delegable: b.delegable,
            })
            .collect(),
    }
}

// ---- accounting -----------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct LedgerNode {
    parent: Option<String>,
    limit: NestBounds,
    used: NestBounds,
}

/// Aggregate accounting. A charge lands on the scope's parent and on every ancestor above it, or on none.
#[derive(Debug, Default)]
pub struct Ledger {
    nodes: BTreeMap<String, LedgerNode>,
    charges: BTreeMap<String, NestBounds>,
    skip_ancestors: bool,
}

impl Ledger {
    pub fn root(&mut self, scope: &str, limit: NestBounds) {
        self.nodes.insert(
            scope.into(),
            LedgerNode {
                parent: None,
                limit,
                used: NestBounds {
                    memory_bytes: 0,
                    pids: 0,
                },
            },
        );
    }

    fn ancestors(&self, parent: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut at = Some(parent.to_string());
        while let Some(id) = at {
            at = self.nodes.get(&id).and_then(|n| n.parent.clone());
            out.push(id);
        }
        out
    }

    /// Charge `scope` (limit = `bounds`) under `parent` to every ancestor atomically.
    pub fn charge(
        &mut self,
        scope: &str,
        parent: &str,
        bounds: NestBounds,
    ) -> Result<(), NestRefusal> {
        let mut chain = self.ancestors(parent);
        if self.skip_ancestors {
            chain.truncate(1);
        }
        for id in &chain {
            let n = self
                .nodes
                .get(id)
                .ok_or_else(|| NestRefusal::UnknownScope(id.clone()))?;
            if n.used.memory_bytes + bounds.memory_bytes > n.limit.memory_bytes {
                return Err(NestRefusal::Budget {
                    scope: id.clone(),
                    dimension: "memory",
                });
            }
            if n.used.pids + bounds.pids > n.limit.pids {
                return Err(NestRefusal::Budget {
                    scope: id.clone(),
                    dimension: "pids",
                });
            }
        }
        for id in &chain {
            if let Some(n) = self.nodes.get_mut(id) {
                n.used.memory_bytes += bounds.memory_bytes;
                n.used.pids += bounds.pids;
            }
        }
        self.nodes.insert(
            scope.into(),
            LedgerNode {
                parent: Some(parent.into()),
                limit: bounds,
                used: NestBounds {
                    memory_bytes: 0,
                    pids: 0,
                },
            },
        );
        self.charges.insert(scope.into(), bounds);
        Ok(())
    }

    /// Return a scope's charge to every ancestor. Called only after cleanup is observed complete.
    pub fn release(&mut self, scope: &str) {
        let Some(bounds) = self.charges.remove(scope) else {
            return;
        };
        let parent = self.nodes.remove(scope).and_then(|n| n.parent);
        if let Some(parent) = parent {
            for id in self.ancestors(&parent) {
                if let Some(n) = self.nodes.get_mut(&id) {
                    n.used.memory_bytes = n.used.memory_bytes.saturating_sub(bounds.memory_bytes);
                    n.used.pids = n.used.pids.saturating_sub(bounds.pids);
                }
            }
        }
    }

    /// Lower a scope's limit after a committed tightening.
    pub fn set_limit(&mut self, scope: &str, limit: NestBounds) {
        if let Some(n) = self.nodes.get_mut(scope) {
            n.limit = limit;
        }
    }

    pub fn used(&self, scope: &str) -> Option<NestBounds> {
        self.nodes.get(scope).map(|n| n.used)
    }

    /// Scopes whose recorded use exceeds their limit. Empty on a sound ledger.
    pub fn audit(&self) -> Vec<String> {
        self.nodes
            .iter()
            .filter(|(_, n)| !n.used.fits_in(&n.limit))
            .map(|(k, _)| k.clone())
            .collect()
    }
}

// ---- the provider ---------------------------------------------------------------------------------------

/// The recursive kernel view of a scope: its own processes and every descendant's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    pub immediate: Vec<u32>,
    pub descendants: Vec<u32>,
}

impl Inventory {
    pub fn empty(&self) -> bool {
        self.immediate.is_empty() && self.descendants.is_empty()
    }
}

/// The native provider's nesting interface, in ctl's words.
pub trait NestHost {
    /// Create the child held at its barrier. The spawner runs its own [`confine`] and may refuse.
    fn prepare(
        &self,
        scope: &str,
        parent: &str,
        approval: &Approval,
        command: &[String],
    ) -> Result<(), NestRefusal>;
    /// Release a prepared child.
    fn activate(&self, scope: &str) -> Result<(), NestRefusal>;
    /// End a prepared child that never ran.
    fn cancel_prepared(&self, scope: &str) -> Result<(), NestRefusal>;
    /// Ask the provider to end the scope and its whole subtree.
    fn stop(&self, scope: &str) -> Result<(), NestRefusal>;
    /// The recursive view. An error means nothing was observed.
    fn inventory(&self, scope: &str) -> Result<Inventory, NestRefusal>;
    /// Lower a scope's pinned policy in place.
    fn narrow(&self, scope: &str, policy: &ParentPolicy) -> Result<(), NestRefusal>;
    fn ready(&self, scope: &str) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeState {
    /// Written to the journal before the provider is asked, so a supervisor killed mid-spawn still lists it.
    Preparing,
    Prepared,
    Active,
    Closing,
    Closed,
}

#[derive(Debug, Clone)]
struct ScopeRec {
    parent: Option<String>,
    state: ScopeState,
    policy: ParentPolicy,
    fenced_by: Option<String>,
    cancelled: bool,
}

/// What closing a scope showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseReport {
    pub closed: Vec<String>,
    /// Scopes still holding processes, with the pids the provider listed.
    pub remaining: Vec<(String, Vec<u32>)>,
}

impl CloseReport {
    pub fn complete(&self) -> bool {
        self.remaining.is_empty()
    }
}

/// A deliberately broken controller, for the defeat runs. Test builds only.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum NestDefeat {
    #[default]
    None,
    /// Approve every request, however wide.
    ApproveAnything,
    /// Acknowledge cleanup when the immediate cgroup is empty, without reading descendants.
    AckImmediateOnly,
    /// Charge only the immediate parent.
    SkipAncestors,
}

pub struct Controller<'a> {
    host: &'a dyn NestHost,
    scopes: BTreeMap<String, ScopeRec>,
    pub ledger: Ledger,
    next: u64,
    journal: Option<PathBuf>,
    #[cfg(test)]
    pub(crate) defeat: NestDefeat,
}

impl<'a> Controller<'a> {
    /// A controller whose root scope is the job scope the provider admitted.
    pub fn new(
        host: &'a dyn NestHost,
        root: &str,
        policy: ParentPolicy,
        journal: Option<PathBuf>,
    ) -> Self {
        let mut ledger = Ledger::default();
        ledger.root(root, policy.bounds);
        let mut scopes = BTreeMap::new();
        scopes.insert(
            root.to_string(),
            ScopeRec {
                parent: None,
                state: ScopeState::Active,
                policy,
                fenced_by: None,
                cancelled: false,
            },
        );
        let c = Controller {
            host,
            scopes,
            ledger,
            next: 1,
            journal,
            #[cfg(test)]
            defeat: NestDefeat::None,
        };
        c.save();
        c
    }

    #[cfg(test)]
    pub(crate) fn set_defeat(&mut self, d: NestDefeat) {
        self.defeat = d;
        self.ledger.skip_ancestors = d == NestDefeat::SkipAncestors;
    }

    fn save(&self) {
        let Some(path) = &self.journal else { return };
        let rows: Vec<_> = self
            .scopes
            .iter()
            .map(|(id, r)| {
                serde_json::json!({"scope": id, "parent": r.parent, "state": format!("{:?}", r.state)})
            })
            .collect();
        // Write to a sibling file and rename, so a SIGKILL never leaves a half-written journal.
        let tmp = path.with_extension("tmp");
        let body = serde_json::Value::Array(rows).to_string();
        let wrote = std::fs::File::create(&tmp).and_then(|mut f| {
            use std::io::Write;
            f.write_all(body.as_bytes())?;
            f.sync_all()
        });
        if wrote.is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    pub fn state(&self, scope: &str) -> Option<ScopeState> {
        self.scopes.get(scope).map(|r| r.state)
    }

    pub fn policy(&self, scope: &str) -> Option<&ParentPolicy> {
        self.scopes.get(scope).map(|r| &r.policy)
    }

    fn lineage(&self, scope: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut at = Some(scope.to_string());
        while let Some(id) = at {
            at = self.scopes.get(&id).and_then(|r| r.parent.clone());
            out.push(id);
        }
        out
    }

    /// Every scope at or below `root`, deepest first.
    fn subtree(&self, root: &str) -> Vec<String> {
        let mut all: Vec<(usize, String)> = self
            .scopes
            .keys()
            .filter(|id| self.lineage(id).iter().any(|a| a == root))
            .map(|id| (self.lineage(id).len(), id.clone()))
            .collect();
        all.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        all.into_iter().map(|(_, id)| id).collect()
    }

    fn blocked(&self, scope: &str) -> Option<NestRefusal> {
        for id in self.lineage(scope) {
            let r = self.scopes.get(&id)?;
            if r.cancelled {
                return Some(NestRefusal::Cancelled { scope: id });
            }
            if r.fenced_by.is_some() {
                return Some(NestRefusal::PolicyFenced { scope: id });
            }
        }
        None
    }

    /// Prepare a child under `parent`: translate, approve, charge every ancestor, ask the provider to hold it.
    /// The child does not run until [`Controller::activate`].
    pub fn prepare(&mut self, parent: &str, decl: &ServiceDecl) -> Result<String, NestRefusal> {
        let request = translate(decl)?;
        let rec = self
            .scopes
            .get(parent)
            .ok_or_else(|| NestRefusal::UnknownScope(parent.into()))?;
        if rec.state != ScopeState::Active {
            return Err(NestRefusal::UnknownScope(format!("{parent} is not active")));
        }
        if let Some(why) = self.blocked(parent) {
            return Err(why);
        }
        let id = format!("{parent}/{}-{}", decl.name, self.next);
        self.next += 1;
        let parent_policy = rec.policy.clone();
        let approval = {
            #[cfg(test)]
            if self.defeat == NestDefeat::ApproveAnything {
                Ok(Approval {
                    parent_incarnation: parent_policy.incarnation.clone(),
                    policy_version: parent_policy.version,
                    child_incarnation: id.clone(),
                    request: request.clone(),
                })
            } else {
                admit(&parent_policy, &id, request.clone())
            }
            #[cfg(not(test))]
            admit(&parent_policy, &id, request.clone())
        }?;
        self.ledger.charge(&id, parent, approval.request.bounds)?;
        let policy = child_policy(&parent_policy, &approval);
        // Write-ahead: the journal lists the scope before the provider can have started anything for it.
        self.scopes.insert(
            id.clone(),
            ScopeRec {
                parent: Some(parent.into()),
                state: ScopeState::Preparing,
                policy,
                fenced_by: None,
                cancelled: false,
            },
        );
        self.save();
        if let Err(e) = self.host.prepare(&id, parent, &approval, &decl.command) {
            // A named refusal means the provider started nothing. An unreadable outcome may have started it, so
            // end it by name before the charge is returned.
            if matches!(e, NestRefusal::Provider(_)) {
                let _ = self.host.stop(&id);
            }
            self.scopes.remove(&id);
            self.ledger.release(&id);
            self.save();
            return Err(e);
        }
        if let Some(r) = self.scopes.get_mut(&id) {
            r.state = ScopeState::Prepared;
        }
        self.save();
        Ok(id)
    }

    /// Release a prepared child, after a last look at the fence and the cancel on its whole lineage. A fenced
    /// or cancelled child is cancelled and its charge returned.
    pub fn activate(&mut self, scope: &str) -> Result<(), NestRefusal> {
        let rec = self
            .scopes
            .get(scope)
            .ok_or_else(|| NestRefusal::UnknownScope(scope.into()))?;
        if rec.state != ScopeState::Prepared {
            return Err(NestRefusal::UnknownScope(format!(
                "{scope} is not prepared"
            )));
        }
        if let Some(why) = self.blocked(scope) {
            self.host.cancel_prepared(scope)?;
            self.ledger.release(scope);
            if let Some(r) = self.scopes.get_mut(scope) {
                r.state = ScopeState::Closed;
            }
            self.save();
            return Err(why);
        }
        self.host.activate(scope)?;
        if let Some(r) = self.scopes.get_mut(scope) {
            r.state = ScopeState::Active;
        }
        self.save();
        Ok(())
    }

    /// Cancel a scope and its descendants. Prepared children can no longer activate.
    pub fn cancel(&mut self, scope: &str) {
        for id in self.subtree(scope) {
            if let Some(r) = self.scopes.get_mut(&id) {
                r.cancelled = true;
            }
        }
    }

    /// Open a policy fence on `root` and its descendants.
    pub fn fence(&mut self, txn: &str, root: &str) {
        for id in self.subtree(root) {
            if let Some(r) = self.scopes.get_mut(&id) {
                r.fenced_by = Some(txn.into());
            }
        }
    }

    pub fn release_fence(&mut self, txn: &str) {
        for r in self.scopes.values_mut() {
            if r.fenced_by.as_deref() == Some(txn) {
                r.fenced_by = None;
            }
        }
    }

    /// Tighten `scope`'s policy. Fences the subtree, narrows each descendant in place or ends it, and commits
    /// the next version only when every descendant is narrowed or observed empty. A policy that widens is
    /// refused and changes nothing.
    pub fn tighten(
        &mut self,
        txn: &str,
        scope: &str,
        next: ParentPolicy,
    ) -> Result<CloseReport, NestRefusal> {
        let cur = self
            .scopes
            .get(scope)
            .ok_or_else(|| NestRefusal::UnknownScope(scope.into()))?
            .policy
            .clone();
        if next.version != cur.version + 1
            || !next.bounds.fits_in(&cur.bounds)
            || next.max_depth > cur.max_depth
        {
            return Err(NestRefusal::Widens {
                what: "tightened policy is not strictly narrower".into(),
            });
        }
        for g in &next.grants {
            let ok = cur.grants.iter().any(|c| {
                g.path.starts_with(&c.path)
                    && c.access.allows(g.access)
                    && (!g.delegable || c.delegable)
            });
            if !ok {
                return Err(NestRefusal::Widens {
                    what: format!("grant {}", g.name),
                });
            }
        }
        self.fence(txn, scope);
        let mut report = CloseReport {
            closed: Vec::new(),
            remaining: Vec::new(),
        };
        for id in self.subtree(scope) {
            if id == scope {
                continue;
            }
            let child = self.scopes[&id].policy.clone();
            let too_wide = !child.bounds.fits_in(&next.bounds) || child.max_depth > next.max_depth;
            let narrowed = ParentPolicy {
                version: child.version + 1,
                ..child.clone()
            };
            let ok = !too_wide && self.host.narrow(&id, &narrowed).is_ok();
            if ok {
                if let Some(r) = self.scopes.get_mut(&id) {
                    r.policy = narrowed;
                }
            } else if self.scopes[&id].state != ScopeState::Closed {
                let r = self.close(&id);
                report.closed.extend(r.closed);
                report.remaining.extend(r.remaining);
            }
        }
        if report.complete() {
            // The scope's own spawner pins the new policy too. A refusal leaves the fence up at the old version.
            self.host.narrow(scope, &next)?;
            self.ledger.set_limit(scope, next.bounds);
            if let Some(r) = self.scopes.get_mut(scope) {
                r.policy = next;
            }
            self.release_fence(txn);
        }
        Ok(report)
    }

    /// End `scope` with its subtree. Cleanup completes only when the provider's recursive inventory of every
    /// scope in the subtree is empty.
    pub fn close(&mut self, scope: &str) -> CloseReport {
        let mut report = CloseReport {
            closed: Vec::new(),
            remaining: Vec::new(),
        };
        for id in self.subtree(scope) {
            if self.scopes[&id].state == ScopeState::Closed {
                continue;
            }
            if self.scopes[&id].state == ScopeState::Prepared {
                let _ = self.host.cancel_prepared(&id);
            }
            if let Some(r) = self.scopes.get_mut(&id) {
                r.state = ScopeState::Closing;
            }
            let stopped = self.host.stop(&id).is_ok();
            let left: Option<Vec<u32>> = match self.host.inventory(&id) {
                Ok(inv) => {
                    #[cfg(test)]
                    let ack =
                        self.defeat == NestDefeat::AckImmediateOnly && inv.immediate.is_empty();
                    #[cfg(not(test))]
                    let ack = false;
                    if ack || (stopped && inv.empty()) {
                        None
                    } else {
                        Some(
                            inv.immediate
                                .iter()
                                .chain(&inv.descendants)
                                .copied()
                                .collect(),
                        )
                    }
                }
                Err(_) => Some(Vec::new()),
            };
            match left {
                None => {
                    self.ledger.release(&id);
                    if let Some(r) = self.scopes.get_mut(&id) {
                        r.state = ScopeState::Closed;
                    }
                    report.closed.push(id);
                }
                Some(pids) => report.remaining.push((id, pids)),
            }
        }
        self.save();
        report
    }

    /// A restarted supervisor adopts nothing: it ends every scope the journal lists, deepest first, and
    /// reports only what it observed empty.
    pub fn recover(
        host: &'a dyn NestHost,
        journal: &Path,
    ) -> Result<(Vec<String>, CloseReport), NestRefusal> {
        let text =
            std::fs::read_to_string(journal).map_err(|e| NestRefusal::Provider(e.to_string()))?;
        let rows: Vec<serde_json::Value> =
            serde_json::from_str(&text).map_err(|e| NestRefusal::Provider(e.to_string()))?;
        let mut ids: Vec<String> = rows
            .iter()
            .filter(|r| r["state"] != "Closed")
            .filter_map(|r| r["scope"].as_str().map(str::to_string))
            .collect();
        ids.sort_by(|a, b| {
            b.matches('/')
                .count()
                .cmp(&a.matches('/').count())
                .then(a.cmp(b))
        });
        let mut report = CloseReport {
            closed: Vec::new(),
            remaining: Vec::new(),
        };
        for id in &ids {
            let _ = host.stop(id);
            match host.inventory(id) {
                Ok(inv) if inv.empty() => report.closed.push(id.clone()),
                Ok(inv) => report.remaining.push((
                    id.clone(),
                    inv.immediate.into_iter().chain(inv.descendants).collect(),
                )),
                Err(_) => report.remaining.push((id.clone(), Vec::new())),
            }
        }
        Ok((ids, report))
    }
}

// ---- a job with service fixtures ------------------------------------------------------------------------

/// What a job with fixtures came to. Only [`ServiceRunOutcome::Passed`] is green.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceRunOutcome {
    Passed,
    /// The job returned a non-zero code and teardown was observed complete.
    Failed(i32),
    /// A fixture was refused. Unsupported, never passed.
    Refused(NestRefusal),
    /// A fixture never became ready within the bound.
    NotReady(String),
    /// Cancelled before or during the run, teardown observed complete.
    Cancelled,
    /// Teardown was not observed complete. The result is never green.
    TeardownIncomplete(CloseReport),
}

impl ServiceRunOutcome {
    pub fn is_green(&self) -> bool {
        matches!(self, ServiceRunOutcome::Passed)
    }
}

/// Start the fixtures under `job`, run `body`, and tear every fixture down with an observed-empty inventory.
/// A green exit with an unobserved teardown is not green.
pub fn run_with_services(
    ctl: &mut Controller<'_>,
    job: &str,
    decls: &[ServiceDecl],
    ready_polls: u32,
    cancelled: &dyn Fn() -> bool,
    body: &dyn Fn(&[String]) -> i32,
) -> ServiceRunOutcome {
    let mut started: Vec<String> = Vec::new();
    let mut early: Option<ServiceRunOutcome> = None;
    for d in decls {
        let id = match ctl.prepare(job, d) {
            Ok(id) => id,
            Err(e) => {
                early = Some(ServiceRunOutcome::Refused(e));
                break;
            }
        };
        started.push(id.clone());
        if cancelled() {
            ctl.cancel(job);
        }
        if let Err(e) = ctl.activate(&id) {
            early = Some(match e {
                NestRefusal::Cancelled { .. } => ServiceRunOutcome::Cancelled,
                e => ServiceRunOutcome::Refused(e),
            });
            break;
        }
        if !(0..ready_polls.max(1)).any(|_| ctl.host.ready(&id)) {
            early = Some(ServiceRunOutcome::NotReady(d.name.clone()));
            break;
        }
    }
    let code = early.is_none().then(|| body(&started));
    let mut teardown = CloseReport {
        closed: Vec::new(),
        remaining: Vec::new(),
    };
    for id in started.iter().rev() {
        let r = ctl.close(id);
        teardown.closed.extend(r.closed);
        teardown.remaining.extend(r.remaining);
    }
    if !teardown.complete() {
        return ServiceRunOutcome::TeardownIncomplete(teardown);
    }
    if let Some(e) = early {
        return e;
    }
    match code {
        Some(0) => ServiceRunOutcome::Passed,
        Some(c) => ServiceRunOutcome::Failed(c),
        None => ServiceRunOutcome::Cancelled,
    }
}

#[cfg(test)]
#[path = "native_nested_tests.rs"]
mod native_nested_tests;
