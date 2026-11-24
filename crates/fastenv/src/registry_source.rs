// registry_source.rs — the live authorized source of the layer cache.
//
// Canonical docs:
//   - docs/technical/runtime-architecture/04-fastenv-service.md ("Registry and cache")
//   - docs/technical/runtime-architecture/09-security.md (cache-based authorization bypass)
//   - ctl/docs/technical/ci-node-oci-registry.md ("Authorized local descriptors",
//     wire transport `ctl-registry-descriptor-transport`)
//   - crates/fastenv/docs/service-seam.md ("Layer cache, as implemented")
//
// What this module is. `layer_cache::DescriptorSource` implemented over the
// authorized registry descriptor transport: a bounded, length-prefixed JSON
// frame on a Unix socket, answered with one open, content-verified file
// descriptor passed by `SCM_RIGHTS`. It replaces the test `FixtureSource` as
// the cache's source in production. Three things it does and the fixture
// could not:
//
//   1. Authority comes from a VERIFIED enrollment. `RegistryAuthority` maps a
//      `socket_grant::AdmittedAuthority` — the signed claims of a job or
//      controller token, bound by the gate to the sender the kernel named — to
//      a `RegistryGrant`. No field of a request widens it. The repository set
//      is the operator's registry enrollment, the digest set is the verified
//      token's image grant, the principal is `uid:<verified host uid>`, and
//      the grant dies with the token.
//   2. Repository, digest and policy revision are checked on EVERY call, a
//      warm cache hit included, and the authoritative check is the registry's
//      own, over the transport. The source caches no decision. It keeps only
//      the highest policy revision a reply has reported, and refuses a request
//      made under an older one before it asks (revisions only rise).
//   3. An authorizer that cannot be reached is `authority-unavailable`, never
//      permission. So is a reply that carries no descriptor, or one for
//      another digest, or one naming a path we did not ask for.
//
// What it is not. fastenv links no ctl crate (docs/engineering-strategy.md
// section 3: "The development harness is not a runtime dependency"), so the
// wire types here are fastenv's own and are kept field-compatible with
// `forge-flowd-protocol`'s `registry_describe` request and response. It never
// learns a path under `blobs/sha256/`: the only content it sees is the passed
// descriptor. It does not verify a signed job token — the grant host does
// (`socket_grant`) — and it does not unpack, pin or collect anything itself:
// `layer_cache` does, unchanged.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::backend::ImageRef;
use crate::layer_cache::{
    CacheRefusal, Described, DescriptorSource, ExpansionLimits, LaunchRequest, LayerCache, PinKind,
    PinnedLayer, SourceRefusal, SourceRequest,
};
use crate::socket_grant::AdmittedAuthority;

// ---- the wire ---------------------------------------------------------------

/// The request kind the transport answers. `ctl-registry-descriptor-transport`.
pub const REGISTRY_DESCRIBE_KIND: &str = "registry_describe";
/// The transport's protocol version. A daemon that implements another refuses.
pub const PROTOCOL: u32 = 1;
/// A frame longer than this is refused unread, in both directions.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// The descriptor kind of a layer. The cache never asks for a manifest.
pub const DESCRIPTOR_KIND_BLOB: &str = "blob";

/// The grant as the transport takes it. Every field is derived from a verified
/// enrollment by [`RegistryAuthority::grant_for`], never from a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireGrant {
    pub id: String,
    pub repositories: BTreeSet<String>,
    pub expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_until: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub warm_roots: BTreeSet<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
}

/// One authorization question on the wire. It cannot name a blob path: there
/// is no field for one, and `warm_root` is never sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRequest {
    pub protocol: u32,
    /// Always [`REGISTRY_DESCRIBE_KIND`].
    pub kind: String,
    pub repository: String,
    pub descriptor_kind: String,
    pub digest: String,
    pub policy_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_root: Option<PathBuf>,
    pub grant: WireGrant,
    /// The principal the kernel named for this caller. The host checks it
    /// against `SO_PEERCRED` and refuses a mismatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_principal: Option<String>,
    /// Defeat run only. Always false on the real path.
    #[serde(default)]
    pub defeat_bypass_reachability: bool,
    /// Defeat run only. Always false on the real path.
    #[serde(default)]
    pub defeat_trust_caller_principal: bool,
}

