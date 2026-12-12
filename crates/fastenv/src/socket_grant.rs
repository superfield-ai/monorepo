// socket_grant.rs — job-scoped signed tokens for the fastenv service socket.
//
// Canonical docs:
//   - docs/technical/runtime-architecture/09-security.md ("Socket access and
//     principal assignment", owner decision of 25 October 2026)
//   - crates/fastenv/docs/service-seam.md ("Socket grant, as implemented")
//
// Authority is carried by a token, never by a connection. An accepted
// connection establishes only the initial peer identity; connection creation
// identity alone cannot establish sender identity. Every request presents a
// token, and the daemon verifies the actual request sender (via SCM_CREDENTIALS
// and a pinned pidfd) bound to the enrolled incarnation, cgroup, boot and token,
// with bounded framing.
// Passing a connected descriptor to another process delegates nothing:
// a live original holder transferring both descriptor and token to another
// enrolled process cannot authorize that process. Authorized application proxying
// is outside this guarantee.
//
// Fail closed. A token that is malformed, forged, from another service
// generation, copied to another peer, expired, or revoked is refused with a
// reason by name. Nothing here logs or returns token material: refusals and
// the journal carry the token ID, which is a label and not a secret.
//
// What this module does not do (see the service-seam "Socket grant" section):
// it does not terminate a running `exec` when its token is revoked. The one
// operator command that issues a token to another process is CCSD's watcher
// token (`watcher_token.rs`, `fastenv issue-watcher-token`), and its grant is
// built only by [`watcher_grant`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;

use crate::backend::{IncarnationId, Lifecycle, Refusal};
use crate::journal::{fresh_uuid, Clock, IncarnationView, Journal};
use crate::recovery::{LinuxProbe, Observed, Pin, ProcessProbe};

// ---- names ------------------------------------------------------------------

/// Refusal reasons the owner decision names.
pub const GRANT_REVOKED: &str = "grant-revoked";
pub const GRANT_EXPIRED: &str = "grant-expired";
pub const TOKEN_AUDIENCE_MISMATCH: &str = "token-audience-mismatch";

/// Refusal reasons this implementation adds. The canon does not name them.
/// Each is a refusal, so the direction is the safe one.
pub const TOKEN_MISSING: &str = "token-missing";
pub const TOKEN_INVALID: &str = "token-invalid";
pub const RECOVERY_INCOMPLETE: &str = "recovery-incomplete";
pub const PERSISTENCE_FAILED: &str = "persistence-failed";
pub const PEER_UNVERIFIABLE: &str = "peer-unverifiable";
pub const OPERATION_NOT_GRANTED: &str = "operation-not-granted";
pub const SCOPE_DENIED: &str = "scope-denied";
pub const SCOPE_REQUIRED: &str = "scope-required";
/// A policy-tightening transaction fences the job: no issue, delegation or mediated operation proceeds.
pub const POLICY_FENCED: &str = "policy-fenced";
pub const NOT_GRANTED: &str = "not-granted";
pub const GRANT_WIDER_THAN_PARENT: &str = "grant-wider-than-parent";
/// The grant's token would be longer than [`MAX_TOKEN_BYTES`], so no gate would ever read it.
pub const TOKEN_TOO_LARGE: &str = "token-too-large";
pub const TTL_INVALID: &str = "ttl-invalid";
pub const BUDGET_EXHAUSTED: &str = "budget-exhausted";
pub const RESERVED_ATTRIBUTE: &str = "reserved-attribute";
pub const HOST_HOOK_REFUSED: &str = "host-hook-refused";
pub const HOST_PATH_REFUSED: &str = "host-path-refused";
pub const HOST_ACCOUNT_UNAUTHORIZED: &str = "host-account-unauthorized";
pub const UNSUPPORTED_TIER: &str = "unsupported-tier";
pub const NOT_ENROLLED: &str = "not-enrolled";

/// The default token lifetime: 15 minutes.
pub const DEFAULT_TTL_MS: u64 = 15 * 60 * 1000;
/// The longest token lifetime: 60 minutes.
pub const MAX_TTL_MS: u64 = 60 * 60 * 1000;
/// A token line longer than this is refused unread.
pub const MAX_TOKEN_BYTES: usize = 16 * 1024;
/// A request line longer than this is refused unread.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;
/// Three refusals close a connection.
pub const REFUSALS_BEFORE_CLOSE: u32 = 3;

const TOKEN_PREFIX: &str = "fgt1";
/// The length of the token's last part: an HMAC-SHA256 in hex.
const MAC_HEX: usize = 64;
const SERVICE: &str = "fastenv";

fn refuse(field: &str, reason: &str) -> Refusal {
    Refusal::new(field, reason, None)
}

// ---- HMAC-SHA256 ------------------------------------------------------------

/// The token MAC: HMAC-SHA256 from the `hmac` crate over the `sha2` digest. A cryptographic primitive is
/// imported, never hand-written ("Buy versus build", step 5).
type TokenMac = Hmac<Sha256>;

/// A fresh token MAC keyed with `key`. HMAC takes a key of any length, so this never fails.
fn token_mac(key: &[u8], msg: &[u8]) -> TokenMac {
    let mut mac = TokenMac::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(msg);
    mac
}

// ---- the grant --------------------------------------------------------------

/// What a token may do. No field carries a host command, a host path or a URL.
/// An empty set grants nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    /// Service operations, such as `exec` or `status`.
    pub ops: BTreeSet<String>,
    pub deployments: BTreeSet<String>,
    pub services: BTreeSet<String>,
    /// Replica families. A family `F` admits exactly the service names `F-r<seq>`
    /// ([`Grant::admits_service`]). Left out of the claims when empty, so a grant without families
    /// signs to the bytes it signed to before the field existed.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub replica_families: BTreeSet<String>,
    /// Image digests (`sha256:<hex>`) or operator-catalogued CLI names.
    pub images: BTreeSet<String>,
    /// Operator-declared endpoint IDs, such as `queue-api` or `collector`.
    pub endpoints: BTreeSet<String>,
    /// Operator-registered mount and volume IDs. Never a host path.
    pub mounts: BTreeSet<String>,
    pub tiers: BTreeSet<String>,
    pub profiles: BTreeSet<String>,
    /// Per-request ceilings: a request naming a resource the grant has no
    /// ceiling for is refused.
    pub ceilings: BTreeMap<String, u64>,
    /// Mutations the token and its whole descendant tree may admit. `None`
    /// sets no limit of its own. A child is charged against every ancestor.
    pub mutation_budget: Option<u64>,
}

/// Whether `name` is `family`, then `-r`, then a replica sequence: 1 to 10 ASCII digits, the first
/// not `0`.
fn in_family(name: &str, family: &str) -> bool {
    name.strip_prefix(family)
        .and_then(|rest| rest.strip_prefix("-r"))
        .is_some_and(|seq| {
            (1..=10).contains(&seq.len())
                && !seq.starts_with('0')
                && seq.bytes().all(|b| b.is_ascii_digit())
        })
}

impl Grant {
    /// Whether the grant holds the service `name`: listed in `services`, or admitted by a family of
    /// `replica_families`. Every scope check asks this and nothing else.
    pub fn admits_service(&self, name: &str) -> bool {
        self.services.contains(name) || self.replica_families.iter().any(|f| in_family(name, f))
    }

    /// Whether `self` asks for nothing `parent` does not already hold.
    pub fn within(&self, parent: &Grant) -> bool {
        self.ops.is_subset(&parent.ops)
            && self.deployments.is_subset(&parent.deployments)
            && self.services.iter().all(|s| parent.admits_service(s))
            // A family is covered only by the same family: no list of names covers every sequence.
            && self.replica_families.is_subset(&parent.replica_families)
            && self.images.is_subset(&parent.images)
            && self.endpoints.is_subset(&parent.endpoints)
            && self.mounts.is_subset(&parent.mounts)
            && self.tiers.is_subset(&parent.tiers)
            && self.profiles.is_subset(&parent.profiles)
            && self
                .ceilings
                .iter()
                .all(|(k, v)| parent.ceilings.get(k).is_some_and(|p| v <= p))
            && match (self.mutation_budget, parent.mutation_budget) {
                (_, None) => true,
                (Some(c), Some(p)) => c <= p,
                (None, Some(_)) => false,
            }
    }
}

/// The signed claims. A missing or unknown claim fails to parse and is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claims {
    v: u32,
    tid: String,
    /// The service the token is for. Always `fastenv`.
    aud_service: String,
    aud_principal: String,
    svc_gen: String,
    /// The immutable incarnation ID of a sandbox caller. Empty for a host
    /// controller.
    incarnation: String,
    job: String,
    /// Parent token IDs, root first. Empty for a root token.
    ancestors: Vec<String>,
    grant: Grant,
    iat_ms: u64,
    exp_ms: u64,
}

/// A bearer token. It is a secret: `Debug` and `Display` never print it.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    /// The wire form, for the holder to present. Do not log it.
    pub fn expose(&self) -> &str {
        &self.0
    }
    pub fn from_wire(s: &str) -> Token {
        Token(s.to_owned())
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted token>")
    }
}

/// What the issuer learns about a token it issued.
#[derive(Debug, Clone)]
pub struct Issued {
    pub token: Token,
    pub token_id: String,
    pub expires_ms: u64,
}

/// The operations CCSD's lifecycle watcher may hold, and no other (runtime chapter 7: the watcher
/// "may query fastenv's scoped attestation/snapshot interface without acquiring launch or exec
/// authority"). All three are read-shaped: they launch, exec, signal and release nothing.
pub const WATCHER_OPS: [&str; 3] = ["attest", "attest_snapshot", "present_receipt"];

/// A watcher token was asked for with no operation, or with one outside [`WATCHER_OPS`].
pub const WATCHER_SCOPE_REFUSED: &str = "watcher-scope-refused";

/// The grant of a watcher token: exactly `ops`, each one of [`WATCHER_OPS`], and nothing else. No
/// deployment, service, image, endpoint, mount, tier, profile or ceiling, and no delegation. The
/// mutation budget is left unset: `attest` is a read with no charge in [`VERBS`], so
/// a budget would never be spent, and the op set already admits nothing
/// else. An empty list, an
/// operation outside the three, or a name given twice is refused as [`WATCHER_SCOPE_REFUSED`]: the
/// operator gets the scope it asked for or no token.
pub fn watcher_grant(ops: &[String]) -> Result<Grant, Refusal> {
    if ops.is_empty() {
        return Err(refuse("ops", WATCHER_SCOPE_REFUSED));
    }
    let mut set = BTreeSet::new();
    for op in ops {
        if !WATCHER_OPS.contains(&op.as_str()) || !set.insert(op.clone()) {
            return Err(refuse("ops", WATCHER_SCOPE_REFUSED));
        }
    }
    Ok(Grant {
        ops: set,
        ..Grant::default()
    })
}

// ---- peers and enrollment ---------------------------------------------------

/// A process the kernel says is on the other end of a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub uid: u32,
    pub pid: u32,
    pub start_time: u64,
    pub cgroup: String,
}

/// Proof of who is on a connection, read again for every request.
pub trait PeerProof: Send {
    /// The peer as the host sees it now. `None` when the process is gone.
    fn now(&self) -> io::Result<Option<Peer>>;
}

/// One process held by a pidfd. The pidfd names one process, so a reused PID
/// is never taken for it.
struct Pinned {
    uid: u32,
    pid: u32,
    pin: Box<dyn Pin>,
}

impl Pinned {
    fn of(pid: u32, uid: u32) -> io::Result<Pinned> {
        let probe = LinuxProbe::new(Path::new("/sys/fs/cgroup"), "");
        let first = crate::recovery::observe_proc(Path::new("/proc"), pid)?;
        let pin = probe
            .pin(pid)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the process is gone"))?;
        // The PID could have been reused before the pidfd opened.
        if first.is_none() || pin.observed()? != first {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the process identity changed while it was pinned",
            ));
        }
        Ok(Pinned { uid, pid, pin })
    }

    fn now(&self) -> io::Result<Option<Peer>> {
        Ok(self.pin.observed()?.map(|o: Observed| Peer {
            uid: self.uid,
            pid: self.pid,
            start_time: o.start_time,
            cgroup: o.cgroup,
        }))
    }
}

/// SO_PEERCRED plus a pidfd held for the life of the connection. It names the
/// process that created the connection, which is not always the process that
/// sends a request on it: a connected descriptor can be passed on. It never
/// authorizes a request on a stream by itself (`Conn::admit_sender`).
pub struct StreamPeer(Pinned);

