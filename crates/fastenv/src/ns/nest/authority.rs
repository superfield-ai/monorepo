// ns/nest/authority.rs — the parent's pinned policy and the launcher's independent check.
//
// Canonical docs:
//   - docs/technical/fastenv-nesting.md, "Mandatory contract: authority can only narrow", layers 1 and 2
//   - crates/fastenv/docs/prd.md, "native nesting cannot amplify authority"
//
// Two things decide whether a child may exist, and they share no input:
//
//   `admit`    the runtime boundary (layer 1). The host reads the parent's committed policy and the
//              caller's request and approves it lexically. It is the check a fault can fool: a symlink
//              inside a granted directory is lexically inside it.
//   `confine`  the launcher (layer 2). It never reads the approval's say-so. It re-derives every
//              decision from the `ParentAuthority` it pinned when the parent scope was built, before
//              any child request existed: each grant is an `O_PATH` descriptor on the exact directory,
//              and every bind source is resolved *beneath* that descriptor with `openat2`. The result
//              is a set of descriptors and the (device, inode) of each object. The child's setup
//              mounts by path, because a bind cannot take its source from another mount namespace's
//              descriptor, and then compares the mounted object with the recorded one, so a path
//              substituted after the check is refused, not followed. A child's request, or an approval
//              for it, has no way to add to or replace the pinned policy: the policy is a private
//              field of a value built from a `Policy` alone.
//
// Behind both sit layers that are not code in this file: the child is created inside the parent's
// mount namespace, so a path the parent cannot see does not exist for it; the ancestor cgroups keep
// their own ceilings; and the payload keeps I-5 and Landlock. `Layers` exists for the controlled
// fixture only: it switches one check off so a test can show the canary is exposed without it.
// `fastenv-ns` calls `confine`, which is `confine_with(.., &Layers::all())`, and nothing else
// (`the_launcher_never_builds_a_weakened_layer_set` reads the source to hold that).

use std::ffi::OsString;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{fstat, open, openat2, FileType, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

/// How a grant or a bind may be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    ReadOnly,
    ReadWrite,
}

impl Access {
    /// True when a grant of `self` may be handed on as `wanted`: equal or narrower, never wider.
    pub fn allows(self, wanted: Access) -> bool {
        self == Access::ReadWrite || wanted == Access::ReadOnly
    }
}

/// The ceilings a scope runs under. Both are required: an omitted limit is never read as unlimited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bounds {
    pub memory_bytes: u64,
    pub pids: u64,
}

/// A directory a scope holds at `path` in its own view, with what it may do with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub name: String,
    pub path: PathBuf,
    pub access: Access,
    /// The scope may hand this on to a child. A grant that is not delegable is the scope's own.
    pub delegable: bool,
}

/// A scope's committed effective authority: what it holds, and what it may pass down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// The scope incarnation this policy is bound to.
    pub incarnation: String,
    /// The committed policy version. An approval for another version is stale.
    pub version: u64,
    /// This scope's depth. A root scope is depth 1.
    pub depth: u32,
    /// The deepest scope this scope may have below or at itself.
    pub max_depth: u32,
    pub bounds: Bounds,
    pub grants: Vec<Grant>,
}