/// The transport's answer. A `Described` arrives with exactly one descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "descriptor", rename_all = "snake_case")]
pub enum WireResponse {
    Described {
        repository: String,
        kind: String,
        digest: String,
        media_type: String,
        size: u64,
        policy_revision: u64,
        grant_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warm_root: Option<PathBuf>,
    },
    Refused {
        reason: String,
    },
    Error {
        error_kind: String,
        message: String,
    },
}

/// Map the host's refusal text to a refusal of the cache's seam. The names are
/// the registry's own; an unknown one stays whole rather than being guessed at.
pub fn refusal_of(reason: &str) -> SourceRefusal {
    let name = reason
        .trim()
        .strip_prefix("refused:")
        .unwrap_or(reason)
        .trim();
    match name {
        "grant-revoked" => SourceRefusal::GrantRevoked,
        "grant-expired" => SourceRefusal::GrantExpired,
        "authority-unavailable" => SourceRefusal::AuthorityUnavailable,
        // The host's refusal does not carry the current revision, so the
        // source reports the newest it has observed. `0` means none yet.
        "stale-policy-revision" => SourceRefusal::StalePolicy { current: 0 },
        "repository-not-granted" => SourceRefusal::RepositoryNotGranted,
        "malformed-digest" => SourceRefusal::MalformedDigest,
        "not-found" => SourceRefusal::NotFound,
        "corrupt" => SourceRefusal::Corrupt,
        other => SourceRefusal::Other(other.to_string()),
    }
}

// ---- the transport ----------------------------------------------------------

/// One round trip of the descriptor transport: a frame out, a frame and at
/// most one passed descriptor back. An `Err` is a transport failure, which the
/// source reports as `authority-unavailable`.
pub trait DescriptorTransport {
    fn round_trip(&self, payload: &[u8]) -> io::Result<(Vec<u8>, Option<File>)>;
    /// Where the transport is, for a refusal message. Never secret.
    fn endpoint(&self) -> String;
}

/// The installed authorized registry transport: the local daemon's bounded
/// Unix socket. The path is configuration; this module never guesses it.
#[derive(Debug, Clone)]
pub struct UnixDescriptorTransport {
    socket: PathBuf,
}

impl UnixDescriptorTransport {
    pub fn at(socket: impl Into<PathBuf>) -> UnixDescriptorTransport {
        UnixDescriptorTransport {
            socket: socket.into(),
        }
    }
    pub fn socket(&self) -> &Path {
        &self.socket
    }
}

impl DescriptorTransport for UnixDescriptorTransport {
    fn round_trip(&self, payload: &[u8]) -> io::Result<(Vec<u8>, Option<File>)> {
        let mut stream = connect(&self.socket)?;
        send_frame(&stream, payload)?;
        recv_frame(&mut stream)
    }
    fn endpoint(&self) -> String {
        self.socket.display().to_string()
    }
}

/// `UnixStream::connect` at any path length. A `sun_path` holds 107 bytes, and
/// where the socket lands is configuration, so a longer path is reached
/// through its parent directory as `/proc/self/fd/<fd>/<name>`.
pub fn connect(path: &Path) -> io::Result<UnixStream> {
    if path.as_os_str().len() <= 107 {
        return UnixStream::connect(path);
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("socket path is too long: {}", path.display()),
        ));
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(parent)?;
    let short = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name);
    let r = UnixStream::connect(&short);
    drop(dir);
    r
}

/// A 4-byte big-endian length and the payload, the framing the transport
/// reads. No descriptor is ever sent outward.
pub fn send_frame(stream: &UnixStream, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame payload too large for u32",
        )
    })?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("frame of {len} bytes exceeds the {MAX_FRAME_BYTES}-byte limit"),
        ));
    }
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(payload);
    (&*stream).write_all(&frame)
}