impl StreamPeer {
    pub fn of(stream: &UnixStream) -> io::Result<StreamPeer> {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `cred` and `len` are valid for the call; SO_PEERCRED fills a ucred.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        if cred.pid <= 0 {
            // The peer is in a PID namespace the daemon cannot see.
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the peer has no PID in the daemon's namespace",
            ));
        }
        Ok(StreamPeer(Pinned::of(cred.pid as u32, cred.uid)?))
    }
}

impl PeerProof for StreamPeer {
    fn now(&self) -> io::Result<Option<Peer>> {
        self.0.now()
    }
}

/// The process that sent one request, named by the kernel's `SCM_CREDENTIALS`
/// for the bytes of that request and pinned through a pidfd.
///
/// The kernel lets a sender name another PID only with `CAP_SYS_ADMIN` over
/// that PID's namespace, and another uid only with `CAP_SETUID`. A fastenv job
/// holds no capability (`ns::drop_all_capabilities`). The PID is read when the
/// gate reads the bytes: a sender that exited by then is refused, and a reused
/// PID names a process whose start time no enrollment holds.
pub struct SenderPeer(Pinned);

impl SenderPeer {
    /// Pin the sender. Fails if the process is gone or changed before it was
    /// pinned.
    pub fn of(pid: u32, uid: u32) -> io::Result<SenderPeer> {
        Ok(SenderPeer(Pinned::of(pid, uid)?))
    }
}

impl PeerProof for SenderPeer {
    fn now(&self) -> io::Result<Option<Peer>> {
        self.0.now()
    }
}

/// Who a peer must be to hold tokens for a principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enrollment {
    pub principal: String,
    /// The immutable incarnation of a sandbox caller. `None` for a host
    /// controller enrolled by an operator-owned record.
    pub incarnation: Option<IncarnationId>,
    pub host_uid: u32,
    pub boot_id: String,
    pub pid: u32,
    pub start_time: u64,
    pub cgroup: String,
}

impl Enrollment {
    /// A sandbox caller, from the durable identity the journal holds.
    pub fn workload(
        principal: &str,
        view: &IncarnationView,
        host_uid: u32,
    ) -> Result<Enrollment, Refusal> {
        let id = view
            .identity
            .as_ref()
            .ok_or_else(|| refuse("incarnation", "identity-not-durable"))?;
        Ok(Enrollment {
            principal: principal.to_owned(),
            incarnation: Some(view.id.clone()),
            host_uid,
            boot_id: id.boot_id.clone(),
            pid: id.pid,
            start_time: id.start_time,
            cgroup: id.cgroup.clone(),
        })
    }

    /// A host controller, pinned by the operator to one process.
    pub fn controller(principal: &str, peer: &Peer, boot_id: &str) -> Enrollment {
        Enrollment {
            principal: principal.to_owned(),
            incarnation: None,
            host_uid: peer.uid,
            boot_id: boot_id.to_owned(),
            pid: peer.pid,
            start_time: peer.start_time,
            cgroup: peer.cgroup.clone(),
        }
    }

    fn matches(&self, p: &Peer) -> bool {
        p.uid == self.host_uid
            && p.pid == self.pid
            && p.start_time == self.start_time
            && p.cgroup == self.cgroup
    }
}

// ---- the authority ----------------------------------------------------------

struct TokenRec {
    claims: Claims,
    spent: u64,
}

struct ConnRec {
    stream: Option<UnixStream>,
    /// Every token ID this connection presented, and each one's ancestors.
    seen: BTreeSet<String>,
}

#[derive(Default)]
struct Inner {
    ready: bool,
    enrollments: BTreeMap<String, Enrollment>,
    tokens: BTreeMap<String, TokenRec>,
    conns: BTreeMap<u64, ConnRec>,
    next_conn: u64,
    /// fork name -> owning principal (v0 operations).
    owners: BTreeMap<String, String>,
    /// transaction -> the jobs it fences. Memory only: the transaction's own journal re-fences.
    policy_fences: BTreeMap<String, BTreeSet<String>>,
    /// Bulk revokes that have started and not yet revoked every token they selected. An issue that
    /// matches one is refused: its token would be missed by the selection.
    ending: BTreeMap<u64, Ending>,
    next_ending: u64,
}

/// What a bulk revoke selects its tokens by.
#[derive(Debug, Clone)]
enum Ending {
    Job(String),
    JobOf { principal: String, job: String },
    Incarnation(String),
}

impl Ending {
    fn selects(&self, principal: &str, job: &str, incarnation: &str) -> bool {
        match self {
            Ending::Job(j) => j == job,
            Ending::JobOf {
                principal: p,
                job: j,
            } => p == principal && j == job,
            Ending::Incarnation(i) => i == incarnation,
        }
    }
}

/// The points at which a test hook may pause the authority. Debug builds only.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pause {
    /// A request passed `verify` and has not yet been recorded on its connection.
    AfterVerify,
    /// A bulk revoke selected its tokens and has revoked none of them yet.
    AfterSelect,
}

#[cfg(debug_assertions)]
type PauseHook = Arc<dyn Fn(Pause) + Send + Sync>;

/// The daemon's token authority. One per service generation: its key dies with
/// it, so a restart refuses every earlier token.
pub struct Authority {
    journal: Arc<Journal>,
    clock: Arc<dyn Clock>,
    key: [u8; 32],
    svc_gen: String,
    daemon_uid: u32,
    inner: Mutex<Inner>,
    /// Held shared for the whole of an issue, and exclusively while a bulk revoke selects its tokens,
    /// so no issue is half done at the moment of selection.
    issuing: RwLock<()>,
    #[cfg(debug_assertions)]
    pause_hook: Mutex<Option<PauseHook>>,
    #[cfg(debug_assertions)]
    defeat_issue_exclusion: std::sync::atomic::AtomicBool,
}

impl fmt::Debug for Authority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The key is never printed.
        f.debug_struct("Authority")
            .field("svc_gen", &self.svc_gen)
            .finish_non_exhaustive()
    }
}