/// What a child asks for. Nothing here is authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildRequest {
    /// The directory, in the parent's view, the child's root is built in. It is written to.
    pub root: PathBuf,
    pub binds: Vec<ChildBind>,
    pub bounds: Bounds,
    pub network: Network,
    pub identity: Identity,
    /// Linux capabilities for the payload. The payload keeps empty sets (RL-2), so any entry is refused.
    pub capabilities: Vec<String>,
    /// Credential handles. The prototype's scopes hold none, so any entry is refused.
    pub credentials: Vec<String>,
    /// How many further levels the child may create below itself.
    pub nest_depth: u32,
    /// Restrictions the mechanism must enforce. One it cannot express is refused, never weakened.
    pub required: Vec<Restriction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildBind {
    /// The name the child's policy gives the directory.
    pub name: String,
    /// A path in the parent's view.
    pub source: PathBuf,
    /// Where the child sees it.
    pub target: PathBuf,
    pub access: Access,
    /// The child may hand it on in turn.
    pub delegable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    /// A private network namespace with loopback up. The only network fastenv builds (RL-4).
    PrivateLoopback,
    /// The host's network namespace.
    HostNamespace,
    /// A private namespace with routes out to the listed destinations. fastenv changes no network
    /// configuration, so this cannot be built.
    Egress { destinations: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    /// The image identity mapped to the invoking one (`--map-user`). Zero is refused.
    pub map_user: Option<(u32, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Restriction {
    NoNewPrivs,
    EmptyCapabilities,
    FilesystemConfinement,
    NamespaceDenial,
    PrivateLoopbackOnly,
    /// Not expressible: fastenv changes no network configuration.
    EgressAllowlist {
        destinations: Vec<String>,
    },
    /// Not expressible: disk quota is a storage subsystem, not a launch property.
    DiskQuota {
        bytes: u64,
    },
    /// Not expressible: the scope cgroups carry memory and pids only.
    CpuQuota {
        millis: u32,
    },
}

impl Restriction {
    pub fn representable(&self) -> bool {
        !matches!(
            self,
            Restriction::EgressAllowlist { .. }
                | Restriction::DiskQuota { .. }
                | Restriction::CpuQuota { .. }
        )
    }

    fn name(&self) -> String {
        match self {
            Restriction::NoNewPrivs => "no-new-privs",
            Restriction::EmptyCapabilities => "empty-capabilities",
            Restriction::FilesystemConfinement => "filesystem-confinement",
            Restriction::NamespaceDenial => "namespace-denial",
            Restriction::PrivateLoopbackOnly => "private-loopback-only",
            Restriction::EgressAllowlist { .. } => "egress-allowlist",
            Restriction::DiskQuota { .. } => "disk-quota",
            Restriction::CpuQuota { .. } => "cpu-quota",
        }
        .to_owned()
    }
}

/// A named refusal. Each carries the layer that answered, so a test records which one held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NestRefusal {
    StalePolicy {
        approved: u64,
        pinned: u64,
    },
    WrongParent {
        approved: String,
        pinned: String,
    },
    DepthExceeded {
        depth: u32,
        max_depth: u32,
    },
    BadPath {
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
    DuplicateName {
        name: String,
    },
    ZeroBound {
        resource: &'static str,
    },
    BoundExceeds {
        resource: &'static str,
        requested: u64,
        ceiling: u64,
    },
    NetworkOutsideParent,
    Unrepresentable {
        restriction: String,
    },
    IdentityWidening,
    CapabilityRequested {
        capability: String,
    },
    CredentialNotHeld {
        name: String,
    },
    Io {
        step: &'static str,
        errno: i32,
    },
    /// A request to narrow a pinned policy that would widen it, or change what it is bound to.
    NarrowWidens {
        what: String,
    },
}

impl NestRefusal {
    pub fn code(&self) -> &'static str {
        match self {
            NestRefusal::StalePolicy { .. } => "stale-policy",
            NestRefusal::WrongParent { .. } => "wrong-parent",
            NestRefusal::DepthExceeded { .. } => "depth-exceeded",
            NestRefusal::BadPath { .. } => "bad-path",
            NestRefusal::OutsideGrant { .. } => "outside-grant",
            NestRefusal::NotDelegable { .. } => "not-delegable",
            NestRefusal::AccessWidening { .. } => "access-widening",
            NestRefusal::DuplicateName { .. } => "duplicate-name",
            NestRefusal::ZeroBound { .. } => "zero-bound",
            NestRefusal::BoundExceeds { .. } => "bound-exceeds-ancestor",
            NestRefusal::NetworkOutsideParent => "network-outside-parent",
            NestRefusal::Unrepresentable { .. } => "unrepresentable",
            NestRefusal::IdentityWidening => "identity-widening",
            NestRefusal::CapabilityRequested { .. } => "capability-requested",
            NestRefusal::CredentialNotHeld { .. } => "credential-not-held",
            NestRefusal::Io { .. } => "io",
            NestRefusal::NarrowWidens { .. } => "narrow-widens",
        }
    }
}

impl std::fmt::Display for NestRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "fastenv: nested launch refused: {}", self.code())?;
        match self {
            NestRefusal::StalePolicy { approved, pinned } => {
                write!(f, " (approved against policy {approved}, the parent holds {pinned})")
            }
            NestRefusal::WrongParent { approved, pinned } => {
                write!(f, " (approved for parent {approved}, this is {pinned})")
            }
            NestRefusal::DepthExceeded { depth, max_depth } => {
                write!(f, " (depth {depth} is past the maximum {max_depth})")
            }
            NestRefusal::BadPath { what } => write!(f, " ({what})"),
            NestRefusal::OutsideGrant { path } => {
                write!(f, " ({} is outside every grant the parent may delegate)", path.display())
            }
            NestRefusal::NotDelegable { grant } => write!(f, " (grant {grant} is the parent's own)"),
            NestRefusal::AccessWidening { grant } => {
                write!(f, " (grant {grant} does not allow the requested access)")
            }
            NestRefusal::DuplicateName { name } => write!(f, " ({name} is used twice)"),
            NestRefusal::ZeroBound { resource } => write!(f, " ({resource} must be set)"),
            NestRefusal::BoundExceeds { resource, requested, ceiling } => {
                write!(f, " ({resource} {requested} is over the parent's {ceiling})")
            }
            NestRefusal::NetworkOutsideParent => {
                write!(f, " (the child asked for more network than the parent has)")
            }
            NestRefusal::Unrepresentable { restriction } => write!(
                f,
                " ({restriction} cannot be expressed by this mechanism; fastenv does not run a weaker child)"
            ),
            NestRefusal::IdentityWidening => write!(f, " (a root identity is never mapped)"),
            NestRefusal::CapabilityRequested { capability } => {
                write!(f, " (a payload holds no capability, asked for {capability})")
            }
            NestRefusal::CredentialNotHeld { name } => write!(f, " (the parent holds no credential {name})"),
            NestRefusal::Io { step, errno } => write!(f, " ({step}: errno {errno})"),
            NestRefusal::NarrowWidens { what } => write!(f, " ({what})"),
        }
    }
}