/// Read one framed answer and the descriptor `SCM_RIGHTS` carried with it.
/// `MSG_CMSG_CLOEXEC` keeps the handle out of any child this process forks.
pub fn recv_frame(stream: &mut UnixStream) -> io::Result<(Vec<u8>, Option<File>)> {
    use std::os::fd::AsRawFd;
    let mut head = vec![0u8; 65536];
    let mut iov = libc::iovec {
        iov_base: head.as_mut_ptr().cast(),
        iov_len: head.len(),
    };
    let mut cmsg = [0u64; 4];
    // SAFETY: `msg` points at `iov` and `cmsg`, both live for the call, and
    // their lengths are the real ones. `recvmsg` writes only into them.
    let (n, raw) = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&cmsg) as _;
        let n = libc::recvmsg(stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC);
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the transport closed the connection",
            ));
        }
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let c = libc::CMSG_FIRSTHDR(&msg);
        let fd = if !c.is_null()
            && (*c).cmsg_level == libc::SOL_SOCKET
            && (*c).cmsg_type == libc::SCM_RIGHTS
        {
            Some(std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<RawFd>()))
        } else {
            None
        };
        (n as usize, fd)
    };
    // SAFETY: the kernel just installed `fd` in this process and nothing else
    // owns it, so `File` may take it.
    let file = raw.map(|fd| unsafe { File::from_raw_fd(fd) });

    let mut len = [0u8; 4];
    let in_head = if n < 4 {
        len[..n].copy_from_slice(&head[..n]);
        stream.read_exact(&mut len[n..])?;
        0
    } else {
        len.copy_from_slice(&head[..4]);
        n - 4
    };
    let total = u32::from_be_bytes(len) as usize;
    if total > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {total} bytes exceeds the {MAX_FRAME_BYTES}-byte limit"),
        ));
    }
    let mut payload = Vec::with_capacity(total);
    let take = in_head.min(total);
    payload.extend_from_slice(&head[4..4 + take]);
    if payload.len() < total {
        let mut rest = vec![0u8; total - payload.len()];
        stream.read_exact(&mut rest)?;
        payload.extend_from_slice(&rest);
    }
    Ok((payload, file))
}

// ---- authority: a verified enrollment becomes a registry grant --------------

/// What an operator grants one enrolled principal in the node registry. This
/// is the only place a repository name becomes authority. A pull request names
/// a repository; it never adds one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryEnrollment {
    pub principal: String,
    /// The incarnation this enrollment binds. `None` is a host controller
    /// enrolled by an operator-owned record; a workload binds one incarnation
    /// and a token for any other is refused.
    pub incarnation: Option<String>,
    pub repositories: BTreeSet<String>,
    /// An explicit offline authorization, in unix seconds. `None` is the
    /// default: when the authority is unreachable, nothing is served.
    pub offline_until: Option<u64>,
}

impl RegistryEnrollment {
    /// A workload enrollment for the incarnation `authority` was verified for.
    pub fn workload(
        authority: &AdmittedAuthority,
        repositories: &[&str],
    ) -> Result<RegistryEnrollment, GrantRefusal> {
        let incarnation = authority
            .incarnation
            .clone()
            .ok_or(GrantRefusal::NotAWorkload)?;
        Ok(RegistryEnrollment {
            principal: authority.principal.clone(),
            incarnation: Some(incarnation),
            repositories: repositories.iter().map(|r| r.to_string()).collect(),
            offline_until: None,
        })
    }

    /// A host controller enrollment: no incarnation, operator-named principal.
    pub fn controller(principal: &str, repositories: &[&str]) -> RegistryEnrollment {
        RegistryEnrollment {
            principal: principal.to_owned(),
            incarnation: None,
            repositories: repositories.iter().map(|r| r.to_string()).collect(),
            offline_until: None,
        }
    }
}

/// The authority the source asks with. Nothing here is a caller's word: the
/// token id, principal, job and digests come from verified claims, and the
/// repositories from the operator's registry enrollment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryGrant {
    /// The verified token's id. A label for the registry's audit, not a secret.
    pub id: String,
    pub repositories: BTreeSet<String>,
    /// Unix seconds. The verified token's expiry: the registry grant can never
    /// outlive the token it was derived from.
    pub expires_at: u64,
    pub offline_until: Option<u64>,
    /// `uid:<n>` for the uid the kernel reported for the verified sender. The
    /// transport host compares it with `SO_PEERCRED` and refuses a mismatch.
    pub principal: String,
    pub incarnation: Option<String>,
    pub job: String,
    /// The digests the verified token grants. A digest outside this set is
    /// not served, however reachable it is in the registry.
    pub digests: BTreeSet<String>,
}

