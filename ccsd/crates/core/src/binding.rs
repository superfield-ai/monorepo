//! Session binding to a prepared container incarnation (chapter 7 steps 5 and
//! 6, "Liveness, expiry, and denial"). Feature `ccsd-bind-session-to-container`.
//!
//! Three pieces:
//!
//! * [`Watcher`]: an enrolled, read-only lifecycle watcher. It reads the
//!   prepared incarnation record itself, through a [`LifecycleSource`] whose
//!   peer identity is pinned by the [`Enrollment`], directly before it binds
//!   the session. A caller supplies an *intent* (what it expects), never the
//!   evidence. A caller-forwarded `started` event is not attestation.
//! * [`ActivationReceipt`]: a typed, short-lived, one-use receipt signed by a
//!   CCSD receipt key, naming issuer, key epoch, audience, domain, deployment,
//!   service, generation, incarnation, workload digest, activation nonce,
//!   policy epoch and expiry. [`ReceiptVerifier`] is the checking side.
//! * Liveness: [`Watcher::reconcile`] takes an independent snapshot. Proxy use
//!   needs a reconciliation no older than [`LIVENESS_MAX_AGE_SECS`] and no
//!   event gap since. A stale source or a gap denies local proxy use.
//!
//! Honest scope. The source is a trait. Its real implementation is the fastenv
//! wire client ([`crate::fastenv_source::FastenvSource`]), which reads fastenv's
//! version 1 `attest` and `attest_snapshot` (decided from canon, 6 November
//! 2026). The receipt travels as `ccsd-protocol` message type 66
//! ([`ActivationReceipt::to_wire`]). Evidence is development-host and advisory:
//! an in-process fastenv server with a fixture cgroup host. [`ReceiptVerifier`]
//! keeps consumption in memory only (fastenv's own verifier consumes durably).
//! A definitive exit observation stops proxy authority but does not write a
//! durable denial, because the watcher is not a responder. All of this is
//! recorded in `ccsd/docs/architecture.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};

use crate::keys::{public_key, random_signing_key};
use crate::runtime::code_map::WATCHER_BASE;
use crate::runtime::{
    Authorization, Clock, EnvEntry, EnvRelease, Evidence, Liveness, Presence, Refusal, Renewal,
    Runtime, LIVENESS_MAX_AGE_SECS,
};

/// Longest an activation receipt lives.
pub const RECEIPT_MAX_TTL_SECS: u64 = 30;
/// Reconciliation interval while sessions exist (chapter 7).
pub const RECONCILE_INTERVAL_SECS: u64 = 5;
/// Domain separation for the receipt signature.
pub const RECEIPT_DOMAIN: &[u8] = b"ccsd-activation-receipt-v1\0";

/// What the operator enrolled in fastenv's domain policy for this watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enrollment {
    pub domain: String,
    /// Audience of every receipt: the fastenv service that verifies it.
    pub audience: String,
    pub issuer_id: [u8; 16],
    /// Accepted receipt key epoch. Rotation raises it.
    pub key_epoch: u64,
    /// The one source peer the watcher trusts (pinned local service identity).
    pub pinned_peer: String,
}

/// Lifecycle state of an incarnation as fastenv reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncarnationState {
    Prepared,
    Running,
    Exited,
}

/// The immutable prepared-incarnation record fastenv holds (chapter 7 step 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedRecord {
    pub boot_id: [u8; 16],
    pub pid: u32,
    pub start_time: u64,
    /// Cgroup identity, ending in `inc-<incarnation>` per the seam doc.
    pub cgroup: String,
    pub domain: String,
    pub deployment: String,
    pub service_id: [u8; 16],
    pub generation: u64,
    pub incarnation_id: [u8; 16],
    pub digest: [u8; 32],
    pub nonce: [u8; 16],
    pub state: IncarnationState,
    /// When the source read it, on the source's clock (seconds).
    pub observed_at: u64,
}