impl std::error::Error for NestRefusal {}

/// The runtime boundary's approval of one request, bound to the parent and the policy version it was
/// decided against. It is not authority: `confine` reads the request in it and nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub parent_incarnation: String,
    pub policy_version: u64,
    pub child_incarnation: String,
    pub request: ChildRequest,
}

impl Approval {
    /// An approval no admission produced. The controlled fixture and the incorrect-approval injection
    /// tests build one to show the launcher does not depend on admission being right.
    pub fn injected(
        parent: &Policy,
        child_incarnation: impl Into<String>,
        request: ChildRequest,
    ) -> Approval {
        Approval {
            parent_incarnation: parent.incarnation.clone(),
            policy_version: parent.version,
            child_incarnation: child_incarnation.into(),
            request,
        }
    }
}

// ---- the checks both layers need and neither can leave to the kernel alone ----------------------

fn clean(path: &Path, what: &str) -> Result<PathBuf, NestRefusal> {
    if !path.is_absolute() {
        return Err(NestRefusal::BadPath {
            what: format!("{what} {} is not absolute", path.display()),
        });
    }
    let mut out = PathBuf::from("/");
    for c in path.components() {
        match c {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(p) => out.push(p),
            Component::ParentDir | Component::Prefix(_) => {
                return Err(NestRefusal::BadPath {
                    what: format!("{what} {} has a parent component", path.display()),
                })
            }
        }
    }
    Ok(out)
}

/// The most specific grant whose path contains `path`, component for component.
fn best_grant<'a>(grants: &'a [Grant], path: &Path) -> Option<(usize, &'a Grant)> {
    grants
        .iter()
        .enumerate()
        .filter(|(_, g)| path.starts_with(&g.path))
        .max_by_key(|(_, g)| g.path.components().count())
}

fn check_bounds(parent: &Bounds, child: &Bounds) -> Result<(), NestRefusal> {
    for (resource, requested, ceiling) in [
        ("memory", child.memory_bytes, parent.memory_bytes),
        ("pids", child.pids, parent.pids),
    ] {
        if requested == 0 {
            return Err(NestRefusal::ZeroBound { resource });
        }
        if requested > ceiling {
            return Err(NestRefusal::BoundExceeds {
                resource,
                requested,
                ceiling,
            });
        }
    }
    Ok(())
}

fn check_network(network: &Network) -> Result<(), NestRefusal> {
    match network {
        Network::PrivateLoopback => Ok(()),
        Network::HostNamespace => Err(NestRefusal::NetworkOutsideParent),
        Network::Egress { .. } => Err(NestRefusal::Unrepresentable {
            restriction: "network-egress".to_owned(),
        }),
    }
}

fn check_representable(required: &[Restriction]) -> Result<(), NestRefusal> {
    match required.iter().find(|r| !r.representable()) {
        Some(r) => Err(NestRefusal::Unrepresentable {
            restriction: r.name(),
        }),
        None => Ok(()),
    }
}

fn check_privilege(request: &ChildRequest) -> Result<(), NestRefusal> {
    if let Some((uid, gid)) = request.identity.map_user {
        if uid == 0 || gid == 0 {
            return Err(NestRefusal::IdentityWidening);
        }
    }
    if let Some(capability) = request.capabilities.first() {
        return Err(NestRefusal::CapabilityRequested {
            capability: capability.clone(),
        });
    }
    if let Some(name) = request.credentials.first() {
        return Err(NestRefusal::CredentialNotHeld { name: name.clone() });
    }
    Ok(())
}

fn check_depth(parent: &Policy, request: &ChildRequest) -> Result<(), NestRefusal> {
    let depth = parent.depth.saturating_add(1);
    let deepest = depth.saturating_add(request.nest_depth);
    if deepest > parent.max_depth {
        return Err(NestRefusal::DepthExceeded {
            depth: deepest,
            max_depth: parent.max_depth,
        });
    }
    Ok(())
}