impl RegistryGrant {
    fn wire(&self) -> WireGrant {
        WireGrant {
            id: self.id.clone(),
            repositories: self.repositories.clone(),
            expires_at: self.expires_at,
            offline_until: self.offline_until,
            // fastenv names no warm root: the expanded tree is the cache's own
            // and is never a registry read path.
            warm_roots: BTreeSet::new(),
            principal: Some(self.principal.clone()),
        }
    }
}

/// Why no grant could be derived. Each is a refusal before any socket is
/// touched, and each maps to a refusal of the cache's seam.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantRefusal {
    /// The verified principal has no registry enrollment.
    NotEnrolled,
    /// The enrollment binds another incarnation than the verified token's, or
    /// a workload token was presented against a controller enrollment.
    IncarnationMismatch,
    /// The enrollment grants no repository, so nothing is readable.
    NoRepositories,
    /// The verified token names no digest, so no pull can be authorized.
    NoDigests,
    /// The verified token is already dead.
    Expired,
    /// A controller record was asked for from a workload's authority.
    NotAWorkload,
}

impl GrantRefusal {
    pub fn name(&self) -> &'static str {
        match self {
            GrantRefusal::NotEnrolled => "registry-not-enrolled",
            GrantRefusal::IncarnationMismatch => "registry-incarnation-mismatch",
            GrantRefusal::NoRepositories => "repository-not-granted",
            GrantRefusal::NoDigests => "digest-not-granted",
            GrantRefusal::Expired => "grant-expired",
            GrantRefusal::NotAWorkload => "registry-not-a-workload",
        }
    }
    /// How the cache's caller sees it. Every one is a refusal.
    pub fn as_source_refusal(&self) -> SourceRefusal {
        match self {
            // No live registry authority for this caller. Not "unsure": a
            // caller the authority does not know holds no grant.
            GrantRefusal::NotEnrolled
            | GrantRefusal::IncarnationMismatch
            | GrantRefusal::NotAWorkload => SourceRefusal::GrantRevoked,
            GrantRefusal::NoRepositories => SourceRefusal::RepositoryNotGranted,
            GrantRefusal::NoDigests => SourceRefusal::NotFound,
            GrantRefusal::Expired => SourceRefusal::GrantExpired,
        }
    }
}

impl std::fmt::Display for GrantRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::error::Error for GrantRefusal {}

/// The operator-owned map from a verified principal to its registry
/// repositories. Revoking here takes effect on the next call, warm cache or
/// not, because the source asks on every call.
#[derive(Debug, Default)]
pub struct RegistryAuthority {
    inner: Mutex<BTreeMap<String, RegistryEnrollment>>,
}

impl RegistryAuthority {
    pub fn new() -> RegistryAuthority {
        RegistryAuthority::default()
    }

    /// Record one enrollment. An enrollment with no repository is refused
    /// here rather than becoming a grant that reads nothing.
    pub fn enroll(&self, e: RegistryEnrollment) -> Result<(), GrantRefusal> {
        if e.repositories.is_empty() {
            return Err(GrantRefusal::NoRepositories);
        }
        self.lock().insert(e.principal.clone(), e);
        Ok(())
    }

    /// Drop an enrollment. Every later call for that principal is refused.
    pub fn unenroll(&self, principal: &str) {
        self.lock().remove(principal);
    }

    /// Withdraw one repository from one principal. A warm cache gives no
    /// exception: the next call is refused `repository-not-granted`.
    pub fn revoke_repository(&self, principal: &str, repository: &str) {
        if let Some(e) = self.lock().get_mut(principal) {
            e.repositories.remove(repository);
        }
    }

    /// Allow offline use of this principal's grant until `until` (unix
    /// seconds). Without it an unreachable authority serves nothing.
    pub fn set_offline_until(&self, principal: &str, until: Option<u64>) {
        if let Some(e) = self.lock().get_mut(principal) {
            e.offline_until = until;
        }
    }

    pub fn enrollment(&self, principal: &str) -> Option<RegistryEnrollment> {
        self.lock().get(principal).cloned()
    }