impl Authority {
    /// A new authority for this service generation. It refuses every request
    /// until `mark_recovered` is called.
    pub fn new(
        journal: Arc<Journal>,
        clock: Arc<dyn Clock>,
        daemon_uid: u32,
    ) -> io::Result<Arc<Authority>> {
        let mut key = [0u8; 32];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut key)?;
        Ok(Arc::new(Authority {
            journal,
            clock,
            key,
            svc_gen: fresh_uuid()?,
            daemon_uid,
            inner: Mutex::new(Inner::default()),
            issuing: RwLock::new(()),
            #[cfg(debug_assertions)]
            pause_hook: Mutex::new(None),
            #[cfg(debug_assertions)]
            defeat_issue_exclusion: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    /// Test hook: `hook` runs at each [`Pause`] point and may block there.
    #[cfg(debug_assertions)]
    pub fn set_pause_hook(&self, hook: Option<PauseHook>) {
        *self.pause_hook.lock().unwrap_or_else(|p| p.into_inner()) = hook;
    }

    /// Defeat: a bulk revoke stops excluding a concurrent issue.
    #[cfg(debug_assertions)]
    pub fn set_defeat_issue_exclusion(&self, on: bool) {
        self.defeat_issue_exclusion
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(debug_assertions)]
    fn pause(&self, at: Pause) {
        let hook = self
            .pause_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(h) = hook {
            h(at);
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn job_fenced(&self, job: &str) -> bool {
        self.lock()
            .policy_fences
            .values()
            .any(|jobs| jobs.contains(job))
    }

    /// Fence jobs for a policy-tightening transaction. Idempotent.
    pub fn fence_jobs(&self, txn: &str, jobs: &[String]) {
        self.lock()
            .policy_fences
            .entry(txn.to_owned())
            .or_default()
            .extend(jobs.iter().cloned());
    }

    pub fn release_job_fence(&self, txn: &str) {
        self.lock().policy_fences.remove(txn);
    }

    /// The tokens of a job that are still usable: not revoked, not through an ancestor, not expired.
    /// `(token id, grant, expires_ms)`.
    pub fn usable_tokens_of_job(&self, job: &str) -> Vec<(String, Grant, u64)> {
        let now = self.clock.now_ms();
        let g = self.lock();
        g.tokens
            .iter()
            .filter(|(_, t)| t.claims.job == job)
            .filter(|(id, t)| {
                !self.journal.is_revoked(id)
                    && !t
                        .claims
                        .ancestors
                        .iter()
                        .any(|a| self.journal.is_revoked(a))
                    && now < t.claims.exp_ms
            })
            .map(|(id, t)| (id.clone(), t.claims.grant.clone(), t.claims.exp_ms))
            .collect()
    }

    /// Restart recovery is complete. Until now every token is refused.
    pub fn mark_recovered(&self) {
        self.lock().ready = true;
    }

    /// Enroll a peer for a principal. A host account other than the daemon's
    /// is refused: the daemon never changes uid or chowns for a caller.
    pub fn enroll(&self, e: Enrollment) -> Result<(), Refusal> {
        if e.host_uid != self.daemon_uid {
            return Err(refuse("host_uid", HOST_ACCOUNT_UNAUTHORIZED));
        }
        if e.boot_id != self.journal.boot_id() || e.cgroup.is_empty() || e.principal.is_empty() {
            return Err(refuse("enrollment", NOT_ENROLLED));
        }
        if let Some(id) = &e.incarnation {
            // A sandbox caller is enrolled only as a live incarnation whose
            // durable identity is exactly what the enrollment says.
            let view = self
                .journal
                .incarnation(id)
                .ok_or_else(|| refuse("incarnation", "unknown-incarnation"))?;
            let same = view.identity.as_ref().is_some_and(|i| {
                i.boot_id == e.boot_id
                    && i.pid == e.pid
                    && i.start_time == e.start_time
                    && i.cgroup == e.cgroup
            });
            if !same || is_retired(view.lifecycle) {
                return Err(refuse("incarnation", NOT_ENROLLED));
            }
        }
        let mut g = self.lock();
        // One peer process is one principal.
        if g.enrollments.values().any(|o| {
            o.principal != e.principal
                && o.pid == e.pid
                && o.start_time == e.start_time
                && o.cgroup == e.cgroup
        }) {
            return Err(refuse("enrollment", NOT_ENROLLED));
        }
        g.enrollments.insert(e.principal.clone(), e);
        Ok(())
    }

    pub fn unenroll(&self, principal: &str) {
        self.lock().enrollments.remove(principal);
    }

    /// Whether `principal`'s enrollment now is exactly the process `peer`.
    pub fn is_enrolled_as(&self, principal: &str, peer: &Peer) -> bool {
        self.lock()
            .enrollments
            .get(principal)
            .is_some_and(|e| e.matches(peer))
    }

    /// Whether `principal` holds an enrollment now.
    pub fn is_enrolled(&self, principal: &str) -> bool {
        self.lock().enrollments.contains_key(principal)
    }

    /// Whether this authority trusts anything now: recovery is complete and the journal is not
    /// degraded, the readiness a token is checked under. A degraded journal may have lost a
    /// revocation.
    pub fn is_ready(&self) -> bool {
        self.check_ready().is_ok()
    }

    /// Whether the authority the token `token_id` carried has been withdrawn: it or one of its
    /// ancestors is revoked, or it was bound to an incarnation that has since retired. Its ordinary
    /// expiry is not a withdrawal. A token this generation does not know answers true.
    pub fn is_withdrawn(&self, token_id: &str) -> bool {
        let Some((ancestors, incarnation)) = self
            .lock()
            .tokens
            .get(token_id)
            .map(|t| (t.claims.ancestors.clone(), t.claims.incarnation.clone()))
        else {
            return true;
        };
        if self.journal.is_revoked(token_id) || ancestors.iter().any(|a| self.journal.is_revoked(a))
        {
            return true;
        }
        !incarnation.is_empty()
            && IncarnationId::parse(&incarnation)
                .ok()
                .and_then(|id| self.journal.incarnation(&id))
                .is_none_or(|v| is_retired(v.lifecycle))
    }

    /// Whether a policy-tightening transaction fences the job of the token `token_id` now.
    pub fn is_job_of_token_fenced(&self, token_id: &str) -> bool {
        let job = self
            .lock()
            .tokens
            .get(token_id)
            .map(|t| t.claims.job.clone());
        job.is_some_and(|j| self.job_fenced(&j))
    }

    /// Whether any token, live or revoked, was ever issued for `job` by this service generation.
    pub fn job_has_tokens(&self, job: &str) -> bool {
        self.lock().tokens.values().any(|t| t.claims.job == job)
    }

    // ---- issuing -------------------------------------------------------------

    /// The operator issues a root token to an enrolled principal. `job_deadline_ms`
    /// is the end of the job, in the clock's epoch milliseconds.
    pub fn issue_root(
        &self,
        principal: &str,
        job: &str,
        grant: Grant,
        ttl_ms: Option<u64>,
        job_deadline_ms: Option<u64>,
    ) -> Result<Issued, Refusal> {
        self.check_ready()?;
        self.issue(principal, job, grant, ttl_ms, job_deadline_ms, &[], None)
    }

    /// Issue a child of a live token to another enrolled principal. The child's grant is within its
    /// parent's, it expires no later than its parent, and it is charged against every ancestor's
    /// budget. This is a library call: no wire verb reaches it (`delegate_token` is deleted), and the
    /// tests are its only caller today.
    pub fn issue_child(
        &self,
        parent_token_id: &str,
        principal: &str,
        grant: Grant,
        ttl_ms: Option<u64>,
    ) -> Result<Issued, Refusal> {
        self.check_ready()?;
        let parent = self
            .lock()
            .tokens
            .get(parent_token_id)
            .map(|t| t.claims.clone())
            .ok_or_else(|| refuse("token_id", TOKEN_INVALID))?;
        if self.journal.is_revoked(&parent.tid)
            || parent.ancestors.iter().any(|a| self.journal.is_revoked(a))
        {
            return Err(refuse("token", GRANT_REVOKED));
        }
        if self.clock.now_ms() >= parent.exp_ms {
            return Err(refuse("token", GRANT_EXPIRED));
        }
        let mut ancestors = parent.ancestors.clone();
        ancestors.push(parent.tid.clone());
        self.issue(
            principal,
            &parent.job,
            grant,
            ttl_ms,
            Some(parent.exp_ms),
            &ancestors,
            Some(&parent.grant),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn issue(
        &self,
        principal: &str,
        job: &str,
        grant: Grant,
        ttl_ms: Option<u64>,
        cap_ms: Option<u64>,
        ancestors: &[String],
        parent_grant: Option<&Grant>,
    ) -> Result<Issued, Refusal> {
        if !valid_label(job) || !valid_label(principal) {
            return Err(refuse("job", TOKEN_INVALID));
        }
        if self.job_fenced(job) {
            return Err(refuse("job", POLICY_FENCED));
        }
        // Shared for the rest of the issue: a bulk revoke waits for this issue to be recorded before
        // it selects, and an issue that starts after the revoke began is refused below.
        let _issuing = self.issuing.read().unwrap_or_else(|p| p.into_inner());
        let now = self.clock.now_ms();
        // The default lifetime is clamped to the cap. An explicit one is not.
        let ttl = match ttl_ms {
            None => match cap_ms {
                Some(c) => DEFAULT_TTL_MS.min(c.saturating_sub(now)),
                None => DEFAULT_TTL_MS,
            },
            Some(t) => t,
        };
        if ttl == 0 || ttl > MAX_TTL_MS {
            return Err(refuse("ttl", TTL_INVALID));
        }
        let exp = now.saturating_add(ttl);
        if cap_ms.is_some_and(|c| exp > c) {
            return Err(refuse("ttl", TTL_INVALID));
        }
        if let Some(p) = parent_grant {
            if !grant.within(p) {
                return Err(refuse("grant", GRANT_WIDER_THAN_PARENT));
            }
        }
        if grant.tiers.contains("trusted") {
            return Err(refuse("tier", UNSUPPORTED_TIER));
        }
        let incarnation = {
            let g = self.lock();
            let e = g
                .enrollments
                .get(principal)
                .ok_or_else(|| refuse("principal", NOT_ENROLLED))?;
            e.incarnation
                .as_ref()
                .map(|i| i.as_str().to_owned())
                .unwrap_or_default()
        };
        if self
            .lock()
            .ending
            .values()
            .any(|e| e.selects(principal, job, &incarnation))
        {
            return Err(refuse("token", GRANT_REVOKED));
        }
        let tid = fresh_uuid().map_err(|_| refuse("token", TOKEN_INVALID))?;
        let claims = Claims {
            v: 1,
            tid: tid.clone(),
            aud_service: SERVICE.into(),
            aud_principal: principal.to_owned(),
            svc_gen: self.svc_gen.clone(),
            incarnation,
            job: job.to_owned(),
            ancestors: ancestors.to_vec(),
            grant,
            iat_ms: now,
            exp_ms: exp,
        };
        // Before anything is recorded: a token the gate would refuse unread is never issued.
        let body = self.body_that_fits(&claims)?;
        // The issue is durable before the token leaves this function.
        self.journal
            .record_delegation(
                &tid,
                ancestors.last().map(String::as_str),
                principal,
                job,
                exp,
            )
            .map_err(|_| refuse("journal", PERSISTENCE_FAILED))?;
        let token = self.sign(&body);
        self.lock()
            .tokens
            .insert(tid.clone(), TokenRec { claims, spent: 0 });
        Ok(Issued {
            token,
            token_id: tid,
            expires_ms: exp,
        })
    }

    /// Whether a controller token carrying `grant` would fit under [`MAX_TOKEN_BYTES`], refused as
    /// `issue` refuses it. `enroll-controller` asks before it changes an enrollment. The token ID and
    /// the times stand in with values of the same length.
    pub(crate) fn controller_token_fits(
        &self,
        principal: &str,
        grant: &Grant,
    ) -> Result<(), Refusal> {
        let now = self.clock.now_ms();
        let claims = Claims {
            v: 1,
            tid: fresh_uuid().map_err(|_| refuse("token", TOKEN_INVALID))?,
            aud_service: SERVICE.into(),
            aud_principal: principal.to_owned(),
            svc_gen: self.svc_gen.clone(),
            incarnation: String::new(),
            job: principal.to_owned(),
            ancestors: vec![],
            grant: grant.clone(),
            iat_ms: now,
            exp_ms: now.saturating_add(DEFAULT_TTL_MS),
        };
        self.body_that_fits(&claims).map(drop)
    }

    /// The serialized claims, or `token-too-large` when the token that would carry them is longer
    /// than [`MAX_TOKEN_BYTES`].
    fn body_that_fits(&self, claims: &Claims) -> Result<Vec<u8>, Refusal> {
        let body = serde_json::to_vec(claims).map_err(|_| refuse("token", TOKEN_INVALID))?;
        // `fgt1.<generation>.<hex claims>.<hex MAC>`, as `sign` writes it.
        let len = TOKEN_PREFIX.len() + 1 + self.svc_gen.len() + 1 + 2 * body.len() + 1 + MAC_HEX;
        if len > MAX_TOKEN_BYTES {
            return Err(Refusal {
                detail: Some(Box::new(format!(
                    "token would be {len} bytes, over the {MAX_TOKEN_BYTES} byte cap; name \
                     scaled services' replicas with replica_families"
                ))),
                ..refuse("grant", TOKEN_TOO_LARGE)
            });
        }
        Ok(body)
    }

    fn sign(&self, body: &[u8]) -> Token {
        let mac = token_mac(&self.key, &mac_input(&self.svc_gen, body))
            .finalize()
            .into_bytes();
        Token(format!(
            "{TOKEN_PREFIX}.{}.{}.{}",
            self.svc_gen,
            hex::encode(body),
            hex::encode(mac)
        ))
    }

    // ---- revoking --------------------------------------------------------------

    /// Revoke a token and, through its ancestry, every token derived from it.
    /// Open connections that presented the token or a descendant are closed,
    /// whether or not the record could be written. `Ok` means the record is
    /// durable. `persistence-failed` means it is not: the journal holds it in
    /// memory, and a repeat answers the same until it is written.
    pub fn revoke(&self, token_id: &str, reason: &str) -> Result<(), Refusal> {
        let recorded = self.journal.revoke_token(token_id, reason);
        self.close_connections_of(token_id);
        recorded.map_err(|_| refuse("journal", PERSISTENCE_FAILED))
    }

    /// Revoke every one of `ids`. A record the disk refuses never stops the
    /// loop: every token is attempted, then the failure is returned.
    fn revoke_each(&self, ids: &[String], reason: &str) -> Result<usize, Refusal> {
        let mut outcome = Ok(ids.len());
        for id in ids {
            if let Err(refused) = self.revoke(id, reason) {
                outcome = Err(refused);
            }
        }
        outcome
    }

    /// Revoke every token `ending` selects. The selection is announced first, so an issue that
    /// starts later is refused, and an issue under way finishes before the tokens are listed. A
    /// token is therefore revoked here or never issued.
    fn end_selected(&self, ending: Ending, reason: &str) -> Result<usize, Refusal> {
        #[cfg(debug_assertions)]
        let defeated = self
            .defeat_issue_exclusion
            .load(std::sync::atomic::Ordering::SeqCst);
        #[cfg(not(debug_assertions))]
        let defeated = false;
        let key = {
            let mut g = self.lock();
            g.next_ending += 1;
            let key = g.next_ending;
            if !defeated {
                g.ending.insert(key, ending.clone());
            }
            key
        };
        let ids: Vec<String> = {
            let _wait =
                (!defeated).then(|| self.issuing.write().unwrap_or_else(|p| p.into_inner()));
            self.lock()
                .tokens
                .iter()
                .filter(|(_, t)| {
                    ending.selects(
                        &t.claims.aud_principal,
                        &t.claims.job,
                        &t.claims.incarnation,
                    )
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        // Removed on every exit, a panic included: a leaked selector would refuse issues for good.
        struct Announced<'a>(&'a Authority, u64);
        impl Drop for Announced<'_> {
            fn drop(&mut self) {
                self.0.lock().ending.remove(&self.1);
            }
        }
        let _announced = Announced(self, key);
        #[cfg(debug_assertions)]
        self.pause(Pause::AfterSelect);
        self.revoke_each(&ids, reason)
    }

    /// The job ended or was cancelled: revoke every token of the job.
    pub fn end_job(&self, job: &str, reason: &str) -> Result<usize, Refusal> {
        self.end_selected(Ending::Job(job.to_owned()), reason)
    }

    /// The job ended or was cancelled: revoke every token of the job that was issued to `principal`.
    /// A token another principal holds for the same name is left alone.
    pub fn end_job_of(&self, principal: &str, job: &str, reason: &str) -> Result<usize, Refusal> {
        self.end_selected(
            Ending::JobOf {
                principal: principal.to_owned(),
                job: job.to_owned(),
            },
            reason,
        )
    }

    /// The incarnation is retired: revoke every token bound to it.
    pub fn retire_incarnation(&self, inc: &IncarnationId, reason: &str) -> Result<usize, Refusal> {
        self.end_selected(Ending::Incarnation(inc.as_str().to_owned()), reason)
    }

    fn close_connections_of(&self, token_id: &str) {
        let mut g = self.lock();
        for rec in g.conns.values_mut() {
            if rec.seen.contains(token_id) {
                if let Some(s) = &rec.stream {
                    let _ = s.shutdown(std::net::Shutdown::Both);
                }
            }
        }
    }

    // ---- connections -----------------------------------------------------------

    /// Accept a connection: pin the peer and register the stream so that a
    /// revocation can close it. The pinned peer is only the creator of the
    /// connection, so every request on it needs its own sender proof
    /// (`Conn::admit_sender`). Bytes the peer wrote before SO_PASSCRED was on
    /// carry no sender and are refused: turn it on for the listener
    /// (`enable_passcred`) so that an accepted stream has it from the start.
    pub fn connect_stream(self: &Arc<Self>, stream: &UnixStream) -> io::Result<Conn> {
        enable_passcred(stream)?;
        let peer = StreamPeer::of(stream)?;
        Ok(self.register(Box::new(peer), stream.try_clone().ok(), true))
    }

    /// Accept a connection with a given proof of the peer. The caller vouches
    /// that `peer` names the sender of every request `Conn::admit` checks.
    pub fn connect(self: &Arc<Self>, peer: Box<dyn PeerProof>, stream: Option<UnixStream>) -> Conn {
        self.register(peer, stream, false)
    }

    fn register(
        self: &Arc<Self>,
        peer: Box<dyn PeerProof>,
        stream: Option<UnixStream>,
        creator_only: bool,
    ) -> Conn {
        let mut g = self.lock();
        g.next_conn += 1;
        let id = g.next_conn;
        g.conns.insert(
            id,
            ConnRec {
                stream,
                seen: BTreeSet::new(),
            },
        );
        Conn {
            auth: Arc::clone(self),
            id,
            peer,
            creator_only,
            refusals: 0,
            #[cfg(debug_assertions)]
            defeat: Defeat::None,
        }
    }

    fn check_ready(&self) -> Result<(), Refusal> {
        if !self.lock().ready {
            return Err(refuse("token", RECOVERY_INCOMPLETE));
        }
        if self.journal.degraded().is_some() {
            // A revocation could not be recorded now, so no token is trusted.
            return Err(refuse("journal", PERSISTENCE_FAILED));
        }
        Ok(())
    }

    // ---- verifying -------------------------------------------------------------

    /// Check a token against the peer and the current policy. Every check runs
    /// on every request: nothing is cached from an earlier one. Returns the
    /// claims and the host uid the kernel reported for the verified peer.
    fn verify(&self, wire: &str, peer: &dyn PeerProof) -> Result<(Claims, u32), Refusal> {
        self.check_ready()?;
        if wire.len() > MAX_TOKEN_BYTES {
            return Err(refuse("token", TOKEN_INVALID));
        }
        let parts: Vec<&str> = wire.split('.').collect();
        if parts.len() != 4 || parts[0] != TOKEN_PREFIX {
            return Err(refuse("token", TOKEN_INVALID));
        }
        // The generation label is unauthenticated, and only ever refuses: a
        // token from another service generation is for another audience.
        if parts[1] != self.svc_gen {
            return Err(refuse("token", TOKEN_AUDIENCE_MISMATCH));
        }
        let body = hex::decode(parts[2]).map_err(|_| refuse("token", TOKEN_INVALID))?;
        let mac = hex::decode(parts[3]).map_err(|_| refuse("token", TOKEN_INVALID))?;
        // Constant time, from the hmac crate.
        if token_mac(&self.key, &mac_input(&self.svc_gen, &body))
            .verify_slice(&mac)
            .is_err()
        {
            return Err(refuse("token", TOKEN_INVALID));
        }
        let claims: Claims =
            serde_json::from_slice(&body).map_err(|_| refuse("token", TOKEN_INVALID))?;
        if claims.v != 1
            || claims.aud_service != SERVICE
            || claims.svc_gen != self.svc_gen
            || claims.exp_ms <= claims.iat_ms
            || claims.exp_ms - claims.iat_ms > MAX_TTL_MS
        {
            return Err(refuse("token", TOKEN_INVALID));
        }
        // Binding: the peer must be the enrolled principal in the enrolled
        // incarnation and cgroup, on this boot.
        let seen = match peer.now() {
            Ok(Some(p)) => p,
            _ => return Err(refuse("peer", PEER_UNVERIFIABLE)),
        };
        {
            let g = self.lock();
            // A principal with no enrollment now (never enrolled, or unenrolled) is named as such. The MAC
            // above already proved the token is this generation's own.
            if !g.enrollments.contains_key(&claims.aud_principal) {
                return Err(refuse("token", NOT_ENROLLED));
            }
            let enrolled = g.enrollments.values().find(|e| e.matches(&seen));
            let ok = enrolled.is_some_and(|e| {
                e.principal == claims.aud_principal
                    && e.incarnation.as_ref().map_or("", |i| i.as_str()) == claims.incarnation
                    && e.boot_id == self.journal.boot_id()
            });
            if !ok {
                return Err(refuse("token", TOKEN_AUDIENCE_MISMATCH));
            }
        }
        // Revocation is read from the journal, for the token and its ancestry.
        if self.journal.is_revoked(&claims.tid)
            || claims.ancestors.iter().any(|a| self.journal.is_revoked(a))
        {
            return Err(refuse("token", GRANT_REVOKED));
        }
        // A job a policy-tightening transaction fences admits nothing: every mediated operation under
        // the retiring policy version is refused until the transaction commits.
        if self.job_fenced(&claims.job) {
            return Err(refuse("job", POLICY_FENCED));
        }
        // A retired incarnation ends its tokens, whether or not anyone said so.
        if !claims.incarnation.is_empty() {
            let retired = IncarnationId::parse(&claims.incarnation)
                .ok()
                .and_then(|id| self.journal.incarnation(&id))
                .is_none_or(|v| is_retired(v.lifecycle));
            if retired {
                let _ = self
                    .journal
                    .revoke_token(&claims.tid, "incarnation retired");
                return Err(refuse("token", GRANT_REVOKED));
            }
        }
        if self.clock.now_ms() >= claims.exp_ms {
            return Err(refuse("token", GRANT_EXPIRED));
        }
        // Only a token this generation issued is known.
        let g = self.lock();
        match g.tokens.get(&claims.tid) {
            Some(t) if t.claims == claims => {}
            _ => return Err(refuse("token", TOKEN_INVALID)),
        }
        for a in &claims.ancestors {
            if !g.tokens.contains_key(a) {
                return Err(refuse("token", TOKEN_INVALID));
            }
        }
        Ok((claims, seen.uid))
    }

    /// Charge one mutation to the token and every ancestor, or to none.
    fn charge(&self, claims: &Claims) -> Result<(), Refusal> {
        let mut g = self.lock();
        let chain: Vec<&String> = claims
            .ancestors
            .iter()
            .chain(std::iter::once(&claims.tid))
            .collect();
        for id in &chain {
            let t = g
                .tokens
                .get(*id)
                .ok_or_else(|| refuse("token", TOKEN_INVALID))?;
            if let Some(limit) = t.claims.grant.mutation_budget {
                if t.spent >= limit {
                    return Err(refuse("budget", BUDGET_EXHAUSTED));
                }
            }
        }
        for id in chain {
            if let Some(t) = g.tokens.get_mut(id) {
                t.spent += 1;
            }
        }
        Ok(())
    }

    /// Check one already-admitted read again, mid-flight. An open stream is
    /// one admitted request that keeps answering, so every check the gate
    /// makes per request line is made again for it: the signature, the claims,
    /// the sender pinned through its pidfd, the enrollment, revocation of the
    /// token and of every ancestor, the live state of the incarnation, expiry,
    /// and the operation and scope against the grant. Nothing is cached, and a
    /// stream whose authority has gone ends instead of carrying one more byte.
    ///
    /// It charges no budget: a read is not a mutation, and the open was
    /// already admitted.
    pub fn recheck_read(
        &self,
        token: &str,
        peer: &dyn PeerProof,
        request: &Value,
    ) -> Result<String, Refusal> {
        let (claims, _) = self.verify(token, peer)?;
        let v = view_of(request)?;
        if !verb_row(&v.op).is_some_and(|r| r.kind == VerbKind::Read) {
            return Err(refuse("op", OPERATION_NOT_GRANTED));
        }
        if !claims.grant.ops.contains(&v.op) {
            return Err(refuse("op", OPERATION_NOT_GRANTED));
        }
        check_scope(self, &claims, &v)?;
        Ok(claims.aud_principal)
    }

    /// Record that a connection presented `claims`, then read revocation again. The record comes
    /// first: a revoke that lands later closes this connection, and one that landed earlier is seen
    /// by the read, which closes it here and refuses the request.
    fn note_seen(&self, conn: u64, claims: &Claims, recheck: bool) -> Result<(), Refusal> {
        {
            let mut g = self.lock();
            if let Some(rec) = g.conns.get_mut(&conn) {
                rec.seen.insert(claims.tid.clone());
                rec.seen.extend(claims.ancestors.iter().cloned());
            }
        }
        if recheck
            && (self.journal.is_revoked(&claims.tid)
                || claims.ancestors.iter().any(|a| self.journal.is_revoked(a)))
        {
            self.close_connection(conn);
            return Err(refuse("token", GRANT_REVOKED));
        }
        Ok(())
    }

    fn close_connection(&self, conn: u64) {
        if let Some(s) = self.lock().conns.get(&conn).and_then(|r| r.stream.as_ref()) {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn mac_input(svc_gen: &str, body: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(body.len() + svc_gen.len() + 8);
    m.extend_from_slice(TOKEN_PREFIX.as_bytes());
    m.push(0);
    m.extend_from_slice(svc_gen.as_bytes());
    m.push(0);
    m.extend_from_slice(body);
    m
}

fn is_retired(l: Lifecycle) -> bool {
    matches!(
        l,
        Lifecycle::Exited | Lifecycle::Removed | Lifecycle::Failed
    )
}

fn valid_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '/'))
}

// ---- requests ---------------------------------------------------------------

/// Whether a verb changes state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerbKind {
    Read,
    Mutation,
}

/// What the gate charges to the token's budget when it admits a verb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charge {
    None,
    MutationBudget,
}

/// One row of the one verb table: a verb the gate knows, whether it reads or mutates, and what it
/// charges. A mutation is charged to the budget at admission and a read is free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerbRow {
    pub name: &'static str,
    pub kind: VerbKind,
    pub charge: Charge,
}

const fn read(name: &'static str) -> VerbRow {
    VerbRow {
        name,
        kind: VerbKind::Read,
        charge: Charge::None,
    }
}

const fn mutation(name: &'static str) -> VerbRow {
    VerbRow {
        name,
        kind: VerbKind::Mutation,
        charge: Charge::MutationBudget,
    }
}

/// The one verb table. Every verb the gate admits has exactly one row, and every verb the version 1
/// server serves is in it (`every_served_verb_has_exactly_one_row`). A verb absent from it is
/// refused as `operation-not-granted`, so a name nobody serves is not a grantable verb.
///
/// `fork`, `diff` and `du` have one caller: the version 0 seam (`service::v0::serve_gated`, built
/// only with the `redesign-pending` feature). The version 1 server serves none of them.
pub const VERBS: &[VerbRow] = &[
    mutation("fork"),
    mutation("exec"),
    mutation("create"),
    mutation("prepare"),
    mutation("activate"),
    mutation("replace"),
    mutation("stop"),
    mutation("remove"),
    // The controller and replica family (`reservations`, 06-scheduler.md "Capacity, idle, and
    // drain"). A grant that names neither `replica_state` nor `release_replica` cannot move or
    // release a replica it reserved.
    mutation("acquire_controller"),
    mutation("renew_controller"),
    mutation("reserve_replica"),
    mutation("replica_state"),
    mutation("release_replica"),
    // The nesting frames (`nest_wire`, `fastenv-wire-nesting-frames`).
    mutation("nest_prepare"),
    mutation("nest_activate"),
    mutation("nest_cancel"),
    mutation("nest_stop"),
    mutation("nest_narrow"),
    // The native agent volume frames (`agent_volume_wire`): create, put and remove change state.
    mutation("agent_volume_create"),
    mutation("agent_volume_put"),
    mutation("agent_volume_remove"),
    read("capabilities"),
    read("status"),
    read("events"),
    read("logs"),
    read("operation"),
    read("nest_inventory"),
    read("nest_ready"),
    // The native agent host frames (`agent_wire`, `ctl-native-agent-host-wire`).
    read("agent_endpoint"),
    read("agent_output"),
    read("agent_inventory"),
    read("agent_volume_list"),
    read("agent_volume_read"),
    // CCSD's lifecycle watcher frames (`attest_wire.rs`). They launch, exec and release nothing.
    read("attest"),
    read("attest_snapshot"),
    read("present_receipt"),
    // Version 0 reads (`service::v0::serve_gated`).
    read("diff"),
    read("du"),
];

/// The row of `name`, or `None` when the gate does not know the verb.
pub fn verb_row(name: &str) -> Option<&'static VerbRow> {
    VERBS.iter().find(|r| r.name == name)
}

/// Version 0 operations that name a fork and carry no scope. Their one caller is the version 0 seam
/// (`service::v0::serve_gated`, built only with the `redesign-pending` feature). They go with it.
const FORK_OPS: &[&str] = &["fork", "exec", "diff", "du"];

/// Operations whose scope is not a request field at all: they name an
/// incarnation, and which service an incarnation belongs to is the journal's
/// record. A caller that also sends a `scope` must send the matching one.
const INCARNATION_SCOPED: &[&str] = &["logs"];

/// Operations that need no scope: they name nothing a caller could hold.
/// `operation` names a request ID inside a durable client session, and the
/// journal only ever returns a request of the presenting principal
/// (`Journal::operation`), so a scope would add nothing to check.
const SCOPELESS: &[&str] = &[
    "capabilities",
    "operation",
    "agent_endpoint",
    "agent_volume_create",
    "agent_volume_put",
    "agent_volume_remove",
    "agent_volume_list",
    "agent_volume_read",
    // CCSD's lifecycle watcher frames (`attest_wire.rs`). The watcher reads every credentialed
    // incarnation of the one domain this daemon's receipt issuer is enrolled for, across
    // principals: chapter 7's "scoped attestation/snapshot interface" is scoped to that domain and
    // to these three ops.
    "attest",
    "attest_snapshot",
    "present_receipt",
];

/// Keys that would run a host command or name a host path or URL.
const HOST_HOOK_KEYS: &[&str] = &[
    "post_exit",
    "pre_start",
    "pre_start_host",
    "hook",
    "hooks",
    "host_command",
    "host_cmd",
    "host_url",
    "healthcheck_url",
    "exporter_url",
    "endpoint_url",
];
const HOST_PATH_KEYS: &[&str] = &["host_path", "host_dir", "hostpath", "source", "src", "bind"];
/// Keys that choose a host account.
const HOST_ACCOUNT_KEYS: &[&str] = &[
    "uid",
    "gid",
    "user",
    "host_uid",
    "host_gid",
    "host_user",
    "run_as",
    "chown",
];
/// Attributes derived from enrollment. A caller never supplies them.
const RESERVED_ATTRIBUTE_KEYS: &[&str] = &[
    "principal_id",
    "principal",
    "tenant",
    "tenant_id",
    "project",
    "project_id",
    "org",
    "organization",
    "owner",
];
/// Maps whose keys are caller-chosen attribute names.
const ATTRIBUTE_MAPS: &[&str] = &["attributes", "labels", "annotations", "env"];

fn scan(v: &Value, depth: usize) -> Result<(), Refusal> {
    if depth > 16 {
        return Err(refuse("request", TOKEN_INVALID));
    }
    match v {
        Value::Object(m) => {
            for (k, child) in m {
                // The trace object of version 0 names a tenant for telemetry.
                if k == "trace" {
                    continue;
                }
                let lk = k.to_ascii_lowercase();
                if HOST_HOOK_KEYS.contains(&lk.as_str()) {
                    return Err(refuse(k, HOST_HOOK_REFUSED));
                }
                if HOST_PATH_KEYS.contains(&lk.as_str()) {
                    return Err(refuse(k, HOST_PATH_REFUSED));
                }
                if HOST_ACCOUNT_KEYS.contains(&lk.as_str()) {
                    return Err(refuse(k, HOST_ACCOUNT_UNAUTHORIZED));
                }
                scan(child, depth + 1)?;
            }
            Ok(())
        }
        Value::Array(a) => a.iter().try_for_each(|c| scan(c, depth + 1)),
        _ => Ok(()),
    }
}

fn scan_reserved(top: &serde_json::Map<String, Value>) -> Result<(), Refusal> {
    let reserved = |m: &serde_json::Map<String, Value>| -> Result<(), Refusal> {
        for k in m.keys() {
            let lk = k.to_ascii_lowercase();
            if RESERVED_ATTRIBUTE_KEYS.contains(&lk.as_str()) {
                return Err(refuse(k, RESERVED_ATTRIBUTE));
            }
        }
        Ok(())
    };
    reserved(top)?;
    for name in ATTRIBUTE_MAPS {
        if let Some(Value::Object(m)) = top.get(*name) {
            reserved(m)?;
        }
    }
    Ok(())
}

fn str_list(v: Option<&Value>, field: &str) -> Result<Vec<String>, Refusal> {
    match v {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| refuse(field, TOKEN_INVALID))
            })
            .collect(),
        Some(_) => Err(refuse(field, TOKEN_INVALID)),
    }
}

/// Mount registrations name an operator-registered ID. A host path is refused.
fn mount_ids(v: Option<&Value>) -> Result<Vec<String>, Refusal> {
    let Some(v) = v else { return Ok(vec![]) };
    let arr = v
        .as_array()
        .ok_or_else(|| refuse("mounts", TOKEN_INVALID))?;
    let mut out = vec![];
    for m in arr {
        match m {
            Value::String(s) => out.push(s.clone()),
            Value::Object(o) => {
                for k in o.keys() {
                    if !matches!(k.as_str(), "id" | "target" | "read_only") {
                        return Err(refuse("mounts", HOST_PATH_REFUSED));
                    }
                }
                let id = o
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| refuse("mounts", HOST_PATH_REFUSED))?;
                out.push(id.to_owned());
            }
            _ => return Err(refuse("mounts", TOKEN_INVALID)),
        }
    }
    Ok(out)
}