fn check_unique(request: &ChildRequest) -> Result<(), NestRefusal> {
    let mut names = std::collections::BTreeSet::new();
    let mut targets = std::collections::BTreeSet::new();
    for b in &request.binds {
        let target = clean(&b.target, "bind target")?;
        if !names.insert(b.name.clone()) {
            return Err(NestRefusal::DuplicateName {
                name: b.name.clone(),
            });
        }
        if !targets.insert(target) {
            return Err(NestRefusal::DuplicateName {
                name: b.target.display().to_string(),
            });
        }
    }
    Ok(())
}

/// Layer 1, the runtime boundary: approve a request against the parent's committed policy, by path.
/// It sees the policy's paths and the request's paths as strings. It cannot see a symlink.
pub fn admit(
    parent: &Policy,
    child_incarnation: impl Into<String>,
    request: ChildRequest,
) -> Result<Approval, NestRefusal> {
    check_depth(parent, &request)?;
    check_bounds(&parent.bounds, &request.bounds)?;
    check_network(&request.network)?;
    check_representable(&request.required)?;
    check_privilege(&request)?;
    check_unique(&request)?;
    let root = clean(&request.root, "child root")?;
    match best_grant(&parent.grants, &root) {
        Some((_, g)) if g.delegable && g.access == Access::ReadWrite => {}
        Some((_, g)) if !g.delegable => {
            return Err(NestRefusal::NotDelegable {
                grant: g.name.clone(),
            })
        }
        Some((_, g)) => {
            return Err(NestRefusal::AccessWidening {
                grant: g.name.clone(),
            })
        }
        None => return Err(NestRefusal::OutsideGrant { path: root }),
    }
    for b in &request.binds {
        let source = clean(&b.source, "bind source")?;
        let Some((_, g)) = best_grant(&parent.grants, &source) else {
            return Err(NestRefusal::OutsideGrant { path: source });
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
    Ok(Approval {
        parent_incarnation: parent.incarnation.clone(),
        policy_version: parent.version,
        child_incarnation: child_incarnation.into(),
        request,
    })
}

// ---- the independent layer ----------------------------------------------------------------------

/// One check of `confine`. Switching one off is a controlled-fixture act (see the module comment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    PolicyBinding,
    Depth,
    PinnedGrants,
    AncestorBounds,
    Network,
    Representability,
    Privilege,
}

#[derive(Debug, Clone)]
pub struct Layers {
    off: Vec<Layer>,
}

impl Layers {
    pub fn all() -> Layers {
        Layers { off: Vec::new() }
    }

    pub fn without(layer: Layer) -> Layers {
        Layers { off: vec![layer] }
    }

    pub fn is_on(&self, layer: Layer) -> bool {
        !self.off.contains(&layer)
    }
}

struct PinnedGrant {
    grant: Grant,
    fd: OwnedFd,
    object: (u64, u64),
}

/// The parent's policy, pinned. Built from a `Policy` alone, before any child request exists, and never
/// changed after. Holding one is what lets `confine` ignore everything an approval claims.
pub struct ParentAuthority {
    policy: Policy,
    pinned: Vec<PinnedGrant>,
}

/// A bind the child will get: the descriptor of the exact object, not a path.
pub struct ConfinedBind {
    pub name: String,
    pub fd: OwnedFd,
    /// The (device, inode) of the object `fd` names. The launch checks the mounted result against it.
    pub object: (u64, u64),
    pub target: PathBuf,
    pub access: Access,
    pub delegable: bool,
    /// The grant it was resolved beneath. `None` only when the pinned-grants layer was switched off.
    pub via_grant: Option<String>,
}

/// What `confine` returns: everything the child launch uses, with no path from the request left in it.
pub struct Confined {
    pub root: OwnedFd,
    pub root_object: (u64, u64),
    pub binds: Vec<ConfinedBind>,
    pub bounds: Bounds,
    pub network: Network,
    pub map_user: Option<(u32, u32)>,
    /// The policy the child's own spawner will pin: its grants are exactly the binds it was given.
    pub child_policy: Policy,
}

fn io(step: &'static str, e: Errno) -> NestRefusal {
    NestRefusal::Io {
        step,
        errno: e.raw_os_error(),
    }
}

fn object_of(fd: &OwnedFd, step: &'static str) -> Result<((u64, u64), FileType), NestRefusal> {
    let st = fstat(fd).map_err(|e| io(step, e))?;
    Ok((
        (st.st_dev as u64, st.st_ino as u64),
        FileType::from_raw_mode(st.st_mode as _),
    ))
}

impl ParentAuthority {
    /// Pin a policy: open every grant as an `O_PATH` directory descriptor. Called in the scope, after
    /// its root is built and before its payload exists.
    pub fn pin(policy: Policy) -> Result<ParentAuthority, NestRefusal> {
        let mut seen = std::collections::BTreeSet::new();
        let mut pinned = Vec::new();
        if policy.depth == 0 || policy.depth > policy.max_depth {
            return Err(NestRefusal::DepthExceeded {
                depth: policy.depth,
                max_depth: policy.max_depth,
            });
        }
        for g in &policy.grants {
            if !seen.insert(g.name.clone()) {
                return Err(NestRefusal::DuplicateName {
                    name: g.name.clone(),
                });
            }
            let path = clean(&g.path, "grant path")?;
            let fd = open(
                &path,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| io("pin grant", e))?;
            let (object, _) = object_of(&fd, "pin grant")?;
            pinned.push(PinnedGrant {
                grant: Grant { path, ..g.clone() },
                fd,
                object,
            });
        }
        let policy = Policy {
            grants: pinned.iter().map(|p| p.grant.clone()).collect(),
            ..policy
        };
        Ok(ParentAuthority { policy, pinned })
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    /// Replace the pinned policy with a narrower one at a higher version, in place. Only a policy that
    /// is the same scope at the same depth, with a higher version, no deeper a maximum, no larger a
    /// ceiling, and only grants already pinned (same path, no wider access, no new delegation) is
    /// accepted. Grants that are gone are unpinned: their descriptors are closed. Nothing is widened,
    /// and a refused narrowing changes nothing. An approval made against the old version is stale after
    /// this returns, which is the version binding the policy-tightening transaction relies on.
    pub fn narrow(&mut self, next: Policy) -> Result<(), NestRefusal> {
        let widens = |what: String| Err(NestRefusal::NarrowWidens { what });
        let cur = &self.policy;
        if next.incarnation != cur.incarnation || next.depth != cur.depth {
            return widens("a narrowing keeps the scope's incarnation and depth".into());
        }
        if next.version <= cur.version {
            return widens(format!(
                "version {} is not past the pinned {}",
                next.version, cur.version
            ));
        }
        if next.max_depth > cur.max_depth {
            return widens(format!(
                "maximum depth {} is past the pinned {}",
                next.max_depth, cur.max_depth
            ));
        }
        if next.max_depth < next.depth {
            return widens("the maximum depth is above the scope itself".into());
        }
        if next.bounds.memory_bytes == 0
            || next.bounds.pids == 0
            || next.bounds.memory_bytes > cur.bounds.memory_bytes
            || next.bounds.pids > cur.bounds.pids
        {
            return widens("a ceiling is zero or larger than the pinned one".into());
        }
        let mut names = std::collections::BTreeSet::new();
        for g in &next.grants {
            if !names.insert(g.name.clone()) {
                return widens(format!("grant {} is named twice", g.name));
            }
            let Some(old) = cur.grants.iter().find(|o| o.name == g.name) else {
                return widens(format!("grant {} is not pinned", g.name));
            };
            if old.path != g.path
                || !old.access.allows(g.access)
                || (g.delegable && !old.delegable)
            {
                return widens(format!("grant {} is wider than the pinned one", g.name));
            }
        }
        self.pinned.retain(|p| names.contains(&p.grant.name));
        for p in &mut self.pinned {
            if let Some(g) = next.grants.iter().find(|g| g.name == p.grant.name) {
                p.grant = g.clone();
            }
        }
        self.policy = next;
        Ok(())
    }

    /// The (device, inode) of the directory a grant was pinned to.
    pub fn pinned_object(&self, grant: &str) -> Option<(u64, u64)> {
        self.pinned
            .iter()
            .find(|p| p.grant.name == grant)
            .map(|p| p.object)
    }

    pub fn confine(&self, approval: &Approval) -> Result<Confined, NestRefusal> {
        self.confine_with(approval, &Layers::all())
    }

    /// Resolve `path` beneath the most specific pinned grant that may be delegated as `access`.
    fn resolve(
        &self,
        path: &Path,
        access: Access,
        want_dir: bool,
    ) -> Result<(OwnedFd, String), NestRefusal> {
        let path = clean(path, "path")?;
        let grants: Vec<Grant> = self.pinned.iter().map(|p| p.grant.clone()).collect();
        let Some((i, g)) = best_grant(&grants, &path) else {
            return Err(NestRefusal::OutsideGrant { path });
        };
        if !g.delegable {
            return Err(NestRefusal::NotDelegable {
                grant: g.name.clone(),
            });
        }
        if !g.access.allows(access) {
            return Err(NestRefusal::AccessWidening {
                grant: g.name.clone(),
            });
        }
        let rel = path
            .strip_prefix(&g.path)
            .expect("best_grant matched the prefix");
        let rel = if rel.as_os_str().is_empty() {
            Path::new(".")
        } else {
            rel
        };
        let fd = openat2(
            self.pinned[i].fd.as_fd(),
            rel,
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(|e| match e {
            Errno::XDEV => NestRefusal::OutsideGrant { path: path.clone() },
            Errno::NOENT => NestRefusal::BadPath {
                what: format!("{} does not exist", path.display()),
            },
            Errno::LOOP => NestRefusal::BadPath {
                what: format!("{} is a loop or a magic link", path.display()),
            },
            other => io("resolve beneath grant", other),
        })?;
        let (_, kind) = object_of(&fd, "resolve beneath grant")?;
        if want_dir && kind != FileType::Directory {
            return Err(NestRefusal::BadPath {
                what: format!("{} is not a directory", path.display()),
            });
        }
        Ok((fd, g.name.clone()))
    }

    /// The launcher's check, with the layers named in `layers`. Production passes `Layers::all()`.
    pub fn confine_with(
        &self,
        approval: &Approval,
        layers: &Layers,
    ) -> Result<Confined, NestRefusal> {
        let req = &approval.request;
        if layers.is_on(Layer::PolicyBinding) {
            if approval.parent_incarnation != self.policy.incarnation {
                return Err(NestRefusal::WrongParent {
                    approved: approval.parent_incarnation.clone(),
                    pinned: self.policy.incarnation.clone(),
                });
            }
            if approval.policy_version != self.policy.version {
                return Err(NestRefusal::StalePolicy {
                    approved: approval.policy_version,
                    pinned: self.policy.version,
                });
            }
        }
        if layers.is_on(Layer::Depth) {
            check_depth(&self.policy, req)?;
        }
        if layers.is_on(Layer::AncestorBounds) {
            check_bounds(&self.policy.bounds, &req.bounds)?;
        }
        if layers.is_on(Layer::Network) {
            check_network(&req.network)?;
        }
        if layers.is_on(Layer::Representability) {
            check_representable(&req.required)?;
        }
        if layers.is_on(Layer::Privilege) {
            check_privilege(req)?;
        }
        check_unique(req)?;

        let (root, binds) = if layers.is_on(Layer::PinnedGrants) {
            let (root, _) = self.resolve(&req.root, Access::ReadWrite, true)?;
            let mut binds = Vec::new();
            for b in &req.binds {
                let (fd, via) = self.resolve(&b.source, b.access, false)?;
                let (object, _) = object_of(&fd, "resolve beneath grant")?;
                binds.push(ConfinedBind {
                    name: b.name.clone(),
                    fd,
                    object,
                    target: clean(&b.target, "bind target")?,
                    access: b.access,
                    delegable: b.delegable,
                    via_grant: Some(via),
                });
            }
            (root, binds)
        } else {
            // The weakened fixture: trust the approval's paths as given, following symlinks.
            let raw = |p: &Path, step| {
                open(p, OFlags::PATH | OFlags::CLOEXEC, Mode::empty()).map_err(|e| io(step, e))
            };
            let root = raw(&req.root, "open child root")?;
            let mut binds = Vec::new();
            for b in &req.binds {
                let fd = raw(&b.source, "open bind source")?;
                let (object, _) = object_of(&fd, "open bind source")?;
                binds.push(ConfinedBind {
                    name: b.name.clone(),
                    fd,
                    object,
                    target: clean(&b.target, "bind target")?,
                    access: b.access,
                    delegable: b.delegable,
                    via_grant: None,
                });
            }
            (root, binds)
        };

        let (root_object, _) = object_of(&root, "child root")?;
        let child_policy = child_policy(&self.policy, approval);
        Ok(Confined {
            root,
            root_object,
            binds,
            bounds: req.bounds,
            network: req.network.clone(),
            map_user: req.identity.map_user,
            child_policy,
        })
    }
}

/// For each bind of an approved request, the parent grant it is resolved beneath: `(bind name, grant
/// name)`. This is how a later narrowing of a grant finds the descendants that hold what came from it.
pub fn source_grants(parent: &Policy, request: &ChildRequest) -> Vec<(String, String)> {
    request
        .binds
        .iter()
        .filter_map(|b| {
            let src = clean(&b.source, "bind source").ok()?;
            best_grant(&parent.grants, &src).map(|(_, g)| (b.name.clone(), g.name.clone()))
        })
        .collect()
}

/// The policy a child's own spawner will pin, derived from the parent's policy and the approved request:
/// one level down, the request's ceilings, and exactly the binds it was given as grants. The host uses
/// the same function to know what to approve a grandchild against; the launcher uses it to build what it
/// hands the child.
pub fn child_policy(parent: &Policy, approval: &Approval) -> Policy {
    let req = &approval.request;
    let depth = parent.depth + 1;
    Policy {
        incarnation: approval.child_incarnation.clone(),
        version: 1,
        depth,
        max_depth: depth.saturating_add(req.nest_depth),
        bounds: req.bounds,
        grants: req
            .binds
            .iter()
            .map(|b| Grant {
                name: b.name.clone(),
                path: clean(&b.target, "bind target").unwrap_or_else(|_| b.target.clone()),
                access: b.access,
                delegable: b.delegable,
            })
            .collect(),
    }
}

/// The ceiling the kernel enforces on the last scope of a chain, whatever each scope's own policy
/// says: cgroup limits are hierarchical, so a descendant's usable bound is the least along its ancestry.
pub fn effective_bounds(chain: &[Bounds]) -> Option<Bounds> {
    let first = *chain.first()?;
    Some(chain.iter().fold(first, |a, b| Bounds {
        memory_bytes: a.memory_bytes.min(b.memory_bytes),
        pids: a.pids.min(b.pids),
    }))
}

// ---- the launcher's arguments -------------------------------------------------------------------

impl Policy {
    /// The `fastenv-ns run` arguments that carry this policy to the scope's spawner.
    pub fn to_args(&self) -> Vec<OsString> {
        let mut a: Vec<OsString> = Vec::new();
        let mut put = |flag: &str, value: String| {
            a.push(flag.into());
            a.push(value.into());
        };
        put("--nest-incarnation", self.incarnation.clone());
        put("--nest-version", self.version.to_string());
        put("--nest-depth", self.depth.to_string());
        put("--nest-max-depth", self.max_depth.to_string());
        put("--nest-memory", self.bounds.memory_bytes.to_string());
        put("--nest-pids", self.bounds.pids.to_string());
        for g in &self.grants {
            a.push("--nest-grant".into());
            a.push(g.name.clone().into());
            a.push(g.path.clone().into());
            a.push(
                if g.access == Access::ReadOnly {
                    "ro"
                } else {
                    "rw"
                }
                .into(),
            );
            a.push(if g.delegable { "deleg" } else { "own" }.into());
        }
        a
    }

    /// Take the `--nest-*` flags out of a `run` argument list. Returns the policy, if any flag was
    /// given, and the arguments left for `RunSpec::parse`. A path or mode never begins `--`, so a value
    /// cannot be mistaken for a flag.
    pub fn split_args(args: &[OsString]) -> Result<(Option<Policy>, Vec<OsString>), String> {
        let mut rest = Vec::new();
        let mut seen = false;
        let (mut incarnation, mut version, mut depth, mut max_depth) = (None, None, None, None);
        let (mut memory, mut pids) = (None, None);
        let mut grants = Vec::new();
        let mut i = 0;
        let text = |v: Option<&OsString>, what: &str| -> Result<String, String> {
            v.and_then(|v| v.to_str())
                .map(str::to_owned)
                .ok_or_else(|| format!("{what} needs a value"))
        };
        let number = |v: Option<&OsString>, what: &str| -> Result<u64, String> {
            text(v, what)?
                .parse()
                .map_err(|_| format!("{what} is not a number"))
        };
        while i < args.len() {
            let Some(flag) = args[i].to_str().filter(|f| f.starts_with("--nest-")) else {
                if args[i] == "--" {
                    rest.extend_from_slice(&args[i..]);
                    break;
                }
                rest.push(args[i].clone());
                i += 1;
                continue;
            };
            seen = true;
            match flag {
                "--nest-incarnation" => {
                    incarnation = Some(text(args.get(i + 1), flag)?);
                    i += 2;
                }
                "--nest-version" => {
                    version = Some(number(args.get(i + 1), flag)?);
                    i += 2;
                }
                "--nest-depth" => {
                    depth = Some(number(args.get(i + 1), flag)? as u32);
                    i += 2;
                }
                "--nest-max-depth" => {
                    max_depth = Some(number(args.get(i + 1), flag)? as u32);
                    i += 2;
                }
                "--nest-memory" => {
                    memory = Some(number(args.get(i + 1), flag)?);
                    i += 2;
                }
                "--nest-pids" => {
                    pids = Some(number(args.get(i + 1), flag)?);
                    i += 2;
                }
                "--nest-grant" => {
                    let name = text(args.get(i + 1), "--nest-grant name")?;
                    let path = PathBuf::from(args.get(i + 2).ok_or("--nest-grant needs a path")?);
                    if !path.is_absolute() {
                        return Err("--nest-grant path must be absolute".to_owned());
                    }
                    let access = match text(args.get(i + 3), "--nest-grant access")?.as_str() {
                        "ro" => Access::ReadOnly,
                        "rw" => Access::ReadWrite,
                        _ => return Err("--nest-grant access must be ro or rw".to_owned()),
                    };
                    let delegable = match text(args.get(i + 4), "--nest-grant delegation")?.as_str()
                    {
                        "deleg" => true,
                        "own" => false,
                        _ => return Err("--nest-grant delegation must be deleg or own".to_owned()),
                    };
                    grants.push(Grant {
                        name,
                        path,
                        access,
                        delegable,
                    });
                    i += 5;
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        if !seen {
            return Ok((None, rest));
        }
        let missing = |what: &str| format!("a nested scope needs {what}");
        let policy = Policy {
            incarnation: incarnation.ok_or_else(|| missing("--nest-incarnation"))?,
            version: version.ok_or_else(|| missing("--nest-version"))?,
            depth: depth.ok_or_else(|| missing("--nest-depth"))?,
            max_depth: max_depth.ok_or_else(|| missing("--nest-max-depth"))?,
            bounds: Bounds {
                memory_bytes: memory.ok_or_else(|| missing("--nest-memory"))?,
                pids: pids.ok_or_else(|| missing("--nest-pids"))?,
            },
            grants,
        };
        Ok((Some(policy), rest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> Policy {
        Policy {
            incarnation: "p".into(),
            version: 3,
            depth: 1,
            max_depth: 3,
            bounds: Bounds {
                memory_bytes: 1 << 20,
                pids: 64,
            },
            grants: vec![
                Grant {
                    name: "work".into(),
                    path: "/w".into(),
                    access: Access::ReadWrite,
                    delegable: true,
                },
                Grant {
                    name: "usr".into(),
                    path: "/usr".into(),
                    access: Access::ReadOnly,
                    delegable: true,
                },
                Grant {
                    name: "own".into(),
                    path: "/w/own".into(),
                    access: Access::ReadWrite,
                    delegable: false,
                },
            ],
        }
    }

    #[test]
    fn a_policy_round_trips_through_the_launcher_arguments() {
        let p = policy();
        let mut args = p.to_args();
        args.extend([
            "--root".into(),
            "/r".into(),
            "--".into(),
            "--nest-version".into(),
        ]);
        let (got, rest) = Policy::split_args(&args).unwrap();
        assert_eq!(got, Some(p));
        // The command after `--` is never read as a flag.
        assert_eq!(
            rest,
            ["--root", "/r", "--", "--nest-version"].map(OsString::from)
        );
    }

    #[test]
    fn no_nest_flag_means_no_policy_and_a_partial_one_is_refused() {
        let plain: Vec<OsString> = ["--root", "/r", "--", "true"].map(OsString::from).to_vec();
        assert_eq!(Policy::split_args(&plain).unwrap(), (None, plain));
        let partial: Vec<OsString> = ["--nest-version", "1", "--", "true"]
            .map(OsString::from)
            .to_vec();
        assert!(Policy::split_args(&partial)
            .unwrap_err()
            .contains("--nest-incarnation"));
        let bad: Vec<OsString> = ["--nest-grant", "g", "rel", "rw", "own"]
            .map(OsString::from)
            .to_vec();
        assert!(Policy::split_args(&bad).is_err());
    }

    #[test]
    fn access_only_narrows() {
        assert!(Access::ReadWrite.allows(Access::ReadWrite));
        assert!(Access::ReadWrite.allows(Access::ReadOnly));
        assert!(Access::ReadOnly.allows(Access::ReadOnly));
        assert!(!Access::ReadOnly.allows(Access::ReadWrite));
    }

    #[test]
    fn the_effective_bound_is_the_least_along_the_ancestry() {
        let b = |m, p| Bounds {
            memory_bytes: m,
            pids: p,
        };
        assert_eq!(
            effective_bounds(&[b(100, 9), b(500, 3), b(50, 40)]),
            Some(b(50, 3))
        );
        assert_eq!(effective_bounds(&[]), None);
    }

    #[test]
    fn the_lexical_helpers_refuse_parent_components_and_pick_the_most_specific_grant() {
        assert!(clean(Path::new("/w/../etc"), "x").is_err());
        assert!(clean(Path::new("w"), "x").is_err());
        assert_eq!(
            clean(Path::new("/w/./a//b"), "x").unwrap(),
            PathBuf::from("/w/a/b")
        );
        let p = policy();
        assert_eq!(
            best_grant(&p.grants, Path::new("/w/own/x")).unwrap().1.name,
            "own"
        );
        assert_eq!(
            best_grant(&p.grants, Path::new("/w/x")).unwrap().1.name,
            "work"
        );
        assert!(best_grant(&p.grants, Path::new("/etc")).is_none());
        // A sibling that merely shares a string prefix is not inside the grant.
        assert!(best_grant(&p.grants, Path::new("/wx/y")).is_none());
    }
}