    /// Derive the registry grant of one verified admitted request. `now` is
    /// unix seconds.
    pub fn grant_for(
        &self,
        a: &AdmittedAuthority,
        now: u64,
    ) -> Result<RegistryGrant, GrantRefusal> {
        let e = self
            .lock()
            .get(&a.principal)
            .cloned()
            .ok_or(GrantRefusal::NotEnrolled)?;
        if e.incarnation != a.incarnation {
            return Err(GrantRefusal::IncarnationMismatch);
        }
        if e.repositories.is_empty() {
            return Err(GrantRefusal::NoRepositories);
        }
        // The token's clock is epoch milliseconds; the registry's is seconds.
        // Truncating keeps the grant no longer-lived than the token.
        let expires_at = a.expires_ms / 1000;
        if now >= expires_at {
            return Err(GrantRefusal::Expired);
        }
        let digests = a.granted_digests();
        if digests.is_empty() {
            return Err(GrantRefusal::NoDigests);
        }
        Ok(RegistryGrant {
            id: a.token_id.clone(),
            repositories: e.repositories,
            expires_at,
            offline_until: e.offline_until,
            principal: format!("uid:{}", a.host_uid),
            incarnation: a.incarnation.clone(),
            job: a.job.clone(),
            digests,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, RegistryEnrollment>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

// ---- the source -------------------------------------------------------------

/// A switch that turns one check off so a test can show it is load-bearing.
/// It exists only when debug assertions are on, as `socket_grant::Defeat` does.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// Skip the per-call repository, digest and policy-revision checks, and
    /// ask the transport host to skip repository reachability too. A warm
    /// cache then serves a layer the current policy no longer authorizes.
    BypassCurrentAuthorization,
}

/// `layer_cache::DescriptorSource` over the authorized registry descriptor
/// transport. It holds no decision from an earlier call.
pub struct LiveRegistrySource<T: DescriptorTransport> {
    transport: T,
    /// The highest policy revision a reply has reported. Revisions only rise,
    /// so a request under an older one is stale without asking.
    observed_revision: AtomicU64,
    calls: AtomicU64,
    #[cfg(debug_assertions)]
    pub defeat: Defeat,
}

impl<T: DescriptorTransport> LiveRegistrySource<T> {
    pub fn new(transport: T) -> LiveRegistrySource<T> {
        LiveRegistrySource {
            transport,
            observed_revision: AtomicU64::new(0),
            calls: AtomicU64::new(0),
            #[cfg(debug_assertions)]
            defeat: Defeat::None,
        }
    }

    /// How many times the transport was asked. A warm hit raises it too.
    pub fn calls(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }

    /// The newest policy revision the registry has reported. `0` until one has.
    pub fn observed_revision(&self) -> u64 {
        self.observed_revision.load(Ordering::SeqCst)
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    #[cfg(debug_assertions)]
    fn bypassing(&self) -> bool {
        self.defeat == Defeat::BypassCurrentAuthorization
    }
    #[cfg(not(debug_assertions))]
    fn bypassing(&self) -> bool {
        false
    }
}

/// `sha256:<64 lowercase hex>` and nothing else. The same rule the cache uses,
/// applied before anything reaches a socket.
fn digest_is_canonical(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

impl<T: DescriptorTransport> DescriptorSource for LiveRegistrySource<T> {
    type Grant = RegistryGrant;

    fn describe(
        &self,
        grant: &RegistryGrant,
        req: &SourceRequest<'_>,
        now: u64,
    ) -> Result<Described, SourceRefusal> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let bypass = self.bypassing();

        // The grant's own life first: a dead grant asks nothing.
        if now >= grant.expires_at {
            return Err(SourceRefusal::GrantExpired);
        }
        // A malformed digest is refused by name here, so it never reaches the
        // socket and can never be read as a path.
        if !digest_is_canonical(req.digest) {
            return Err(SourceRefusal::MalformedDigest);
        }
        if !bypass {
            // Repository and digest, on every call. A warm cache is not
            // permission: the tree on disk is not consulted here at all.
            if !grant.repositories.contains(req.repository) {
                return Err(SourceRefusal::RepositoryNotGranted);
            }
            // Outside the verified token's digest grant. Absent and
            // unreachable are one answer, as the registry's HTTP path answers
            // 404 for both.
            if !grant.digests.contains(req.digest) {
                return Err(SourceRefusal::NotFound);
            }
            // Revisions only rise, so one older than a revision already
            // observed is stale without asking the host.
            let observed = self.observed_revision();
            if req.policy_revision < observed {
                return Err(SourceRefusal::StalePolicy { current: observed });
            }
        }

        let wire = WireRequest {
            protocol: PROTOCOL,
            kind: REGISTRY_DESCRIBE_KIND.to_string(),
            repository: req.repository.to_string(),
            descriptor_kind: DESCRIPTOR_KIND_BLOB.to_string(),
            digest: req.digest.to_string(),
            policy_revision: req.policy_revision,
            // No warm root: fastenv reads no registry path.
            warm_root: None,
            grant: grant.wire(),
            caller_principal: Some(grant.principal.clone()),
            defeat_bypass_reachability: bypass,
            defeat_trust_caller_principal: false,
        };
        let payload = serde_json::to_vec(&wire)
            .map_err(|e| SourceRefusal::Other(format!("cannot encode the request: {e}")))?;

        // An authorizer that cannot be reached is not permission.
        let (bytes, file) = self.transport.round_trip(&payload).map_err(|e| {
            tracing::warn!(
                endpoint = %self.transport.endpoint(),
                error = %e,
                "the registry descriptor transport is unreachable"
            );
            SourceRefusal::AuthorityUnavailable
        })?;

        let answer: WireResponse = match serde_json::from_slice(&bytes) {
            Ok(a) => a,
            Err(e) => return Err(SourceRefusal::Other(format!("unreadable answer: {e}"))),
        };
        match answer {
            WireResponse::Refused { reason } => {
                let r = refusal_of(&reason);
                // Report the newest revision we know for a stale answer.
                if let SourceRefusal::StalePolicy { .. } = r {
                    return Err(SourceRefusal::StalePolicy {
                        current: self.observed_revision(),
                    });
                }
                Err(r)
            }
            WireResponse::Error { error_kind, .. } => Err(SourceRefusal::Other(error_kind)),
            WireResponse::Described {
                repository,
                kind,
                digest,
                size,
                policy_revision,
                warm_root,
                ..
            } => {
                // A reply is only as good as its checks. Each failure below is
                // a refusal: nothing is handed to the cache.
                self.observed_revision
                    .fetch_max(policy_revision, Ordering::SeqCst);
                let Some(file) = file else {
                    return Err(SourceRefusal::Other("no-descriptor-passed".into()));
                };
                if warm_root.is_some() {
                    // fastenv asked for no warm root, so an answer naming a
                    // path is not an answer to this request.
                    return Err(SourceRefusal::Other("unsolicited-warm-root".into()));
                }
                if kind != DESCRIPTOR_KIND_BLOB {
                    return Err(SourceRefusal::Other("descriptor-kind-mismatch".into()));
                }
                if repository != req.repository {
                    return Err(SourceRefusal::Other(
                        "descriptor-repository-mismatch".into(),
                    ));
                }
                if digest != req.digest {
                    return Err(SourceRefusal::Other("descriptor-digest-mismatch".into()));
                }
                if !bypass && policy_revision != req.policy_revision {
                    // The registry answered under another revision than the
                    // one the caller was authorized under.
                    return Err(SourceRefusal::StalePolicy {
                        current: policy_revision,
                    });
                }
                Ok(Described { digest, size, file })
            }
        }
    }
}

// ---- pull and launch preparation -------------------------------------------

/// Why a preparation did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareRefusal {
    /// No grant could be derived from the verified authority.
    Grant(GrantRefusal),
    /// The image reference is not `sha256:<64 hex>`, or names no repository.
    MalformedImage,
    /// The cache refused. A source refusal keeps the source's name.
    Cache(CacheRefusal),
}

impl PrepareRefusal {
    pub fn name(&self) -> &'static str {
        match self {
            PrepareRefusal::Grant(g) => g.name(),
            PrepareRefusal::MalformedImage => "malformed-digest",
            PrepareRefusal::Cache(c) => c.name(),
        }
    }
}

impl std::fmt::Display for PrepareRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {:?}", self.name(), self)
    }
}