/// A request line a caller sent, after its token is removed.
struct View {
    op: String,
    /// A version 1 line (`body.op` or `query`). Its `exec` is the lifecycle
    /// mutation on an exact incarnation inside a scope, never the version 0
    /// fork `exec`, so the fork ownership rule does not apply to it.
    v1: bool,
    scope: Option<(String, String)>,
    /// The incarnation a `logs` request names. Its scope is the journal's
    /// record, never this field's neighbour `scope`.
    incarnation: Option<String>,
    fork: Option<String>,
    images: Vec<String>,
    endpoints: Vec<String>,
    /// The declared ingress a spec asks to expose. Scoped by the same grant
    /// field as egress: which of the operator's declared endpoints a caller
    /// may use is the grant's, not the request's (`fastenv-network-relay`).
    ingress: Vec<String>,
    mounts: Vec<String>,
    /// The services a version 1 mount writes a volume for (`before_service`). The grant holds them
    /// as it holds the request's own service.
    hand_overs: Vec<String>,
    tier: Option<String>,
    profile: Option<String>,
    resources: BTreeMap<String, u64>,
}

fn scope_of(top: &serde_json::Map<String, Value>) -> Result<Option<(String, String)>, Refusal> {
    match top.get("scope") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(s)) => {
            let get = |k: &str| {
                s.get(k)
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| refuse("scope", TOKEN_INVALID))
            };
            Ok(Some((get("deployment_id")?, get("service_id")?)))
        }
        Some(_) => Err(refuse("scope", TOKEN_INVALID)),
    }
}