/// A point-in-time snapshot of every incarnation the source knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Event sequence the snapshot is current through. Never decreases.
    pub seq: u64,
    pub observed_at: u64,
    pub incarnations: BTreeMap<[u8; 16], IncarnationState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceError {
    Unavailable,
    NotFound,
}

/// The read-only connection to fastenv. It has no launch, secret or exec
/// authority (`attest` in the fastenv operation table).
pub trait LifecycleSource {
    /// Authenticated identity of the peer behind this connection.
    fn peer(&self) -> String;
    fn attest(&self, incarnation: &[u8; 16]) -> Result<PreparedRecord, SourceError>;
    fn snapshot(&self) -> Result<Snapshot, SourceError>;
}

/// What a caller expects of the workload. It is never evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingIntent {
    pub uid: u32,
    pub session_id: [u8; 16],
    pub domain: String,
    pub deployment: String,
    pub service_id: [u8; 16],
    pub generation: u64,
    pub incarnation_id: [u8; 16],
    pub digest: [u8; 32],
    pub nonce: [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindFault {
    /// The source peer is not the enrolled one.
    NotEnrolled,
    /// The source could not be read now.
    SourceUnavailable,
    /// The source does not know the incarnation.
    UnknownIncarnation,
    /// The incarnation is not in the prepared state.
    NotPrepared,
    /// The observation is older than [`LIVENESS_MAX_AGE_SECS`] or from the future.
    StaleObservation,
    /// Domain, deployment, service, generation, incarnation, digest or nonce
    /// differ between intent and the directly read record.
    Mismatch,
    /// The prepared record lacks a boot ID, PID, start time or cgroup identity
    /// ending in this incarnation.
    IncompleteIdentity,
    /// Core refused the bind.
    Runtime(Refusal),
    /// fastenv refused the type 71 environment release the daemon presented
    /// for a `WatcherSessionBindEnv`, with fastenv's reason (for example
    /// `release-env-unsupported`). The session is bound, nothing is held for
    /// the incarnation, and it cannot activate with the variables.
    PresentRefused(String),
    /// The watcher is enrolled per workload account (`accounts: separate`),
    /// and no enrollment serves the peer's kernel UID ([`ByAccount`]).
    NoAccountServer { peer_uid: u32 },
    /// The fastenv server enrolled for the peer's account does not know the
    /// incarnation: it is another account's, or no incarnation at all. An
    /// answer goes only to the account whose server holds the record.
    NotInAccount { peer_uid: u32 },
}

impl BindFault {
    /// The refusal code a `RuntimeRefused` reply carries. Core's own refusal
    /// keeps its code. The watcher's faults take 100 to 109, above every code
    /// [`Refusal::code`] uses.
    pub fn code(&self) -> u16 {
        match self {
            Self::NotEnrolled => WATCHER_BASE,
            Self::SourceUnavailable => WATCHER_BASE + 1,
            Self::UnknownIncarnation => WATCHER_BASE + 2,
            Self::NotPrepared => WATCHER_BASE + 3,
            Self::StaleObservation => WATCHER_BASE + 4,
            Self::Mismatch => WATCHER_BASE + 5,
            Self::IncompleteIdentity => WATCHER_BASE + 6,
            Self::PresentRefused(_) => WATCHER_BASE + 7,
            Self::NoAccountServer { .. } => WATCHER_BASE + 8,
            Self::NotInAccount { .. } => WATCHER_BASE + 9,
            Self::Runtime(r) => r.code(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UseFault {
    /// The session was not bound by this watcher.
    NotBound,
    /// The last reconciliation is older than five seconds, or never happened.
    Stale,
    /// An event gap is open: only a fresh snapshot closes it.
    Gap,
    /// The source reports the incarnation exited or absent.
    Gone,
    Runtime(Refusal),
}

// ---- receipt ----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptBody {
    pub issuer_id: [u8; 16],
    pub key_epoch: u64,
    pub audience: String,
    pub domain: String,
    pub deployment: String,
    pub service_id: [u8; 16],
    pub generation: u64,
    pub incarnation_id: [u8; 16],
    pub digest: [u8; 32],
    pub nonce: [u8; 16],
    pub session_id: [u8; 16],
    pub policy_epoch: u64,
    pub issued_at: u64,
    pub expires_at: u64,
}

fn put(v: &mut Vec<u8>, b: &[u8]) {
    v.extend_from_slice(&(b.len() as u32).to_be_bytes());
    v.extend_from_slice(b);
}

impl ReceiptBody {
    /// Deterministic length-prefixed encoding. Signed after [`RECEIPT_DOMAIN`].
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::new();
        put(&mut v, &self.issuer_id);
        put(&mut v, &self.key_epoch.to_be_bytes());
        put(&mut v, self.audience.as_bytes());
        put(&mut v, self.domain.as_bytes());
        put(&mut v, self.deployment.as_bytes());
        put(&mut v, &self.service_id);
        put(&mut v, &self.generation.to_be_bytes());
        put(&mut v, &self.incarnation_id);
        put(&mut v, &self.digest);
        put(&mut v, &self.nonce);
        put(&mut v, &self.session_id);
        put(&mut v, &self.policy_epoch.to_be_bytes());
        put(&mut v, &self.issued_at.to_be_bytes());
        put(&mut v, &self.expires_at.to_be_bytes());
        v
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationReceipt {
    pub body: ReceiptBody,
    /// ES256, `r || s`, low S.
    pub signature: [u8; 64],
}

impl ActivationReceipt {
    /// The typed wire message (`ccsd-protocol` type 66) that carries this receipt.
    pub fn to_wire(&self) -> ccsd_protocol::ActivationReceipt {
        let b = &self.body;
        ccsd_protocol::ActivationReceipt {
            issuer_id: b.issuer_id,
            key_epoch: b.key_epoch,
            audience: b.audience.clone(),
            domain: b.domain.clone(),
            deployment: b.deployment.clone(),
            service_id: b.service_id,
            generation: b.generation,
            incarnation_id: b.incarnation_id,
            digest: b.digest,
            nonce: b.nonce,
            session_id: b.session_id,
            policy_epoch: b.policy_epoch,
            issued_at: b.issued_at,
            expires_at: b.expires_at,
            signature: self.signature,
        }
    }

    /// The receipt a decoded type 66 message carries. Nothing is verified here.
    pub fn from_wire(w: &ccsd_protocol::ActivationReceipt) -> Self {
        ActivationReceipt {
            body: ReceiptBody {
                issuer_id: w.issuer_id,
                key_epoch: w.key_epoch,
                audience: w.audience.clone(),
                domain: w.domain.clone(),
                deployment: w.deployment.clone(),
                service_id: w.service_id,
                generation: w.generation,
                incarnation_id: w.incarnation_id,
                digest: w.digest,
                nonce: w.nonce,
                session_id: w.session_id,
                policy_epoch: w.policy_epoch,
                issued_at: w.issued_at,
                expires_at: w.expires_at,
            },
            signature: w.signature,
        }
    }

    /// The payload of one `ccsd-protocol` frame (no length prefix) carrying this receipt: the
    /// bytes fastenv's `present_receipt` takes, hex encoded, on its version 1 wire.
    pub fn frame_payload(&self, request_id: [u8; 16]) -> Vec<u8> {
        ccsd_protocol::Frame {
            request_id,
            message: ccsd_protocol::Message::ActivationReceipt(self.to_wire()),
        }
        .encode_payload()
    }
}

/// The CCSD-controlled receipt signing identity.
pub struct ReceiptSigner {
    key: SigningKey,
}

impl ReceiptSigner {
    pub fn generate() -> Result<Self, Refusal> {
        let key = random_signing_key().map_err(|_| Refusal::Unavailable)?;
        Ok(Self { key })
    }

    pub fn public_key(&self) -> [u8; 65] {
        public_key(&self.key)
    }

    /// The signer a receipt key file holds: the P-256 private scalar as 64
    /// hex digits, optionally followed by one newline. Anything else is
    /// `None`. The operator enrolls the matching public key
    /// ([`Self::public_key`]) in fastenv's domain policy.
    pub fn from_key_text(text: &str) -> Option<Self> {
        let t = text.strip_suffix('\n').unwrap_or(text);
        if t.len() != 64 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let raw = zeroize::Zeroizing::new(hex::decode(t).ok()?);
        let key = SigningKey::from_slice(&raw).ok()?;
        Some(Self { key })
    }

    /// The key file text [`Self::from_key_text`] reads.
    pub fn to_key_text(&self) -> zeroize::Zeroizing<String> {
        let raw = zeroize::Zeroizing::new(self.key.to_bytes());
        zeroize::Zeroizing::new(format!("{}\n", hex::encode(raw.as_slice())))
    }

    fn sign(&self, body: ReceiptBody) -> ActivationReceipt {
        let mut input = RECEIPT_DOMAIN.to_vec();
        input.extend_from_slice(&body.encode());
        let sig: Signature = self.key.sign(&input);
        let mut signature = [0u8; 64];
        signature.copy_from_slice(&sig.normalize_s().to_bytes());
        ActivationReceipt { body, signature }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptFault {
    UnknownIssuer,
    BadSignature,
    WrongAudience,
    WrongDomain,
    /// Incarnation, nonce, digest or service differ from the one releasing.
    WrongIncarnation,
    StalePolicyEpoch,
    Expired,
    /// Issued in the future, or lives longer than [`RECEIPT_MAX_TTL_SECS`].
    BadLifetime,
    /// Already consumed.
    Replay,
}

/// What the verifying side (fastenv's barrier release) expects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    pub incarnation_id: [u8; 16],
    pub nonce: [u8; 16],
    pub digest: [u8; 32],
    pub service_id: [u8; 16],
    pub policy_epoch: u64,
}

/// Checks and consumes receipts. Consumption is in memory only here: fastenv's
/// durable consumption is not implemented (see the module doc).
pub struct ReceiptVerifier {
    issuer_id: [u8; 16],
    key_epoch: u64,
    key: VerifyingKey,
    audience: String,
    domain: String,
    consumed: Mutex<BTreeSet<[u8; 16]>>,
}

impl ReceiptVerifier {
    pub fn new(enrollment: &Enrollment, public: &[u8; 65]) -> Option<Self> {
        Some(Self {
            issuer_id: enrollment.issuer_id,
            key_epoch: enrollment.key_epoch,
            key: crate::audit::verifying_key(public)?,
            audience: enrollment.audience.clone(),
            domain: enrollment.domain.clone(),
            consumed: Mutex::new(BTreeSet::new()),
        })
    }

    pub fn verify_and_consume(
        &self,
        r: &ActivationReceipt,
        want: &Expected,
        now: u64,
    ) -> Result<(), ReceiptFault> {
        let b = &r.body;
        if b.issuer_id != self.issuer_id || b.key_epoch != self.key_epoch {
            return Err(ReceiptFault::UnknownIssuer);
        }
        let mut input = RECEIPT_DOMAIN.to_vec();
        input.extend_from_slice(&b.encode());
        let sig = Signature::from_slice(&r.signature).map_err(|_| ReceiptFault::BadSignature)?;
        if self.key.verify(&input, &sig).is_err() {
            return Err(ReceiptFault::BadSignature);
        }
        if b.audience != self.audience {
            return Err(ReceiptFault::WrongAudience);
        }
        if b.domain != self.domain {
            return Err(ReceiptFault::WrongDomain);
        }
        if b.incarnation_id != want.incarnation_id
            || b.nonce != want.nonce
            || b.digest != want.digest
            || b.service_id != want.service_id
        {
            return Err(ReceiptFault::WrongIncarnation);
        }
        if b.policy_epoch != want.policy_epoch {
            return Err(ReceiptFault::StalePolicyEpoch);
        }
        if b.issued_at > now
            || b.expires_at <= b.issued_at
            || b.expires_at - b.issued_at > RECEIPT_MAX_TTL_SECS
        {
            return Err(ReceiptFault::BadLifetime);
        }
        if now >= b.expires_at {
            return Err(ReceiptFault::Expired);
        }
        if !self.consumed.lock().unwrap().insert(b.nonce) {
            return Err(ReceiptFault::Replay);
        }
        Ok(())
    }
}

// ---- one enrollment per workload account -------------------------------------

/// One enrolled watcher per workload account, keyed by the account's kernel
/// UID (`accounts: separate`, melt `docs/design/deploy.md`, "Separate accounts
/// on the fastenv provider"). Each workload account runs a fastenv server of
/// its own, so a bind is answered only through the server enrolled for the
/// peer's own UID: the daemon's peer is the kernel's answer for the
/// connection, never the caller's word. A peer no enrollment serves is refused
/// [`BindFault::NoAccountServer`]. An incarnation the peer's own server does
/// not know is refused [`BindFault::NotInAccount`], so a workload account
/// never binds, and never gets a credential for, another account's
/// incarnation. Both refusals name the peer UID.
pub struct ByAccount<T> {
    by_account: BTreeMap<u32, T>,
}

impl<T> ByAccount<T> {
    pub fn new(by_account: BTreeMap<u32, T>) -> Self {
        Self { by_account }
    }

    /// The enrollment of the account `peer_uid`.
    pub fn get(&self, peer_uid: u32) -> Result<&T, BindFault> {
        self.by_account
            .get(&peer_uid)
            .ok_or(BindFault::NoAccountServer { peer_uid })
    }

    /// Runs `bind` on the enrollment of the account `peer_uid`. An unknown
    /// incarnation on that account's server becomes
    /// [`BindFault::NotInAccount`].
    pub fn bind<R>(
        &self,
        peer_uid: u32,
        bind: impl FnOnce(&T) -> Result<R, BindFault>,
    ) -> Result<R, BindFault> {
        bind(self.get(peer_uid)?).map_err(|f| match f {
            BindFault::UnknownIncarnation => BindFault::NotInAccount { peer_uid },
            other => other,
        })
    }

    /// Every account UID and its enrollment, in UID order.
    pub fn iter(&self) -> impl Iterator<Item = (&u32, &T)> {
        self.by_account.iter()
    }
}

// ---- watcher ----------------------------------------------------------------

struct Bound {
    uid: u32,
    incarnation_id: [u8; 16],
    service_id: [u8; 16],
    digest: [u8; 32],
}

#[derive(Default)]
struct WatchState {
    /// Highest sequence seen on events or a snapshot.
    last_seq: Option<u64>,
    last_reconcile: Option<u64>,
    gap: bool,
    live: BTreeMap<[u8; 16], IncarnationState>,
    bound: BTreeMap<[u8; 16], Bound>,
}

/// Test-only switches that skip a safeguard, to show what it prevents.
#[cfg(test)]
#[derive(Default, Clone, Copy)]
pub(crate) struct Defeat {
    /// Trust the caller's intent as evidence and skip the freshness check.
    pub skip_direct_verification: bool,
    /// Read the bind's `now` before the source answers, the order before
    /// feature `ccsd-watcher-bind-clock-order`.
    pub now_before_attest: bool,
}

pub struct Watcher<S: LifecycleSource> {
    source: S,
    enrollment: Enrollment,
    signer: ReceiptSigner,
    clock: Clock,
    receipt_ttl_secs: u64,
    state: Mutex<WatchState>,
    #[cfg(test)]
    pub(crate) defeat: Defeat,
}

impl<S: LifecycleSource> Watcher<S> {
    pub fn new(
        source: S,
        enrollment: Enrollment,
        signer: ReceiptSigner,
        clock: Clock,
        receipt_ttl_secs: u64,
    ) -> Self {
        Self {
            source,
            enrollment,
            signer,
            clock,
            receipt_ttl_secs: receipt_ttl_secs.clamp(1, RECEIPT_MAX_TTL_SECS),
            state: Mutex::new(WatchState::default()),
            #[cfg(test)]
            defeat: Defeat::default(),
        }
    }

    /// The lifecycle source this watcher reads. Read-only.
    pub fn source(&self) -> &S {
        &self.source
    }

    fn enrolled(&self) -> bool {
        self.source.peer() == self.enrollment.pinned_peer
    }

    /// Reads the prepared record itself, verifies it against the intent, binds
    /// the session in core (which audits) and issues the receipt.
    pub fn bind(
        &self,
        rt: &Runtime,
        intent: &BindingIntent,
    ) -> Result<ActivationReceipt, BindFault> {
        #[cfg(test)]
        let weak = self.defeat.skip_direct_verification;
        #[cfg(not(test))]
        let weak = false;
        if !weak && !self.enrolled() {
            return Err(BindFault::NotEnrolled);
        }
        #[cfg(test)]
        let read_early = self.defeat.now_before_attest;
        #[cfg(not(test))]
        let read_early = false;
        let early = read_early.then(|| (self.clock)());
        let rec = if weak {
            // Unsafe fixture: believe the caller.
            PreparedRecord {
                boot_id: [1; 16],
                pid: 1,
                start_time: 1,
                cgroup: String::new(),
                domain: intent.domain.clone(),
                deployment: intent.deployment.clone(),
                service_id: intent.service_id,
                generation: intent.generation,
                incarnation_id: intent.incarnation_id,
                digest: intent.digest,
                nonce: intent.nonce,
                state: IncarnationState::Prepared,
                observed_at: (self.clock)(),
            }
        } else {
            self.source
                .attest(&intent.incarnation_id)
                .map_err(|e| match e {
                    SourceError::NotFound => BindFault::UnknownIncarnation,
                    SourceError::Unavailable => BindFault::SourceUnavailable,
                })?
        };
        // `now` is read after the source answered, so the observation and the
        // check see one clock in order: a tick while `attest` runs never makes
        // a fresh observation look like it came from the future. An
        // observation stamped later than this read is still refused.
        let now = early.unwrap_or_else(|| (self.clock)());
        if !weak {
            check_record(&rec, intent, &self.enrollment, now)?;
        }
        let ev = Evidence {
            incarnation_id: rec.incarnation_id,
            nonce: rec.nonce,
            service_id: rec.service_id,
            digest: rec.digest,
            observed_at: rec.observed_at,
        };
        rt.bind_session(intent.uid, intent.session_id, ev)
            .map_err(BindFault::Runtime)?;
        let view = rt
            .session_view(intent.uid, intent.session_id)
            .map_err(BindFault::Runtime)?;
        let body = ReceiptBody {
            issuer_id: self.enrollment.issuer_id,
            key_epoch: self.enrollment.key_epoch,
            audience: self.enrollment.audience.clone(),
            domain: rec.domain.clone(),
            deployment: rec.deployment.clone(),
            service_id: rec.service_id,
            generation: rec.generation,
            incarnation_id: rec.incarnation_id,
            digest: rec.digest,
            nonce: rec.nonce,
            session_id: intent.session_id,
            policy_epoch: view.policy_epoch,
            issued_at: now,
            expires_at: now + self.receipt_ttl_secs,
        };
        let mut st = self.state.lock().unwrap();
        st.live.insert(rec.incarnation_id, rec.state);
        st.bound.insert(
            intent.session_id,
            Bound {
                uid: intent.uid,
                incarnation_id: rec.incarnation_id,
                service_id: rec.service_id,
                digest: rec.digest,
            },
        );
        drop(st);
        Ok(self.signer.sign(body))
    }

    /// Binds as [`Self::bind`], then releases each `(variable, secret path)`
    /// in `env` for the bound incarnation: the lower-security environment
    /// opt-in of runtime chapter 7 (owner decision, 6 November 2026). Each
    /// release is checked and audited by core against the session just bound
    /// ([`Runtime::release_static_secret_env`]). The result names the
    /// incarnation and nonce the receipt names, so the runtime sets the
    /// variables only at that incarnation's barrier release.
    ///
    /// Any refused release returns the refusal and no receipt, so the workload
    /// is never activated without a variable policy promised it, and never
    /// with one policy did not allow.
    pub fn bind_with_env(
        &self,
        rt: &Runtime,
        intent: &BindingIntent,
        env: &[(String, String)],
    ) -> Result<(ActivationReceipt, EnvRelease), BindFault> {
        let receipt = self.bind(rt, intent)?;
        let mut entries = Vec::with_capacity(env.len());
        for (name, path) in env {
            if entries.iter().any(|e: &EnvEntry| &e.name == name) {
                return Err(BindFault::Runtime(Refusal::Vault(
                    crate::vault::VaultFault::BadName,
                )));
            }
            let e = rt
                .release_static_secret_env(intent.uid, intent.session_id, name, path)
                .map_err(BindFault::Runtime)?;
            entries.push(e);
        }
        let release = EnvRelease {
            session_id: intent.session_id,
            incarnation_id: receipt.body.incarnation_id,
            nonce: receipt.body.nonce,
            entries,
        };
        Ok((receipt, release))
    }

    /// Binds as [`Self::bind`], then releases a SCRAM-SHA-256 verifier of the
    /// Postgres provider's entry `path` as the one variable `variable` of the
    /// bound incarnation (ADR 0013 step 10, wire type 75). Core checks and
    /// audits the release against the session just bound
    /// ([`Runtime::release_scram_verifier_env`]), under a policy rule that
    /// names the scram-verifier delivery mode. The result names the
    /// incarnation and nonce the receipt names, so the runtime sets the
    /// variable only at that incarnation's barrier release.
    ///
    /// A refused release returns the refusal and no receipt, so nothing is
    /// presented and the workload is never activated.
    pub fn bind_with_verifier(
        &self,
        rt: &Runtime,
        intent: &BindingIntent,
        variable: &str,
        path: &str,
    ) -> Result<(ActivationReceipt, EnvRelease), BindFault> {
        let receipt = self.bind(rt, intent)?;
        let entry = rt
            .release_scram_verifier_env(intent.uid, intent.session_id, variable, path)
            .map_err(BindFault::Runtime)?;
        let release = EnvRelease {
            session_id: intent.session_id,
            incarnation_id: receipt.body.incarnation_id,
            nonce: receipt.body.nonce,
            entries: vec![entry],
        };
        Ok((receipt, release))
    }

    /// Records one event from the stream. Events never bind anything. A
    /// sequence that is not exactly the next one opens a gap that only
    /// [`Self::reconcile`] closes. An exit event stops the incarnation's use.
    pub fn observe_event(&self, seq: u64, incarnation: [u8; 16], state: IncarnationState) {
        let mut st = self.state.lock().unwrap();
        match st.last_seq {
            Some(l) if seq == l + 1 => {}
            _ => st.gap = true,
        }
        st.last_seq = Some(st.last_seq.map_or(seq, |l| l.max(seq)));
        st.live.insert(incarnation, state);
    }

    /// Whether a reconciliation is due (never done, or at least the interval).
    pub fn reconcile_due(&self) -> bool {
        let now = (self.clock)();
        let st = self.state.lock().unwrap();
        st.gap
            || st
                .last_reconcile
                .is_none_or(|t| now.saturating_sub(t) >= RECONCILE_INTERVAL_SECS)
    }

    /// Takes an independent snapshot. A failure, an unenrolled peer, a stale
    /// snapshot or a sequence that went backwards leaves the watcher stale.
    pub fn reconcile(&self) -> Result<(), UseFault> {
        if !self.enrolled() {
            return Err(UseFault::Stale);
        }
        let snap = self.source.snapshot().map_err(|_| UseFault::Stale)?;
        let now = (self.clock)();
        if snap.observed_at > now || now - snap.observed_at > LIVENESS_MAX_AGE_SECS {
            return Err(UseFault::Stale);
        }
        let mut st = self.state.lock().unwrap();
        if st.last_seq.is_some_and(|l| snap.seq < l) {
            return Err(UseFault::Stale);
        }
        st.last_seq = Some(snap.seq);
        st.live = snap.incarnations;
        st.last_reconcile = Some(snap.observed_at);
        st.gap = false;
        Ok(())
    }

    fn check(&self, uid: u32, id: &[u8; 16]) -> Result<(Liveness, Bound), UseFault> {
        let now = (self.clock)();
        let st = self.state.lock().unwrap();
        let b = match st.bound.get(id) {
            Some(b) if b.uid == uid => b,
            _ => return Err(UseFault::NotBound),
        };
        if st.gap {
            return Err(UseFault::Gap);
        }
        let Some(t) = st.last_reconcile else {
            return Err(UseFault::Stale);
        };
        if now < t || now - t > LIVENESS_MAX_AGE_SECS {
            return Err(UseFault::Stale);
        }
        match st.live.get(&b.incarnation_id) {
            Some(IncarnationState::Prepared | IncarnationState::Running) => {}
            _ => return Err(UseFault::Gone),
        }
        Ok((
            Liveness {
                incarnation_id: b.incarnation_id,
                observed_at: t,
            },
            Bound {
                uid: b.uid,
                incarnation_id: b.incarnation_id,
                service_id: b.service_id,
                digest: b.digest,
            },
        ))
    }

    /// Authorizes one local proxy use, only on a fresh reconciliation.
    pub fn authorize_use(
        &self,
        rt: &Runtime,
        uid: u32,
        id: [u8; 16],
    ) -> Result<Authorization, UseFault> {
        let (live, _) = self.check(uid, &id)?;
        rt.authorize_use(uid, id, live).map_err(UseFault::Runtime)
    }

    /// Every session this watcher bound and still tracks, with its principal.
    pub fn bound_sessions(&self) -> Vec<([u8; 16], u32)> {
        let st = self.state.lock().unwrap();
        st.bound.iter().map(|(id, b)| (*id, b.uid)).collect()
    }

    /// Stops tracking a session for good. Neither [`Self::authorize_use`] nor
    /// [`Self::renew`] serves it again (`NotBound`), and nothing rebinds it:
    /// a bind is single use in core. Called when the session's incarnation
    /// ended or core refused its renewal for a reason that never lifts.
    pub fn forget(&self, id: &[u8; 16]) {
        self.state.lock().unwrap().bound.remove(id);
    }

    /// Renews a bound session on the same fresh observation.
    pub fn renew(&self, rt: &Runtime, uid: u32, id: [u8; 16]) -> Result<Renewal, UseFault> {
        let (live, b) = self.check(uid, &id)?;
        let seen = Presence {
            incarnation_id: b.incarnation_id,
            service_id: b.service_id,
            digest: b.digest,
            observed_at: live.observed_at,
        };
        rt.renew_session(uid, id, seen).map_err(UseFault::Runtime)
    }
}

fn check_record(
    rec: &PreparedRecord,
    intent: &BindingIntent,
    enr: &Enrollment,
    now: u64,
) -> Result<(), BindFault> {
    if rec.state != IncarnationState::Prepared {
        return Err(BindFault::NotPrepared);
    }
    if rec.observed_at > now || now - rec.observed_at > LIVENESS_MAX_AGE_SECS {
        return Err(BindFault::StaleObservation);
    }
    if rec.domain != intent.domain
        || rec.domain != enr.domain
        || rec.deployment != intent.deployment
        || rec.service_id != intent.service_id
        || rec.generation != intent.generation
        || rec.incarnation_id != intent.incarnation_id
        || rec.digest != intent.digest
        || rec.nonce != intent.nonce
    {
        return Err(BindFault::Mismatch);
    }
    let suffix = format!("inc-{}", uuid_text(&rec.incarnation_id));
    if rec.boot_id == [0; 16]
        || rec.pid == 0
        || rec.start_time == 0
        || !rec.cgroup.ends_with(&suffix)
    {
        return Err(BindFault::IncompleteIdentity);
    }
    Ok(())
}

/// Hyphenated UUID text (8-4-4-4-12), the form fastenv names incarnations in.
pub(crate) fn uuid_text(b: &[u8; 16]) -> String {
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

#[cfg(test)]
#[path = "binding_tests.rs"]
mod binding_tests;

#[cfg(test)]
#[path = "account_watchers_tests.rs"]
mod account_watchers_tests;