impl std::error::Error for PrepareRefusal {}

/// Pull and launch preparation over the live transport: derive the grant from
/// the verified authority, ask the registry, pin before any byte is used, and
/// expand under the cache's bounds. The cache does the unpack, the pin and the
/// GC; this is the authorization in front of it.
pub struct Preparation<'a, S: DescriptorSource<Grant = RegistryGrant>> {
    pub cache: &'a LayerCache,
    pub source: &'a S,
    pub authority: &'a RegistryAuthority,
}

impl<'a, S: DescriptorSource<Grant = RegistryGrant>> Preparation<'a, S> {
    pub fn new(
        cache: &'a LayerCache,
        source: &'a S,
        authority: &'a RegistryAuthority,
    ) -> Preparation<'a, S> {
        Preparation {
            cache,
            source,
            authority,
        }
    }

    /// One `pull` and `prepare`: the layer `image` names, pinned for `holder`.
    /// `policy_revision` is the revision the caller was authorized under, and
    /// `now` is unix seconds.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        &self,
        admitted: &AdmittedAuthority,
        image: &ImageRef,
        holder: &str,
        policy_revision: u64,
        limits: ExpansionLimits,
        now: u64,
    ) -> Result<PinnedLayer, PrepareRefusal> {
        if image.repository.is_empty() || !image.digest_is_valid() {
            return Err(PrepareRefusal::MalformedImage);
        }
        let grant = self
            .authority
            .grant_for(admitted, now)
            .map_err(PrepareRefusal::Grant)?;
        self.cache
            .launch(
                self.source,
                &grant,
                &LaunchRequest {
                    principal: &admitted.principal,
                    holder,
                    repository: &image.repository,
                    digest: &image.digest,
                    policy_revision,
                    limits,
                },
                now,
            )
            .map_err(PrepareRefusal::Cache)
    }

    /// Promote a prepared pin to the kind a launched incarnation holds.
    pub fn promote(&self, pin: &mut PinnedLayer, kind: PinKind) -> Result<(), PrepareRefusal> {
        self.cache.promote(pin, kind).map_err(PrepareRefusal::Cache)
    }

    /// Immediately before exec: ask the registry again, and re-check the pin
    /// and the tree against its manifest. Authorization that was true at
    /// preparation is not authorization now.
    pub fn recheck(
        &self,
        admitted: &AdmittedAuthority,
        image: &ImageRef,
        pin: &PinnedLayer,
        policy_revision: u64,
        now: u64,
    ) -> Result<(), PrepareRefusal> {
        if image.repository.is_empty() || !image.digest_is_valid() {
            return Err(PrepareRefusal::MalformedImage);
        }
        let grant = self
            .authority
            .grant_for(admitted, now)
            .map_err(PrepareRefusal::Grant)?;
        let described = self
            .source
            .describe(
                &grant,
                &SourceRequest {
                    // A recheck is no preparation, so it has no deadline.
                    deadline: None,
                    repository: &image.repository,
                    digest: &image.digest,
                    policy_revision,
                },
                now,
            )
            .map_err(|r| PrepareRefusal::Cache(CacheRefusal::Source(r)))?;
        if described.digest != image.digest {
            return Err(PrepareRefusal::Cache(CacheRefusal::SourceDigestMismatch));
        }
        self.cache.recheck(pin).map_err(PrepareRefusal::Cache)
    }

    /// Release one pin. The layer becomes collectable when no pin is left.
    pub fn release(&self, pin: &PinnedLayer) -> Result<(), PrepareRefusal> {
        self.cache.release(pin).map_err(PrepareRefusal::Cache)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant_of(digests: &[&str]) -> RegistryGrant {
        RegistryGrant {
            id: "t-1".into(),
            repositories: ["acme/render".to_string()].into_iter().collect(),
            expires_at: 1_000,
            offline_until: None,
            principal: "uid:1000".into(),
            incarnation: None,
            job: "job-1".into(),
            digests: digests.iter().map(|d| d.to_string()).collect(),
        }
    }

    #[test]
    fn the_wire_request_carries_the_fields_the_transport_names_and_no_path() {
        let d = format!("sha256:{}", "a".repeat(64));
        let wire = WireRequest {
            protocol: PROTOCOL,
            kind: REGISTRY_DESCRIBE_KIND.into(),
            repository: "acme/render".into(),
            descriptor_kind: DESCRIPTOR_KIND_BLOB.into(),
            digest: d.clone(),
            policy_revision: 7,
            warm_root: None,
            grant: grant_of(&[&d]).wire(),
            caller_principal: Some("uid:1000".into()),
            defeat_bypass_reachability: false,
            defeat_trust_caller_principal: false,
        };
        let v: serde_json::Value = serde_json::from_slice(&serde_json::to_vec(&wire).unwrap())
            .expect("the request encodes as JSON");
        let obj = v.as_object().unwrap();
        // The field names `forge-flowd-protocol`'s `RegistryDescribeRequest`
        // reads. A missing one would be a protocol error, not a refusal.
        for k in [
            "protocol",
            "kind",
            "repository",
            "descriptor_kind",
            "digest",
            "policy_revision",
            "grant",
            "caller_principal",
            "defeat_bypass_reachability",
            "defeat_trust_caller_principal",
        ] {
            assert!(obj.contains_key(k), "the request must carry {k}: {v}");
        }
        assert_eq!(v["kind"], serde_json::json!("registry_describe"));
        assert_eq!(v["protocol"], serde_json::json!(1));
        // No warm root and no warm roots on the grant: nothing names a path.
        assert!(!obj.contains_key("warm_root"), "{v}");
        assert!(v["grant"].get("warm_roots").is_none(), "{v}");
        assert!(
            !serde_json::to_string(&v).unwrap().contains("blobs/sha256"),
            "the request must never name a blob path: {v}"
        );
    }

    #[test]
    fn every_refusal_name_the_registry_uses_decodes() {
        for (reason, want) in [
            ("refused: grant-revoked", SourceRefusal::GrantRevoked),
            ("refused: grant-expired", SourceRefusal::GrantExpired),
            (
                "refused: authority-unavailable",
                SourceRefusal::AuthorityUnavailable,
            ),
            (
                "refused: repository-not-granted",
                SourceRefusal::RepositoryNotGranted,
            ),
            ("refused: malformed-digest", SourceRefusal::MalformedDigest),
            ("refused: not-found", SourceRefusal::NotFound),
            ("refused: corrupt", SourceRefusal::Corrupt),
        ] {
            assert_eq!(refusal_of(reason), want, "{reason}");
            assert_eq!(refusal_of(reason).name(), want.name());
        }
        assert_eq!(
            refusal_of("refused: stale-policy-revision"),
            SourceRefusal::StalePolicy { current: 0 }
        );
        // A name this build does not know stays whole rather than being
        // guessed at, and is still a refusal.
        assert_eq!(
            refusal_of("refused: unauthorized-warm-root"),
            SourceRefusal::Other("unauthorized-warm-root".into())
        );
        assert_eq!(
            refusal_of("refused: unauthorized-warm-root").name(),
            "source-error"
        );
    }

    #[test]
    fn a_digest_that_is_not_canonical_is_not_canonical() {
        let ok = format!("sha256:{}", "a".repeat(64));
        assert!(digest_is_canonical(&ok));
        for bad in [
            "",
            "sha256:",
            "sha512:aaaa",
            &format!("sha256:{}", "A".repeat(64)),
            &format!("sha256:{}", "a".repeat(63)),
            &format!("sha256:{}", "a".repeat(65)),
            "blobs/sha256/aaaa",
            &format!("sha256:{}/../x", "a".repeat(59)),
        ] {
            assert!(!digest_is_canonical(bad), "{bad} must not be canonical");
        }
    }

    #[test]
    fn a_grant_refusal_is_always_a_refusal_with_a_name() {
        for r in [
            GrantRefusal::NotEnrolled,
            GrantRefusal::IncarnationMismatch,
            GrantRefusal::NoRepositories,
            GrantRefusal::NoDigests,
            GrantRefusal::Expired,
            GrantRefusal::NotAWorkload,
        ] {
            assert!(!r.name().is_empty());
            // Nothing maps to an allow, and nothing maps to "unsure".
            let s = r.as_source_refusal();
            assert!(!s.name().is_empty(), "{r:?}");
        }
    }
}