/// The verb a request line names. Read once, here, by the gate and by the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verb {
    op: String,
    query: Option<String>,
}

impl Verb {
    /// The verb's name in the one verb table ([`VERBS`]). A query is named by the read it asks for:
    /// `snapshot` is the `status` read of the contract.
    pub fn op(&self) -> &str {
        &self.op
    }

    /// The raw query name when the line is a read query, `None` when it is an operation (a
    /// version 1 `body.op` or a version 0 top-level `op`).
    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }
}

/// The one function that names the verb of a request line. `wire_server::Server::answer_admitted`
/// and the gate both call it, so they cannot read two different verbs from one line (FENV-N-1: a
/// token that granted only `capabilities` ran `attest` when the gate read `body.op` and the server
/// read `query`).
///
/// A line names exactly one of: a top-level `op` (version 0), `body.op` (a version 1 envelope), or
/// `query` (a version 1 read). A line that names more than one is refused on field `request`, and a
/// line that names none is refused on field `op`.
pub fn verb_of(line: &Value) -> Result<Verb, Refusal> {
    let top = line
        .as_object()
        .ok_or_else(|| refuse("request", TOKEN_INVALID))?;
    let (has_op, has_body, query) = (
        top.contains_key("op"),
        top.contains_key("body"),
        top.get("query"),
    );
    if usize::from(has_op) + usize::from(has_body) + usize::from(query.is_some()) > 1 {
        return Err(refuse("request", TOKEN_INVALID));
    }
    if has_op {
        let op = top.get("op").and_then(Value::as_str);
        return Ok(Verb {
            op: op.ok_or_else(|| refuse("op", TOKEN_INVALID))?.to_owned(),
            query: None,
        });
    }
    if let Some(b) = top.get("body") {
        let op = b.get("op").and_then(Value::as_str);
        return Ok(Verb {
            op: op.ok_or_else(|| refuse("op", TOKEN_INVALID))?.to_owned(),
            query: None,
        });
    }
    let q = query
        .and_then(Value::as_str)
        .ok_or_else(|| refuse("op", TOKEN_INVALID))?;
    // A query is a read.
    let op = match q {
        "snapshot" => "status",
        "operation"
        | "events"
        | "logs"
        | "nest_inventory"
        | "nest_ready"
        | "agent_endpoint"
        | "agent_output"
        | "agent_inventory"
        | "attest"
        | "attest_snapshot"
        | "present_receipt"
        | "agent_volume_create"
        | "agent_volume_put"
        | "agent_volume_remove"
        | "agent_volume_list"
        | "agent_volume_read" => q,
        _ => return Err(refuse("op", TOKEN_INVALID)),
    };
    Ok(Verb {
        op: op.to_owned(),
        query: Some(q.to_owned()),
    })
}

/// The grant view of a version 1 line: an `Envelope` whose operation is in
/// `body.op`, or a read query (`query`). Its tier, profile, image, egress,
/// volumes and per-request ceilings live inside `body.spec`, so they are read
/// from there and checked exactly as a version 0 request's own fields are.
/// Nothing here is authority: the token is.
fn v1_view(top: &serde_json::Map<String, Value>, verb: Verb) -> Result<View, Refusal> {
    let body = top.get("body").and_then(Value::as_object);
    let op = verb.op;
    scan_reserved(top)?;
    let spec = body
        .and_then(|b| b.get("spec"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    scan_reserved(&spec)?;
    let mut images = vec![];
    if let Some(d) = spec
        .get("image")
        .and_then(Value::as_object)
        .and_then(|i| i.get("digest"))
        .and_then(Value::as_str)
    {
        images.push(d.to_owned());
    }
    // `pull` names the image directly, not through a spec.
    if let Some(d) = body
        .and_then(|b| b.get("image"))
        .and_then(Value::as_object)
        .and_then(|i| i.get("digest"))
        .and_then(Value::as_str)
    {
        images.push(d.to_owned());
    }
    let endpoints = str_list(
        spec.get("network")
            .and_then(Value::as_object)
            .and_then(|n| n.get("egress")),
        "network.egress",
    )?;
    let ingress = str_list(
        spec.get("network")
            .and_then(Value::as_object)
            .and_then(|n| n.get("ingress")),
        "network.ingress",
    )?;
    // A version 1 volume mount names an operator-registered volume by `name`.
    let mut mounts = vec![];
    let mut hand_overs = vec![];
    for m in spec
        .get("volumes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let name = m
            .as_object()
            .and_then(|o| o.get("name"))
            .and_then(Value::as_str)
            .ok_or_else(|| refuse("volumes", HOST_PATH_REFUSED))?;
        mounts.push(name.to_owned());
        match m.get("before_service") {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => hand_overs.push(s.clone()),
            Some(_) => return Err(refuse("volumes", TOKEN_INVALID)),
        }
    }
    let mut resources = BTreeMap::new();
    for src in [spec.get("limits"), body.and_then(|b| b.get("limits"))] {
        let Some(Value::Object(l)) = src else {
            continue;
        };
        for (k, val) in l {
            match val {
                Value::Null => {}
                Value::Number(n) => {
                    let n = n
                        .as_u64()
                        .or_else(|| n.as_f64().map(|f| (f.max(0.0) * 1000.0).ceil() as u64))
                        .ok_or_else(|| refuse(k, TOKEN_INVALID))?;
                    resources.insert(k.clone(), n);
                }
                _ => return Err(refuse(k, TOKEN_INVALID)),
            }
        }
    }
    Ok(View {
        op,
        v1: true,
        scope: scope_of(top)?,
        incarnation: top
            .get("incarnation")
            .and_then(Value::as_str)
            .map(str::to_owned),
        fork: None,
        images,
        endpoints,
        ingress,
        mounts,
        hand_overs,
        tier: spec.get("tier").and_then(Value::as_str).map(str::to_owned),
        profile: spec
            .get("profile")
            .and_then(Value::as_str)
            .map(str::to_owned),
        resources,
    })
}

/// Every scope check of one request line. A request that names a scope must
/// name one the grant holds. A request whose scope is the journal's
/// ([`INCARNATION_SCOPED`]) must name an incarnation of the presenting
/// principal, and the scope that incarnation belongs to must be in the grant.
fn check_scope(auth: &Authority, claims: &Claims, v: &View) -> Result<(), Refusal> {
    let grant = &claims.grant;
    if let Some((d, s)) = &v.scope {
        if !grant.deployments.contains(d) || !grant.admits_service(s) {
            return Err(refuse("scope", SCOPE_DENIED));
        }
    }
    if v.hand_overs.iter().any(|s| !grant.admits_service(s)) {
        return Err(refuse("volumes", SCOPE_DENIED));
    }
    // An operation of [`INCARNATION_SCOPED`] may name its incarnation instead
    // of its scope, because which service an incarnation belongs to is the
    // journal's record and not the caller's to assert.
    let resolved = match (
        INCARNATION_SCOPED.contains(&v.op.as_str()),
        v.incarnation.as_deref(),
    ) {
        (true, Some(id)) => {
            let inc = IncarnationId::parse(id).map_err(|_| refuse("incarnation", TOKEN_INVALID))?;
            // Unknown is denied, not "not found": a caller learns nothing
            // about an incarnation of another principal from its refusal.
            let view = auth
                .journal
                .incarnation(&inc)
                .ok_or_else(|| refuse("incarnation", SCOPE_DENIED))?;
            if view.principal != claims.aud_principal {
                return Err(refuse("incarnation", SCOPE_DENIED));
            }
            let (d, s) = (
                view.scope.deployment_id.to_string(),
                view.scope.service_id.to_string(),
            );
            if !grant.deployments.contains(&d) || !grant.admits_service(&s) {
                return Err(refuse("scope", SCOPE_DENIED));
            }
            Some((d, s))
        }
        _ => None,
    };
    // A request that names both must name the same thing twice.
    if let (Some((rd, rs)), Some((d, s))) = (&v.scope, &resolved) {
        if rd != d || rs != s {
            return Err(refuse("scope", SCOPE_DENIED));
        }
    }
    if v.scope.is_none()
        && resolved.is_none()
        && !(FORK_OPS.contains(&v.op.as_str()) && !v.v1)
        && !SCOPELESS.contains(&v.op.as_str())
    {
        return Err(refuse("scope", SCOPE_REQUIRED));
    }
    Ok(())
}

/// A copy of a `nest_prepare` line with each `approval.request.binds[].source` replaced by a
/// placeholder, or `None` when the line's verb (named by [`verb_of`]) is not a `nest_prepare`.
fn nest_prepare_scrubbed(v: &Value, is_nest_prepare: bool) -> Option<Value> {
    if !is_nest_prepare {
        return None;
    }
    let mut copy = v.clone();
    if let Some(Value::Array(binds)) = copy.pointer_mut("/body/approval/request/binds") {
        for b in binds {
            if let Value::Object(m) = b {
                if matches!(m.get("source"), Some(Value::String(_))) {
                    m.remove("source");
                }
            }
        }
    }
    Some(copy)
}

fn view_of(v: &Value) -> Result<View, Refusal> {
    let top = v
        .as_object()
        .ok_or_else(|| refuse("request", TOKEN_INVALID))?;
    // A `nest_prepare` approval names each bind's `source`: a path in the parent scope's own view,
    // checked against the parent's pinned grants by the runtime and again by the parent's spawner. The
    // key is the one host-path word the scan refuses everywhere else, so it is set aside here and
    // nowhere else. A `source` outside `approval.request.binds`, or on any other operation, is refused.
    let verb = verb_of(v);
    match nest_prepare_scrubbed(v, verb.as_ref().is_ok_and(|vb| vb.op() == "nest_prepare")) {
        Some(scrubbed) => scan(&scrubbed, 0)?,
        None => scan(v, 0)?,
    }
    let verb = verb?;
    // A version 1 line carries its operation in `body.op` or in `query`, never
    // at the top level. The version 0 requests below are unchanged.
    if !top.contains_key("op") {
        return v1_view(top, verb);
    }
    let op = verb.op;
    scan_reserved(top)?;
    let scope = scope_of(top)?;
    let mut images = vec![];
    if let Some(cli) = top.get("cli").and_then(Value::as_str) {
        images.push(cli.to_owned());
    }
    match top.get("image") {
        Some(Value::String(s)) => images.push(s.clone()),
        Some(Value::Object(o)) => {
            if let Some(d) = o.get("digest").and_then(Value::as_str) {
                images.push(d.to_owned());
            }
        }
        _ => {}
    }
    let net = top.get("network").and_then(Value::as_object);
    let endpoints = str_list(net.and_then(|n| n.get("egress")), "network.egress")?;
    let ingress = str_list(net.and_then(|n| n.get("ingress")), "network.ingress")?;
    let mut resources = BTreeMap::new();
    let mut take = |m: &serde_json::Map<String, Value>| -> Result<(), Refusal> {
        for (k, val) in m {
            match val {
                Value::Null => {}
                Value::Number(n) => {
                    // A float (cpus) is scaled to millis so it compares as an integer.
                    let n = n
                        .as_u64()
                        .or_else(|| n.as_f64().map(|f| (f.max(0.0) * 1000.0).ceil() as u64))
                        .ok_or_else(|| refuse(k, TOKEN_INVALID))?;
                    resources.insert(k.clone(), n);
                }
                _ => return Err(refuse(k, TOKEN_INVALID)),
            }
        }
        Ok(())
    };
    if let Some(Value::Object(l)) = top.get("limits") {
        take(l)?;
    }
    if let Some(q) = top.get("quota_bytes").filter(|q| !q.is_null()) {
        let mut m = serde_json::Map::new();
        m.insert("quota_bytes".into(), q.clone());
        take(&m)?;
    }
    let fork = match (top.get("fork"), top.get("name")) {
        (Some(Value::String(s)), _) => Some(s.clone()),
        (None, Some(Value::String(s))) if top.get("op").and_then(Value::as_str) == Some("fork") => {
            Some(s.clone())
        }
        _ => None,
    };
    Ok(View {
        op,
        v1: false,
        scope,
        incarnation: top
            .get("incarnation")
            .and_then(Value::as_str)
            .map(str::to_owned),
        fork,
        images,
        endpoints,
        ingress,
        mounts: mount_ids(top.get("mounts"))?
            .into_iter()
            .chain(mount_ids(top.get("volumes"))?)
            .collect(),
        hand_overs: vec![],
        tier: top.get("tier").and_then(Value::as_str).map(str::to_owned),
        profile: top
            .get("profile")
            .and_then(Value::as_str)
            .map(str::to_owned),
        resources,
    })
}

/// The narrowest grant under which the gate admits `line`, or the gate's own refusal of the line's
/// shape. For a host controller that issues itself a token per request (the native conformance
/// provider, `conformance::native`), so a case sees what the backend decides and never a refusal
/// caused only by the harness's own token. A `logs` line names an incarnation, whose scope is the
/// journal's record, so it is covered only by a scope the caller already holds.
pub fn grant_covering(line: &Value) -> Result<Grant, Refusal> {
    let v = view_of(line)?;
    let mut g = Grant::default();
    g.ops.insert(v.op);
    if let Some((d, s)) = v.scope {
        g.deployments.insert(d);
        g.services.insert(s);
    }
    g.services.extend(v.hand_overs);
    g.images.extend(v.images);
    g.endpoints.extend(v.endpoints);
    g.endpoints.extend(v.ingress);
    g.mounts.extend(v.mounts);
    g.tiers.extend(v.tier);
    g.profiles.extend(v.profile);
    g.ceilings.extend(v.resources);
    Ok(g)
}

/// A claim on a fork name, taken only when the operation succeeds.
struct PendingClaim {
    fork: String,
    principal: String,
}

/// What the gate verified about an admitted request: the token's signed
/// claims and the kernel-reported uid of the sender the gate bound them to.
/// Nothing here comes from the request body. A consumer that needs authority
/// for another service (`registry_source::RegistryAuthority`) maps this, never
/// the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedAuthority {
    pub token_id: String,
    pub principal: String,
    /// The immutable incarnation of a sandbox caller. `None` is a host
    /// controller enrolled by an operator-owned record.
    pub incarnation: Option<String>,
    pub job: String,
    /// The service generation the token was issued for.
    pub svc_gen: String,
    /// The uid the kernel reported for the request sender the token is bound
    /// to. It equals the enrolled `host_uid`, because enrollment matched it.
    pub host_uid: u32,
    /// Everything the token's grant names as an image: digests
    /// (`sha256:<hex>`) and operator-catalogued CLI names.
    pub images: BTreeSet<String>,
    /// When the token dies, in the clock's epoch milliseconds.
    pub expires_ms: u64,
}

impl AdmittedAuthority {
    fn of(claims: &Claims, host_uid: u32) -> AdmittedAuthority {
        AdmittedAuthority {
            token_id: claims.tid.clone(),
            principal: claims.aud_principal.clone(),
            incarnation: (!claims.incarnation.is_empty()).then(|| claims.incarnation.clone()),
            job: claims.job.clone(),
            svc_gen: claims.svc_gen.clone(),
            host_uid,
            images: claims.grant.images.clone(),
            expires_ms: claims.exp_ms,
        }
    }

    /// The digests the grant names. A catalogued CLI name is not a digest and
    /// is not returned.
    pub fn granted_digests(&self) -> BTreeSet<String> {
        self.images
            .iter()
            .filter(|i| {
                i.strip_prefix("sha256:").is_some_and(|h| {
                    h.len() == 64
                        && h.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
            })
            .cloned()
            .collect()
    }
}

/// A request the daemon admitted. Run it, then call `commit` if it succeeded.
pub struct Admission {
    /// The request without its token.
    pub request: Value,
    /// Boxed so an admitted request does not make `Admit` large.
    authority: Box<AdmittedAuthority>,
    auth: Arc<Authority>,
    claim: Option<PendingClaim>,
}

impl Admission {
    /// What the gate verified. Not the request's word for any of it.
    pub fn authority(&self) -> &AdmittedAuthority {
        &self.authority
    }

    /// The operation succeeded: a fork it created now belongs to the caller.
    pub fn commit(self) {
        if let Some(c) = self.claim {
            self.auth.lock().owners.insert(c.fork, c.principal);
        }
    }
}

/// What the gate decided for one line.
pub enum Admit {
    /// Send this reply. No operation runs.
    Reply(Value),
    Admitted(Admission),
}

/// A switch that turns one protection off so a test can show it is load-bearing.
/// It exists only when debug assertions are on.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// Substitute the original connection peer for per-request sender verification.
    SubstituteConnectionPeer,
    /// Record a request on its connection without reading revocation again afterwards.
    SkipRevocationRecheck,
}

/// One accepted connection. It carries no authority.
pub struct Conn {
    auth: Arc<Authority>,
    id: u64,
    peer: Box<dyn PeerProof>,
    /// `peer` is the creator of a stream, never the sender of a request on it.
    creator_only: bool,
    refusals: u32,
    #[cfg(debug_assertions)]
    pub defeat: Defeat,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.auth.lock().conns.remove(&self.id);
    }
}

/// The reply line the gate answers a refused request with. `message` is the reason alone, and `refusal` is the
/// whole refusal object, so a client names the field that was refused, such as `image` or `network.egress`,
/// and not only `not-granted`. The refusal is built from the grant's own names and constants: no part of the
/// request line is echoed into it.
pub fn refusal_reply(r: &Refusal) -> Value {
    json!({ "ok": false, "error": { "kind": "refused", "message": r.reason, "refusal": r } })
}

impl Conn {
    /// After three refusals the connection is closed. Other limits apply to
    /// the principal across connections.
    pub fn should_close(&self) -> bool {
        self.refusals >= REFUSALS_BEFORE_CLOSE
    }

    /// Check one request line against the peer given to `Authority::connect`.
    /// A stream connection (`Authority::connect_stream`) refuses it as
    /// `peer-unverifiable`: its creator is not proof of who sent the line.
    pub fn admit(&mut self, line: &str) -> Admit {
        self.admit_sender(line, None)
    }

    /// Check one request line against the process that sent it. The line is
    /// never echoed into a reply.
    pub fn admit_sender(&mut self, line: &str, sender: Option<&dyn PeerProof>) -> Admit {
        match self.admit_inner(line, sender) {
            Ok(a) => a,
            Err(r) => {
                self.refusals += 1;
                tracing::warn!(field = %r.field, reason = %r.reason, "socket grant refused a request");
                Admit::Reply(refusal_reply(&r))
            }
        }
    }

    fn admit_inner(
        &mut self,
        line: &str,
        sender: Option<&dyn PeerProof>,
    ) -> Result<Admit, Refusal> {
        if line.len() > MAX_LINE_BYTES {
            return Err(refuse("request", TOKEN_INVALID));
        }
        let mut req: Value =
            serde_json::from_str(line).map_err(|_| refuse("request", TOKEN_INVALID))?;
        let wire = {
            let obj = req
                .as_object_mut()
                .ok_or_else(|| refuse("request", TOKEN_INVALID))?;
            match obj.remove("token") {
                Some(Value::String(s)) => s,
                Some(_) => return Err(refuse("token", TOKEN_INVALID)),
                None => return Err(refuse("token", TOKEN_MISSING)),
            }
        };

        #[cfg(debug_assertions)]
        let sender = match self.defeat {
            Defeat::SubstituteConnectionPeer => Some(self.peer.as_ref()),
            Defeat::None | Defeat::SkipRevocationRecheck => sender,
        };
        let peer: &dyn PeerProof = match sender {
            Some(p) => p,
            None if self.creator_only => return Err(refuse("peer", PEER_UNVERIFIABLE)),
            None => self.peer.as_ref(),
        };
        let (claims, host_uid) = self.auth.verify(&wire, peer)?;
        #[cfg(debug_assertions)]
        self.auth.pause(Pause::AfterVerify);
        #[cfg(debug_assertions)]
        let recheck = self.defeat != Defeat::SkipRevocationRecheck;
        #[cfg(not(debug_assertions))]
        let recheck = true;
        self.auth.note_seen(self.id, &claims, recheck)?;
        let view = view_of(&req)?;
        self.authorize(claims, host_uid, view, req)
    }

    fn authorize(
        &self,
        claims: Claims,
        host_uid: u32,
        v: View,
        req: Value,
    ) -> Result<Admit, Refusal> {
        let grant = &claims.grant;
        let row = verb_row(&v.op).ok_or_else(|| refuse("op", OPERATION_NOT_GRANTED))?;
        if !grant.ops.contains(&v.op) {
            return Err(refuse("op", OPERATION_NOT_GRANTED));
        }
        // Scope: every operation, read or write, names a scope the grant holds.
        check_scope(&self.auth, &claims, &v)?;
        // A version 0 fork operation: a name is not authority. The caller must
        // own the fork, and a fork nobody here created belongs to nobody.
        let mut claim = None;
        if FORK_OPS.contains(&v.op.as_str()) && !v.v1 {
            let name = v
                .fork
                .clone()
                .ok_or_else(|| refuse("fork", SCOPE_REQUIRED))?;
            let g = self.auth.lock();
            let owner = g.owners.get(&name);
            if v.op == "fork" {
                if owner.is_some() {
                    return Err(refuse("fork", SCOPE_DENIED));
                }
                claim = Some(PendingClaim {
                    fork: name,
                    principal: claims.aud_principal.clone(),
                });
            } else if owner != Some(&claims.aud_principal) {
                return Err(refuse("fork", SCOPE_DENIED));
            }
        }
        for img in &v.images {
            if !grant.images.contains(img) {
                return Err(refuse("image", NOT_GRANTED));
            }
        }
        for e in &v.endpoints {
            if !grant.endpoints.contains(e) {
                return Err(refuse("network.egress", NOT_GRANTED));
            }
        }
        // A declared ingress is an endpoint too: exposing the job on host
        // loopback needs the grant to name it, exactly as reaching out does.
        for e in &v.ingress {
            if !grant.endpoints.contains(e) {
                return Err(refuse("network.ingress", NOT_GRANTED));
            }
        }
        for m in &v.mounts {
            if !grant.mounts.contains(m) {
                return Err(refuse("mounts", NOT_GRANTED));
            }
        }
        if let Some(t) = &v.tier {
            if t == "trusted" {
                return Err(refuse("tier", UNSUPPORTED_TIER));
            }
            if !grant.tiers.contains(t) {
                return Err(refuse("tier", NOT_GRANTED));
            }
        }
        if let Some(p) = &v.profile {
            if !grant.profiles.contains(p) {
                return Err(refuse("profile", NOT_GRANTED));
            }
        }
        for (k, n) in &v.resources {
            match grant.ceilings.get(k) {
                Some(c) if n <= c => {}
                _ => return Err(refuse(k, NOT_GRANTED)),
            }
        }
        if row.charge == Charge::MutationBudget {
            // Admission reserves atomically. The charge is not refunded when
            // the operation later fails: the conservative direction.
            self.auth.charge(&claims)?;
        }
        Ok(Admit::Admitted(Admission {
            request: req,
            authority: Box::new(AdmittedAuthority::of(&claims, host_uid)),
            auth: Arc::clone(&self.auth),
            claim,
        }))
    }
}

/// Ask the kernel to attach the sender's SCM_CREDENTIALS to every message.
/// On a listener, every accepted stream inherits it, and bytes a client
/// writes before the accept carry credentials too.
pub fn enable_passcred(stream: &impl AsRawFd) -> io::Result<()> {
    let on: libc::c_int = 1;
    // SAFETY: `on` is a valid c_int for the call; SO_PASSCRED reads one.
    let rc = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            &on as *const _ as *const libc::c_void,
            std::mem::size_of_val(&on) as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A reader for UnixStream that enforces bounded line framing and extracts
/// per-request sender credentials via SO_PASSCRED.
pub struct FramedStreamReader {
    stream: UnixStream,
    buf: Vec<u8>,
    current_cred: Option<libc::ucred>,
    max_line_bytes: usize,
}

impl FramedStreamReader {
    /// Create a new framed stream reader and enable SO_PASSCRED on the stream.
    pub fn new(stream: UnixStream) -> io::Result<Self> {
        enable_passcred(&stream)?;
        Ok(FramedStreamReader {
            stream,
            buf: Vec::new(),
            current_cred: None,
            max_line_bytes: MAX_LINE_BYTES,
        })
    }

    /// Read the next non-empty request line and its sender credentials.
    /// Returns `Ok(None)` on clean EOF.
    pub fn next_request(&mut self) -> io::Result<Option<(String, libc::ucred)>> {
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                if pos > self.max_line_bytes {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "line exceeded maximum allowed length",
                    ));
                }
                let line_bytes = &self.buf[..pos];
                let line_bytes = if line_bytes.ends_with(b"\r") {
                    &line_bytes[..line_bytes.len() - 1]
                } else {
                    line_bytes
                };
                let line_str = std::str::from_utf8(line_bytes)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
                    .to_owned();

                let cred = self.current_cred.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "missing credentials")
                })?;

                self.buf.drain(..=pos);
                if self.buf.is_empty() {
                    self.current_cred = None;
                }

                if line_str.trim().is_empty() {
                    continue;
                }
                return Ok(Some((line_str, cred)));
            }

            if self.buf.len() > self.max_line_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "request line exceeded maximum length without newline",
                ));
            }

            let mut chunk = [0u8; 8192];
            let mut iov = libc::iovec {
                iov_base: chunk.as_mut_ptr() as *mut libc::c_void,
                iov_len: chunk.len(),
            };
            // `u64` elements align the buffer for `cmsghdr`. It holds the
            // credentials and a few descriptors; more sets MSG_CTRUNC.
            let mut cmsg_buf = [0u64; 16];
            let mut msg = libc::msghdr {
                msg_name: std::ptr::null_mut(),
                msg_namelen: 0,
                msg_iov: &mut iov,
                msg_iovlen: 1,
                msg_control: cmsg_buf.as_mut_ptr() as *mut libc::c_void,
                msg_controllen: std::mem::size_of_val(&cmsg_buf) as _,
                msg_flags: 0,
            };

            // SAFETY: `msg` points at `iov`, `chunk` and `cmsg_buf`, which
            // outlive the call, with their true lengths.
            let n =
                unsafe { libc::recvmsg(self.stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                if !self.buf.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unterminated request line before EOF",
                    ));
                }
                return Ok(None);
            }

            // SAFETY: the kernel filled `msg` and its control buffer above.
            let (new_cred, passed_fds) = unsafe { ancillary(&msg) };
            // Descriptors sent to the gate would stay open in the daemon.
            // They are closed, and the connection with them.
            if passed_fds || msg.msg_flags & libc::MSG_CTRUNC != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "a request carried ancillary data other than its credentials",
                ));
            }
            let cred = new_cred.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "kernel did not supply sender credentials",
                )
            })?;

            if let Some(existing) = self.current_cred {
                if existing.pid != cred.pid || existing.uid != cred.uid {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "request sender changed before line was terminated",
                    ));
                }
            } else {
                self.current_cred = Some(cred);
            }

            // The chunk may finish a line within the bound and start the
            // next one, so the bound is checked per line at the top of the
            // loop. The buffer never holds more than the bound plus a chunk.
            self.buf.extend_from_slice(&chunk[..n as usize]);
        }
    }
}

/// The credentials in a received message, and whether it carried descriptors.
/// Every descriptor it carried is closed.
///
/// # Safety
///
/// `msg` must be a message `recvmsg` has just filled.
unsafe fn ancillary(msg: &libc::msghdr) -> (Option<libc::ucred>, bool) {
    let (mut cred, mut fds) = (None, false);
    let mut cmsg = libc::CMSG_FIRSTHDR(msg);
    while !cmsg.is_null() {
        let data = libc::CMSG_DATA(cmsg);
        match ((*cmsg).cmsg_level, (*cmsg).cmsg_type) {
            (libc::SOL_SOCKET, libc::SCM_CREDENTIALS) => {
                cred = Some(std::ptr::read_unaligned(data as *const libc::ucred));
            }
            (libc::SOL_SOCKET, libc::SCM_RIGHTS) => {
                fds = true;
                let len = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                for k in 0..len / std::mem::size_of::<libc::c_int>() {
                    let fd = std::ptr::read_unaligned((data as *const libc::c_int).add(k));
                    libc::close(fd);
                }
            }
            _ => {}
        }
        cmsg = libc::CMSG_NXTHDR(msg, cmsg);
    }
    (cred, fds)
}

#[cfg(test)]
mod image_identity_gate_tests {
    use super::*;
    use serde_json::json;

    /// A spec's image identity passes the gate, and the keys that choose a host account stay refused, there too.
    #[test]
    fn an_image_identity_passes_and_a_host_account_key_is_still_refused() {
        let ids = crate::backend::ImageIds { uid: 999, gid: 999 };
        let spec = json!({"body": {"op": "create", "spec": {"image_user": ids}}});
        assert!(scan(&spec, 0).is_ok(), "{spec}");
        for key in ["user", "uid", "gid"] {
            let bad = json!({"body": {"spec": {"image_user": {key: 999}}}});
            assert_eq!(scan(&bad, 0).unwrap_err().reason, HOST_ACCOUNT_UNAUTHORIZED);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{
        Envelope, Generation, ImageRef, Mutation, NetworkSpec, RequestId, Scope, ServiceSpec,
        SessionId,
    };
    use crate::journal::{Begin, Options};
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    const P: &str = "deploy";
    const OTHER: &str = "child";
    const BOOT: &str = "boot-1";

    struct Clk(AtomicU64);
    impl Clock for Clk {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    #[derive(Clone)]
    struct Fake(Peer);
    impl PeerProof for Fake {
        fn now(&self) -> io::Result<Option<Peer>> {
            Ok(Some(self.0.clone()))
        }
    }

    struct World {
        dir: tempfile::TempDir,
        j: Arc<Journal>,
        a: Arc<Authority>,
    }

    fn peer(principal: &str) -> Peer {
        let pid = if principal == P { 100 } else { 200 };
        Peer {
            // SAFETY: getuid has no preconditions.
            uid: unsafe { libc::getuid() },
            pid,
            start_time: u64::from(pid),
            cgroup: "/host".into(),
        }
    }

    fn uuid(n: u64) -> String {
        format!("00000000-0000-4000-8000-{n:012x}")
    }

    /// A real journal and authority with two enrolled host controllers.
    fn world() -> World {
        let base = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("fe-sg-lib-")
            .tempdir_in(base)
            .unwrap();
        let clk = Arc::new(Clk(AtomicU64::new(1_000_000)));
        let mut opts = Options::new(BOOT, "/fastenv");
        opts.clock = clk.clone();
        opts.reserve_bytes = 4096;
        let (j, _) = Journal::open(dir.path(), opts).unwrap();
        let j = Arc::new(j);
        // SAFETY: getuid has no preconditions.
        let a = Authority::new(j.clone(), clk, unsafe { libc::getuid() }).unwrap();
        for p in [P, OTHER] {
            a.enroll(Enrollment::controller(p, &peer(p), BOOT)).unwrap();
        }
        a.mark_recovered();
        World { dir, j, a }
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn grant(services: &[&str], families: &[&str]) -> Grant {
        Grant {
            ops: set(&["status", "logs", "create"]),
            deployments: set(&["d"]),
            services: set(services),
            replica_families: set(families),
            mounts: set(&["vol"]),
            ..Grant::default()
        }
    }

    /// The gate's answer to `line` presented with `token` by `P`: `admitted`, or the reason.
    fn answer(w: &World, token: &Token, mut line: Value) -> String {
        line["token"] = json!(token.expose());
        let mut conn = w.a.connect(Box::new(Fake(peer(P))), None);
        match conn.admit(&line.to_string()) {
            Admit::Admitted(_) => "admitted".into(),
            Admit::Reply(v) => v["error"]["message"].as_str().unwrap().to_owned(),
        }
    }

    fn snapshot(service: &str) -> Value {
        json!({"query": "snapshot", "scope": {"deployment_id": "d", "service_id": service}})
    }

    /// A create in the admitted scope `worker-r1` that hands the volume to `service`.
    fn hand_over(service: &str) -> Value {
        json!({
            "scope": {"deployment_id": "d", "service_id": "worker-r1"},
            "body": {"op": "create", "spec": {"volumes": [{"name": "vol", "before_service": service}]}},
        })
    }

    /// A prepared incarnation of `service`, owned by `P`.
    fn incarnation(w: &World, service: &str, n: u64) -> String {
        let session = SessionId::parse(&uuid(1)).unwrap();
        w.j.open_session(P, &session).unwrap();
        let spec = ServiceSpec {
            image: ImageRef {
                repository: "acme/render".into(),
                digest: format!("sha256:{}", "a".repeat(64)),
            },
            command: vec!["/bin/a".into()],
            env: Default::default(),
            network: NetworkSpec::default(),
            limits: Default::default(),
            tier: "grant".into(),
            profile: "native-worker".into(),
            credentials: crate::backend::Credentials {
                mode: "none".into(),
            },
            volumes: vec![],
            files: vec![],
            readiness: None,
            incarnation_env: None,
            image_user: None,
        };
        let envelope = |request: u64, gen: Option<u64>, body: Mutation| Envelope {
            protocol: 1,
            session: session.clone(),
            request: RequestId::parse(&uuid(request)).unwrap(),
            scope: Scope {
                deployment_id: "d".to_owned().try_into().unwrap(),
                service_id: service.to_owned().try_into().unwrap(),
            },
            expected_generation: gen.and_then(Generation::new),
            incarnation: None,
            body,
        };
        let fresh = |b: Begin| match b {
            Begin::Fresh(t) => t,
            other => panic!("expected a fresh operation, got {other:?}"),
        };
        let create = Mutation::Create { spec: spec.clone() };
        let t = fresh(w.j.begin(P, &envelope(10 * n, None, create)).unwrap());
        w.j.allocate_generation(&t, &spec).unwrap();
        w.j.complete(&t, crate::journal::Outcome::Succeeded(json!({})), None)
            .unwrap();
        let t = fresh(
            w.j.begin(P, &envelope(10 * n + 1, Some(1), Mutation::Prepare))
                .unwrap(),
        );
        w.j.allocate_incarnation(&t).unwrap().as_str().to_owned()
    }

    #[test]
    fn a_replica_family_admits_every_sequence_and_nothing_else() {
        let w = world();
        let t =
            w.a.issue_root(P, "job", grant(&[], &["worker"]), None, None);
        let t = t.unwrap().token;
        let cases = [
            ("worker-r1", true),
            ("worker-r92", true),
            ("worker-r4000000000", true),
            ("worker", false),
            ("worker-r0", false),
            ("worker-r01", false),
            ("worker-rx", false),
            ("worker-r12345678901", false),
            ("other-r1", false),
        ];
        for (n, (name, held)) in cases.into_iter().enumerate() {
            let want = if held { "admitted" } else { SCOPE_DENIED };
            assert_eq!(answer(&w, &t, snapshot(name)), want, "scope check: {name}");
            assert_eq!(answer(&w, &t, hand_over(name)), want, "hand-over: {name}");
            let id = incarnation(&w, name, n as u64 + 1);
            let logs = json!({"query": "logs", "incarnation": id});
            assert_eq!(answer(&w, &t, logs), want, "incarnation scope: {name}");
        }
    }

    #[test]
    fn a_child_grant_is_within_a_family_only_when_its_names_are() {
        let w = world();
        let family =
            w.a.issue_root(P, "job", grant(&[], &["worker"]), None, None)
                .unwrap();
        let child = |parent: &str, g: Grant| w.a.issue_child(parent, OTHER, g, None);
        child(&family.token_id, grant(&["worker-r7"], &[])).expect("a name of the family");
        child(&family.token_id, grant(&[], &["worker"])).expect("the family");
        let listed =
            w.a.issue_root(P, "job", grant(&["worker-r1"], &[]), None, None)
                .unwrap();
        child(&listed.token_id, grant(&["worker-r1"], &[])).expect("the listed name");
        for (parent, g) in [
            (&listed.token_id, grant(&[], &["worker"])),
            (&family.token_id, grant(&["worker"], &[])),
            (&family.token_id, grant(&["worker-r0"], &[])),
            (&family.token_id, grant(&[], &["other"])),
            // A family of a replica name admits names the parent's family does not.
            (&family.token_id, grant(&[], &["worker-r1"])),
        ] {
            let r = child(parent, g.clone()).expect_err("wider than the parent");
            assert_eq!(r.reason, GRANT_WIDER_THAN_PARENT, "{g:?}");
        }
    }

    /// A grant of `n` exact service names of 30 characters or more.
    fn listed(n: usize) -> Grant {
        let mut g = grant(&[], &[]);
        g.services = (0..n)
            .map(|i| format!("scheduled-worker-service-r{i:05}"))
            .collect();
        assert!(g.services.iter().all(|s| s.len() >= 30));
        g
    }

    /// Whether any file of the journal names `job`.
    fn journal_names(w: &World, job: &str) -> bool {
        std::fs::read_dir(w.dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.is_file())
            .any(|p| String::from_utf8_lossy(&std::fs::read(p).unwrap()).contains(job))
    }

    #[test]
    fn a_grant_whose_token_exceeds_the_cap_is_refused_at_issue() {
        let w = world();
        let r = match w.a.issue_root(P, "job-oversized", listed(400), None, None) {
            Err(r) => r,
            Ok(issued) => panic!(
                "issued a token of {} bytes, and its first request answers {}",
                issued.token.expose().len(),
                answer(
                    &w,
                    &issued.token,
                    snapshot("scheduled-worker-service-r00000")
                ),
            ),
        };
        assert_eq!(
            (r.field.as_str(), r.reason.as_str()),
            ("grant", TOKEN_TOO_LARGE)
        );
        let detail = r.detail.clone().expect("a detail");
        let len: usize = detail
            .strip_prefix("token would be ")
            .and_then(|d| d.split(' ').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no length in {detail:?}"));
        assert!(len > MAX_TOKEN_BYTES, "{detail}");
        assert!(detail.contains("over the 16384 byte cap"), "{detail}");
        assert!(r.to_string().contains(detail.as_str()), "{r}");
        assert!(!journal_names(&w, "job-oversized"), "a delegation record");

        // The boundary: the most names that fit are issued and admitted, one more is refused. The
        // length the refusal names is the length of the token that one name fewer, and one name more
        // of hex, would be.
        let (mut fits, mut over) = (0usize, 400usize);
        while over - fits > 1 {
            let mid = (fits + over) / 2;
            match w.a.issue_root(P, "job-search", listed(mid), None, None) {
                Ok(_) => fits = mid,
                Err(r) => {
                    assert_eq!(r.reason, TOKEN_TOO_LARGE);
                    over = mid;
                }
            }
        }
        let last =
            w.a.issue_root(P, "job-fitting", listed(fits), None, None)
                .unwrap();
        assert!(last.token.expose().len() <= MAX_TOKEN_BYTES);
        assert_eq!(
            answer(&w, &last.token, snapshot("scheduled-worker-service-r00000")),
            "admitted"
        );
        assert!(journal_names(&w, "job-fitting"), "the control");
        let r =
            w.a.issue_root(P, "job-over000", listed(over), None, None)
                .expect_err("one name more");
        // One more name is `"<31 bytes>",` of claims, two token bytes each. The two job labels are
        // the same length.
        let name = listed(1).services.pop_first().unwrap();
        let grown = last.token.expose().len() + 2 * (name.len() + 3);
        assert_eq!("job-over000".len(), "job-fitting".len());
        assert!(
            r.detail
                .as_deref()
                .is_some_and(|d| d.starts_with(&format!("token would be {grown} bytes"))),
            "{r}"
        );
    }

    /// A create whose image the grant does not hold is refused with the refusal object, so the client names the
    /// field: `image`, reason `not-granted`. The message stays the reason alone.
    #[test]
    fn an_image_outside_the_grant_is_refused_with_a_refusal_object_naming_the_image_field() {
        let w = world();
        let held = format!("sha256:{}", "a".repeat(64));
        let mut g = grant(&["api"], &[]);
        g.images = set(&[held.as_str()]);
        let t = w.a.issue_root(P, "job", g, None, None).unwrap().token;
        let create = |digest: &str| {
            json!({
                "token": t.expose(),
                "scope": {"deployment_id": "d", "service_id": "api"},
                "body": {"op": "create", "spec": {"image": {"repository": "acme/api", "digest": digest}}},
            })
        };
        let mut conn = w.a.connect(Box::new(Fake(peer(P))), None);
        let other = format!("sha256:{}", "b".repeat(64));
        let reply = match conn.admit(&create(&other).to_string()) {
            Admit::Reply(v) => v,
            Admit::Admitted(_) => panic!("an image outside the grant was admitted"),
        };
        assert_eq!(reply["ok"], json!(false), "{reply}");
        assert_eq!(reply["error"]["message"], json!(NOT_GRANTED), "{reply}");
        let r: Refusal = serde_json::from_value(reply["error"]["refusal"].clone())
            .unwrap_or_else(|e| panic!("no refusal object in {reply}: {e}"));
        assert_eq!(
            (r.field.as_str(), r.reason.as_str()),
            ("image", NOT_GRANTED)
        );
        assert!(
            !reply.to_string().contains(&other),
            "the refused digest was echoed: {reply}"
        );
        // The control: the image the grant holds is admitted.
        assert!(
            matches!(conn.admit(&create(&held).to_string()), Admit::Admitted(_)),
            "the granted image was refused"
        );
    }

    #[test]
    fn a_family_grant_token_does_not_grow_with_the_hold() {
        let w = world();
        let families = ["indexer", "mailer", "scheduler-worker", "renderer"];
        let t =
            w.a.issue_root(P, "job", grant(&[], &families), None, None)
                .unwrap()
                .token;
        assert!(t.expose().len() < 4096, "{}", t.expose().len());
        // The token names no sequence, so the highest one a long run reaches is admitted by it.
        for f in families {
            assert_eq!(
                answer(&w, &t, snapshot(&format!("{f}-r9999999999"))),
                "admitted"
            );
        }

        // The claims of a grant without families, as the code before the field serialized them.
        const BEFORE: &str = r#"{"v":1,"tid":"00000000-0000-4000-8000-000000000001","aud_service":"fastenv","aud_principal":"deploy","svc_gen":"gen","incarnation":"","job":"deploy","ancestors":[],"grant":{"ops":["status"],"deployments":["d"],"services":["api"],"images":[],"endpoints":[],"mounts":[],"tiers":[],"profiles":[],"ceilings":{},"mutation_budget":null},"iat_ms":1000,"exp_ms":2000}"#;
        let claims = Claims {
            v: 1,
            tid: uuid(1),
            aud_service: SERVICE.into(),
            aud_principal: P.into(),
            svc_gen: "gen".into(),
            incarnation: String::new(),
            job: P.into(),
            ancestors: vec![],
            grant: Grant {
                ops: set(&["status"]),
                deployments: set(&["d"]),
                services: set(&["api"]),
                ..Grant::default()
            },
            iat_ms: 1000,
            exp_ms: 2000,
        };
        let signed = w.a.sign(&w.a.body_that_fits(&claims).unwrap());
        let body = hex::decode(signed.expose().split('.').nth(2).unwrap()).unwrap();
        assert_eq!(String::from_utf8(body).unwrap(), BEFORE);
        let parsed: Claims = serde_json::from_str(BEFORE).unwrap();
        assert_eq!(parsed, claims);
    }
}
