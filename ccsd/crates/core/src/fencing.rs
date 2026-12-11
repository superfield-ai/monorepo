//! The writer fencing state machine of ADR 0010 (ADR 0025): recovery onto a
//! new host B proceeds `requested -> fenced -> verified -> activated`, and B
//! cannot leave `fenced` without fencing evidence that the old writer A can no
//! longer issue authority.
//!
//! Two kinds of evidence, recorded separately:
//!
//! 1. Item 1, future unseal of A is prevented: A's seal binding revoked through
//!    the seal backend, A's provider identities disabled, A's gateway identity
//!    removed, and the new incarnation recorded. Each part is performed through
//!    the [`Item1Backend`] trait and recorded only after the backend reports it
//!    done and observed. [`LocalItem1`] is the local implementation: the real
//!    seal service over its socket, and file fixtures for the provider and
//!    gateway parts.
//! 2. Item 2, already unsealed authority on A is terminated or expired, by one
//!    of: a termination record signed by a pinned infrastructure key, a
//!    quorum-signed manual attestation when the manifest declares
//!    `fencing: manual`, or every credential and lease lifetime waited out in
//!    full after item 1 completed.
//!
//! Without both, B stays `fenced` and [`Fence::blocked`] says why. There is no
//! timeout. A quorum may instead sign an `unfenced_activation` exception that
//! replaces item 2 only. It names its end condition, is audited as a residual
//! dual-writer window, and is refused in the hardened profile. After
//! activation [`Fence::admit`] rejects anything that carries another
//! incarnation than the new one.
//!
//! State is durable: an append-only, hash-chained, fsynced log (`fence.log`) in
//! the target's directory. Every change is one record. A torn final record was
//! never acknowledged and is ignored. Any other damage is [`FenceError::Corrupt`]
//! and the store must be treated as fenced.
//!
//! Tier: "local two-process", advisory. This is a library with a clock seam.
//! The runtime holds it (`fence_ops.rs`, ADR 0027): a restore with fencing
//! configured writes the log, the daemon serves nothing until `activated`, and
//! wire types 176 to 178 submit evidence.
//! Signatures are Ed25519 through `ring`, including the quorum.
//! [`NOT_PROVEN`] lists what no test here shows.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use sha2::{Digest, Sha256};

use crate::audit::{Action, OUTCOME_ALLOWED, OUTCOME_DENIED_BASE};
use crate::codec::{self, Fields};
use crate::operator_seal::OperatorSeal;
use crate::platform::Profile;
use crate::receipt::PinnedKey;
use crate::seal::{Binding, SealBackend, SealError};

pub const LOG_FILE: &str = "fence.log";
pub const TIER: &str = "local two-process";
/// What no test of this feature shows.
pub const NOT_PROVEN: [&str; 3] = [
    "a real two-host network",
    "a real hardware or host seal",
    "separate machines",
];
const MAX_RECORD: usize = 4096;
const MAX_END_CONDITION: usize = 200;
/// The longest window a signed record may claim to be valid.
pub const MAX_VALIDITY_SECS: u64 = 24 * 3600;
pub const DEFAULT_SKEW_SECS: u64 = 30;
const DOMAIN_TERMINATION: &[u8] = b"ccsd-fence-termination-v1\0";
const DOMAIN_ATTEST: &[u8] = b"ccsd-fence-attestation-v1\0";
const DOMAIN_UNFENCED: &[u8] = b"ccsd-fence-unfenced-v1\0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceState {
    Requested,
    Fenced,
    Verified,
    Activated,
}

/// What the manifest declares for item 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FencingMode {
    /// Trusted infrastructure or an expiry wait.
    Infrastructure,
    /// `fencing: manual`: a quorum attestation is also acceptable.
    Manual,
}

/// A quorum of pinned operator keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roster {
    pub keys: Vec<PinnedKey>,
    pub threshold: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FenceConfig {
    pub profile: Profile,
    pub mode: FencingMode,
    /// Keys trusted to sign termination records.
    pub infrastructure_keys: Vec<PinnedKey>,
    pub quorum: Roster,
    /// The longest provider credential or local lease A could hold. The expiry
    /// wait is this long, counted from the completion of item 1.
    pub max_credential_lifetime_secs: u64,
    pub skew_secs: u64,
    /// Test-only: accept activation, and each piece of evidence, unchecked.
    #[cfg(feature = "test-defeat-fencing-evidence")]
    pub defeat_evidence_check: bool,
}

impl FenceConfig {
    pub fn new(
        profile: Profile,
        mode: FencingMode,
        infrastructure_keys: Vec<PinnedKey>,
        quorum: Roster,
        max_credential_lifetime_secs: u64,
    ) -> Self {
        Self {
            profile,
            mode,
            infrastructure_keys,
            quorum,
            max_credential_lifetime_secs,
            skew_secs: DEFAULT_SKEW_SECS,
            #[cfg(feature = "test-defeat-fencing-evidence")]
            defeat_evidence_check: false,
        }
    }

    fn defeated(&self) -> bool {
        #[cfg(feature = "test-defeat-fencing-evidence")]
        {
            self.defeat_evidence_check
        }
        #[cfg(not(feature = "test-defeat-fencing-evidence"))]
        {
            false
        }
    }
}

/// The recovery being fenced: which store, old writer, new writer and life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    pub store_id: [u8; 16],
    pub old_instance: [u8; 16],
    pub new_instance: [u8; 16],
    pub new_incarnation: u64,
    /// Random per request: evidence for another request does not fit.
    pub nonce: [u8; 16],
}

/// The four parts of item 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item1Part {
    SealRevoked,
    ProvidersDisabled,
    GatewayRemoved,
    IncarnationRecorded,
}

const PARTS: [Item1Part; 4] = [
    Item1Part::SealRevoked,
    Item1Part::ProvidersDisabled,
    Item1Part::GatewayRemoved,
    Item1Part::IncarnationRecorded,
];

/// Why B has not left `fenced`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocker {
    Item1(Item1Part),
    /// No item 2 evidence is recorded.
    Item2,
    /// The state is not the one this step needs.
    State(FenceState),
}

/// The kind of item 2 evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceKind {
    InfrastructureRecord = 1,
    ManualAttestation = 2,
    ExpiryWait = 3,
}

/// Why a piece of evidence was refused. Each is audited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceRefusal {
    UnpinnedKey,
    BadSignature,
    WrongStore,
    WrongInstance,
    WrongIncarnation,
    WrongRequest,
    Expired,
    NotYetValid,
    ValidityTooLong,
    BelowThreshold,
    NotManual,
    Item1Incomplete,
    WaitNotElapsed,
    EndConditionInvalid,
}

/// Every [`EvidenceRefusal`], in the order of its number in the log and the
/// audit outcome.
const REFUSALS: [EvidenceRefusal; 14] = {
    use EvidenceRefusal::*;
    [
        UnpinnedKey,
        BadSignature,
        WrongStore,
        WrongInstance,
        WrongIncarnation,
        WrongRequest,
        Expired,
        NotYetValid,
        ValidityTooLong,
        BelowThreshold,
        NotManual,
        Item1Incomplete,
        WaitNotElapsed,
        EndConditionInvalid,
    ]
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FenceError {
    Io,
    Corrupt,
    Exists,
    NoRequest,
    ClockRegressed,
    Config,
    /// Not allowed in this state, or evidence missing.
    Blocked(Vec<Blocker>),
    Evidence(EvidenceRefusal),
    Backend(String),
    /// `unfenced_activation` in the hardened profile.
    HardenedRefusesUnfenced,
}

// ---- signed evidence ----------------------------------------------------------

/// What a claim says it is about. Checked against the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subject {
    pub store_id: [u8; 16],
    pub old_instance: [u8; 16],
    pub new_incarnation: u64,
    pub nonce: [u8; 16],
}

impl Subject {
    pub fn of(r: &Request) -> Subject {
        Subject {
            store_id: r.store_id,
            old_instance: r.old_instance,
            new_incarnation: r.new_incarnation,
            nonce: r.nonce,
        }
    }

    fn values(&self) -> Vec<ciborium::Value> {
        vec![
            codec::bytes(&self.store_id),
            codec::bytes(&self.old_instance),
            codec::uint(self.new_incarnation),
            codec::bytes(&self.nonce),
        ]
    }

    /// The first mismatch against `r`, in a fixed order.
    fn check(&self, r: &Request) -> Result<(), EvidenceRefusal> {
        if self.store_id != r.store_id {
            Err(EvidenceRefusal::WrongStore)
        } else if self.old_instance != r.old_instance {
            Err(EvidenceRefusal::WrongInstance)
        } else if self.new_incarnation != r.new_incarnation {
            Err(EvidenceRefusal::WrongIncarnation)
        } else if self.nonce != r.nonce {
            Err(EvidenceRefusal::WrongRequest)
        } else {
            Ok(())
        }
    }
}

fn signed_input(domain: &[u8], body: &[u8]) -> Vec<u8> {
    let mut v = domain.to_vec();
    v.extend_from_slice(body);
    v
}

fn verify_one(key: &PinnedKey, domain: &[u8], body: &[u8], sig: &[u8; 64]) -> bool {
    UnparsedPublicKey::new(&ED25519, key.public_key)
        .verify(&signed_input(domain, body), sig)
        .is_ok()
}

/// A termination record signed by trusted infrastructure (hypervisor, cloud
/// instance API or a power controller) naming A's instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Termination {
    pub subject: Subject,
    pub terminated_at: u64,
    pub not_after: u64,
    pub key_id: [u8; 16],
}

impl Termination {
    pub fn encode(&self) -> Vec<u8> {
        let mut v = vec![codec::uint(1)];
        v.extend(self.subject.values());
        v.push(codec::uint(self.terminated_at));
        v.push(codec::uint(self.not_after));
        v.push(codec::bytes(&self.key_id));
        codec::encode(&codec::array(v))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedTermination {
    pub record: Termination,
    pub signature: [u8; 64],
}

/// A quorum-signed attestation of physical fencing (`fencing: manual`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attestation {
    pub subject: Subject,
    pub attested_at: u64,
    pub not_after: u64,
}

impl Attestation {
    pub fn encode(&self) -> Vec<u8> {
        let mut v = vec![codec::uint(1)];
        v.extend(self.subject.values());
        v.push(codec::uint(self.attested_at));
        v.push(codec::uint(self.not_after));
        codec::encode(&codec::array(v))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedAttestation {
    pub record: Attestation,
    pub signatures: Vec<([u8; 16], [u8; 64])>,
}

/// The quorum's `unfenced_activation` exception, with the condition that ends
/// the residual dual-writer window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exception {
    pub subject: Subject,
    pub signed_at: u64,
    pub not_after: u64,
    pub end_condition: String,
}

impl Exception {
    pub fn encode(&self) -> Vec<u8> {
        let mut v = vec![codec::uint(1)];
        v.extend(self.subject.values());
        v.push(codec::uint(self.signed_at));
        v.push(codec::uint(self.not_after));
        v.push(codec::text(&self.end_condition));
        codec::encode(&codec::array(v))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedException {
    pub record: Exception,
    pub signatures: Vec<([u8; 16], [u8; 64])>,
}

/// A signing key for the infrastructure interface or an operator. The fixture
/// signer of the local deployment and of the tests: core never holds these.
pub struct FenceSigner {
    pair: Ed25519KeyPair,
    key_id: [u8; 16],
}

impl FenceSigner {
    pub fn from_seed(seed: &[u8; 32], key_id: [u8; 16]) -> Result<Self, FenceError> {
        let pair = Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| FenceError::Config)?;
        Ok(Self { pair, key_id })
    }

    pub fn pinned(&self) -> PinnedKey {
        let mut k = [0u8; 32];
        k.copy_from_slice(self.pair.public_key().as_ref());
        PinnedKey {
            key_id: self.key_id,
            public_key: k,
        }
    }

    fn sign(&self, domain: &[u8], body: &[u8]) -> [u8; 64] {
        let mut s = [0u8; 64];
        s.copy_from_slice(self.pair.sign(&signed_input(domain, body)).as_ref());
        s
    }

    pub fn sign_termination(&self, mut t: Termination) -> SignedTermination {
        t.key_id = self.key_id;
        let signature = self.sign(DOMAIN_TERMINATION, &t.encode());
        SignedTermination {
            record: t,
            signature,
        }
    }

    pub fn sign_attestation(&self, a: &Attestation) -> ([u8; 16], [u8; 64]) {
        (self.key_id, self.sign(DOMAIN_ATTEST, &a.encode()))
    }

    pub fn sign_exception(&self, e: &Exception) -> ([u8; 16], [u8; 64]) {
        (self.key_id, self.sign(DOMAIN_UNFENCED, &e.encode()))
    }
}

/// Distinct pinned signers with a valid signature over `body`.
fn quorum_count(
    roster: &Roster,
    domain: &[u8],
    body: &[u8],
    sigs: &[([u8; 16], [u8; 64])],
) -> usize {
    // Distinct by public key, not by key id: one key pinned under two ids is
    // one signer (review of 11 December 2026, finding F5).
    let mut seen: Vec<[u8; 32]> = Vec::new();
    for (id, sig) in sigs {
        let Some(key) = roster.keys.iter().find(|k| &k.key_id == id) else {
            continue;
        };
        if !seen.contains(&key.public_key) && verify_one(key, domain, body, sig) {
            seen.push(key.public_key);
        }
    }
    seen.len()
}

// ---- item 1 backend -----------------------------------------------------------

/// The interface item 1 goes through. Each method performs its part and
/// observes that it took effect before it returns `Ok`.
pub trait Item1Backend {
    /// Revokes the old instance's binding at the seal backend.
    fn revoke_seal(&self, old_instance: [u8; 16]) -> Result<(), String>;
    /// Disables the old instance's provider broker identities.
    fn disable_providers(&self, old_instance: [u8; 16]) -> Result<(), String>;
    /// Removes the old instance's gateway identity from the trust list.
    fn remove_gateway(&self, old_instance: [u8; 16]) -> Result<(), String>;
    /// Registers the new instance at the new incarnation in the external registry.
    fn record_incarnation(&self, r: &Request) -> Result<(), String>;
}

/// The local implementation: the operator seal service (ADR 0022) over its
/// Unix socket, and marker files for the provider interface and the gateway
/// trust list, which have no real implementation here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalItem1 {
    pub seal_socket: PathBuf,
    /// Who answers at `seal_socket` (ADR 0038).
    pub seal_peer: crate::operator_seal::SealPeer,
    pub provider_dir: PathBuf,
    pub gateway_dir: PathBuf,
}

fn hex(id: &[u8; 16]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

fn marker(dir: &Path, name: &str) -> Result<(), String> {
    let p = dir.join(name);
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&p)
        .map_err(|e| e.to_string())?;
    f.write_all(b"1")
        .and_then(|_| f.sync_all())
        .map_err(|e| e.to_string())?;
    if p.exists() {
        Ok(())
    } else {
        Err("marker not observed".into())
    }
}

impl LocalItem1 {
    fn seal_probe(&self, instance: [u8; 16], store: [u8; 16], inc: u64) -> Result<bool, String> {
        let s = OperatorSeal::connect_peer(&self.seal_socket, instance, &self.seal_peer)
            .map_err(|e| format!("{e:?}"))?;
        let b = Binding {
            store_id: store,
            store_incarnation: inc,
            key_id: [0; 16],
            epoch: s.epoch(),
            config_digest: s.config_digest(),
        };
        match s.seal(&[1], &b) {
            Ok(_) => Ok(true),
            Err(SealError::AuthorizationDenied | SealError::InvalidBinding) => Ok(false),
            Err(e) => Err(format!("{e:?}")),
        }
    }
}

impl Item1Backend for LocalItem1 {
    fn revoke_seal(&self, old: [u8; 16]) -> Result<(), String> {
        OperatorSeal::connect_peer(&self.seal_socket, old, &self.seal_peer)
            .and_then(|s| s.revoke())
            .map_err(|e| format!("{e:?}"))?;
        // Observed: the old instance can no longer wrap, whatever it is bound to.
        match self.seal_probe(old, [0; 16], 1)? {
            false => Ok(()),
            true => Err("old instance still seals".into()),
        }
    }

    fn disable_providers(&self, old: [u8; 16]) -> Result<(), String> {
        marker(&self.provider_dir, &format!("{}.disabled", hex(&old)))
    }

    fn remove_gateway(&self, old: [u8; 16]) -> Result<(), String> {
        marker(&self.gateway_dir, &format!("{}.removed", hex(&old)))
    }

    fn record_incarnation(&self, r: &Request) -> Result<(), String> {
        OperatorSeal::connect_peer(&self.seal_socket, r.new_instance, &self.seal_peer)
            .and_then(|s| s.register(r.store_id, r.new_incarnation))
            .map_err(|e| format!("{e:?}"))?;
        match self.seal_probe(r.new_instance, r.store_id, r.new_incarnation)? {
            true => Ok(()),
            false => Err("new incarnation not observed".into()),
        }
    }
}

// ---- carriers and events ------------------------------------------------------

/// What carries an incarnation number into the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Carrier {
    Connection = 1,
    Approval = 2,
    ShareEnvelope = 3,
    Lease = 4,
    AuditRecord = 5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admit {
    /// The store is not activated: it serves nothing.
    StillFenced,
    /// The carrier names an incarnation other than the current one.
    OldIncarnation,
}

/// An audit event the machine raised. The runtime journals it with
/// [`FenceEvent::audit_parts`]. Audit actions 60 to 63 are fencing's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceEvent {
    Step {
        tag: u8,
    },
    EvidenceAccepted {
        kind: EvidenceKind,
    },
    /// `record` is the sequence of its record in `fence.log`, so that two
    /// refusals alike have two audit details. 0 when the log did not take it.
    EvidenceRefused {
        kind: EvidenceKind,
        why: EvidenceRefusal,
        record: u64,
    },
    /// A residual dual-writer window opened. `end` is the digest of the end condition.
    UnfencedActivation {
        end: [u8; 32],
    },
    /// `record` as in [`FenceEvent::EvidenceRefused`].
    OldIncarnationRejected {
        carrier: Carrier,
        record: u64,
    },
}

/// The audit detail bytes that name one record of the log.
fn log_record(seq: u64) -> [u8; 32] {
    let mut out = [0; 32];
    out[..8].copy_from_slice(&seq.to_be_bytes());
    out
}

impl FenceEvent {
    pub fn audit_parts(&self) -> (Action, u16, [u8; 32]) {
        let (action, outcome, tag, extra): (Action, u16, u8, [u8; 32]) = match *self {
            FenceEvent::Step { tag } => (Action::FenceStep, OUTCOME_ALLOWED, tag, [0; 32]),
            FenceEvent::EvidenceAccepted { kind } => {
                (Action::FenceStep, OUTCOME_ALLOWED, 16 + kind as u8, [0; 32])
            }
            FenceEvent::EvidenceRefused { kind, why, record } => (
                Action::FenceRefused,
                OUTCOME_DENIED_BASE + 80 + why as u16,
                kind as u8,
                log_record(record),
            ),
            FenceEvent::UnfencedActivation { end } => (
                Action::UnfencedActivation,
                crate::audit::OUTCOME_ALLOWED_DEVELOPMENT_RESET,
                1,
                end,
            ),
            FenceEvent::OldIncarnationRejected { carrier, record } => (
                Action::OldIncarnationRejected,
                OUTCOME_DENIED_BASE + 80,
                carrier as u8,
                log_record(record),
            ),
        };
        let mut h = Sha256::new();
        h.update(b"ccsd-fence-event-v1\0");
        h.update([tag]);
        h.update(extra);
        (action, outcome, h.finalize().into())
    }
}

/// A snapshot for operators. States the tier and what is not proven.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub state: FenceState,
    pub tier: &'static str,
    pub not_proven: [&'static str; 3],
    pub item1: Vec<(Item1Part, bool)>,
    pub item2: Option<EvidenceKind>,
    pub blocked: Vec<Blocker>,
    pub new_incarnation: u64,
    /// Set when activation used the exception: the residual dual-writer window.
    pub unfenced_end_condition: Option<String>,
}

// ---- the durable log ----------------------------------------------------------

const K_REQUESTED: u8 = 1;
const K_FENCED: u8 = 2;
const K_ITEM1: u8 = 3; // payload: part index
const K_ITEM2: u8 = 4; // payload: kind only (review finding L4)
const K_VERIFIED: u8 = 5;
const K_ACTIVATED: u8 = 6; // payload: unfenced flag
const K_EXCEPTION: u8 = 7; // payload: end condition text
const K_REFUSED: u8 = 8; // payload: evidence kind, reason
const K_REJECTED: u8 = 9; // payload: carrier

#[derive(Debug, Clone, Default)]
struct View {
    request: Option<Request>,
    state: Option<FenceState>,
    item1: [Option<u64>; 4],
    item2: Option<(EvidenceKind, u64)>,
    unfenced: Option<String>,
    seq: u64,
    prev: [u8; 32],
    last_time: u64,
    /// The audit events of every record the log holds, in order.
    logged: Vec<FenceEvent>,
}

fn corrupt<T>(_: T) -> FenceError {
    FenceError::Corrupt
}

fn kind_of(n: u8) -> Result<EvidenceKind, FenceError> {
    match n {
        1 => Ok(EvidenceKind::InfrastructureRecord),
        2 => Ok(EvidenceKind::ManualAttestation),
        3 => Ok(EvidenceKind::ExpiryWait),
        _ => Err(FenceError::Corrupt),
    }
}

impl View {
    fn apply(&mut self, kind: u8, time: u64, f: &mut Fields) -> Result<(), FenceError> {
        use FenceState::*;
        match (kind, self.state) {
            (K_REQUESTED, None) => {
                self.request = Some(Request {
                    store_id: f.fixed().map_err(corrupt)?,
                    old_instance: f.fixed().map_err(corrupt)?,
                    new_instance: f.fixed().map_err(corrupt)?,
                    new_incarnation: f.u64().map_err(corrupt)?,
                    nonce: f.fixed().map_err(corrupt)?,
                });
                self.state = Some(Requested);
                self.logged.push(FenceEvent::Step { tag: 1 });
            }
            (K_FENCED, Some(Requested)) => {
                self.state = Some(Fenced);
                self.logged.push(FenceEvent::Step { tag: 2 });
            }
            (K_ITEM1, Some(Fenced)) => {
                let i = f.u8().map_err(corrupt)? as usize;
                *self.item1.get_mut(i).ok_or(FenceError::Corrupt)? = Some(time);
                self.logged.push(FenceEvent::Step { tag: 8 + i as u8 });
            }
            (K_ITEM2, Some(Fenced)) => {
                let kind = kind_of(f.u8().map_err(corrupt)?)?;
                self.item2 = Some((kind, time));
                self.logged.push(FenceEvent::EvidenceAccepted { kind });
            }
            // A refusal and a rejection change no state. They are logged so
            // that a start can record one the journal lacks.
            (K_REFUSED, Some(Fenced)) => {
                let kind = kind_of(f.u8().map_err(corrupt)?)?;
                let why = *REFUSALS
                    .get(usize::from(f.u8().map_err(corrupt)?))
                    .ok_or(FenceError::Corrupt)?;
                self.logged.push(FenceEvent::EvidenceRefused {
                    kind,
                    why,
                    record: self.seq + 1,
                });
            }
            (K_REJECTED, Some(Activated)) => {
                let n = f.u8().map_err(corrupt)?;
                let carrier = [
                    Carrier::Connection,
                    Carrier::Approval,
                    Carrier::ShareEnvelope,
                    Carrier::Lease,
                    Carrier::AuditRecord,
                ]
                .into_iter()
                .find(|c| *c as u8 == n)
                .ok_or(FenceError::Corrupt)?;
                self.logged.push(FenceEvent::OldIncarnationRejected {
                    carrier,
                    record: self.seq + 1,
                });
            }
            (K_VERIFIED, Some(Fenced)) if self.complete() && self.item2.is_some() => {
                self.state = Some(Verified);
                self.logged.push(FenceEvent::Step { tag: 3 });
            }
            (K_EXCEPTION, Some(Fenced)) if self.complete() => {
                self.unfenced = Some(f.text(MAX_END_CONDITION).map_err(corrupt)?.to_string());
            }
            (K_ACTIVATED, Some(Verified)) => {
                self.state = Some(Activated);
                self.logged.push(FenceEvent::Step { tag: 4 });
            }
            (K_ACTIVATED, Some(Fenced)) => {
                // The exception takes effect here, not when it is written.
                let text = self.unfenced.as_ref().ok_or(FenceError::Corrupt)?;
                let end = Sha256::digest(text.as_bytes()).into();
                self.state = Some(Activated);
                self.logged.push(FenceEvent::UnfencedActivation { end });
                self.logged.push(FenceEvent::Step { tag: 4 });
            }
            _ => return Err(FenceError::Corrupt),
        }
        Ok(())
    }

    fn complete(&self) -> bool {
        self.item1.iter().all(Option::is_some) && self.request.is_some()
    }

    fn item1_done_at(&self) -> Option<u64> {
        let mut t = 0;
        for p in self.item1 {
            t = t.max(p?);
        }
        Some(t)
    }
}

fn fold(raw: &[u8]) -> Result<(View, usize), FenceError> {
    let mut view = View::default();
    let mut at = 0usize;
    while at < raw.len() {
        let rest = &raw[at..];
        let torn = |len: usize| rest.len() < len;
        if torn(4) {
            break;
        }
        let n = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        if n > MAX_RECORD {
            return Err(FenceError::Corrupt);
        }
        if torn(4 + n + 32) {
            break;
        }
        let body = &rest[4..4 + n];
        let tag = &rest[4 + n..4 + n + 32];
        let last = rest.len() == 4 + n + 32;
        if Sha256::digest(body).as_slice() != tag {
            // A bad final record is a torn write. Anywhere else it is damage.
            if last {
                break;
            }
            return Err(FenceError::Corrupt);
        }
        let value = codec::decode_canonical(body, MAX_RECORD).map_err(corrupt)?;
        let mut f = Fields::new(&value).map_err(corrupt)?;
        let seq = f.u64().map_err(corrupt)?;
        let prev: [u8; 32] = f.fixed().map_err(corrupt)?;
        let kind = f.u8().map_err(corrupt)?;
        let time = f.u64().map_err(corrupt)?;
        if seq != view.seq + 1 || prev != view.prev || time < view.last_time {
            return Err(FenceError::Corrupt);
        }
        view.apply(kind, time, &mut f)?;
        view.seq = seq;
        view.prev = Sha256::digest(body).into();
        view.last_time = time;
        at += 4 + n + 32;
    }
    Ok((view, at))
}

// ---- the machine --------------------------------------------------------------

pub struct Fence {
    dir: PathBuf,
    file: File,
    cfg: FenceConfig,
    view: View,
    events: Vec<FenceEvent>,
}

impl Fence {
    /// Starts a recovery: writes `requested`. Refuses when one exists.
    pub fn request(
        dir: &Path,
        cfg: FenceConfig,
        req: Request,
        now: u64,
    ) -> Result<Fence, FenceError> {
        if cfg.quorum.threshold == 0 || cfg.quorum.threshold > cfg.quorum.keys.len() {
            return Err(FenceError::Config);
        }
        if req.new_incarnation < 2 || req.old_instance == req.new_instance {
            return Err(FenceError::Config);
        }
        let path = dir.join(LOG_FILE);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => FenceError::Exists,
                _ => FenceError::Io,
            })?;
        File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|_| FenceError::Io)?;
        let mut me = Fence {
            dir: dir.to_path_buf(),
            file,
            cfg,
            view: View::default(),
            events: vec![],
        };
        me.append(
            K_REQUESTED,
            now,
            vec![
                codec::bytes(&req.store_id),
                codec::bytes(&req.old_instance),
                codec::bytes(&req.new_instance),
                codec::uint(req.new_incarnation),
                codec::bytes(&req.nonce),
            ],
        )?;
        me.events.push(FenceEvent::Step { tag: 1 });
        Ok(me)
    }

    /// Reopens the log. `None` when no recovery was ever requested here.
    /// Damage is an error: treat the store as fenced.
    pub fn open(dir: &Path, cfg: FenceConfig) -> Result<Option<Fence>, FenceError> {
        let path = dir.join(LOG_FILE);
        let mut raw = Vec::new();
        match File::open(&path) {
            Ok(mut f) => {
                f.read_to_end(&mut raw).map_err(|_| FenceError::Io)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(FenceError::Io),
        }
        let (view, good) = fold(&raw)?;
        if view.request.is_none() {
            return Err(FenceError::Corrupt);
        }
        let file = OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|_| FenceError::Io)?;
        // Cut a torn tail so the next record follows the last good one.
        file.set_len(good as u64).map_err(|_| FenceError::Io)?;
        file.sync_all().map_err(|_| FenceError::Io)?;
        Ok(Some(Fence {
            dir: dir.to_path_buf(),
            file,
            cfg,
            view,
            events: vec![],
        }))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn state(&self) -> FenceState {
        self.view.state.unwrap_or(FenceState::Requested)
    }

    pub fn request_info(&self) -> Request {
        self.view.request.expect("open checks the request")
    }

    pub fn take_events(&mut self) -> Vec<FenceEvent> {
        std::mem::take(&mut self.events)
    }

    /// The events of every record the log holds, in order, as the calls that
    /// took them raised them: steps, accepted and refused evidence, and
    /// rejected old incarnations.
    pub fn logged_events(&self) -> &[FenceEvent] {
        &self.view.logged
    }

    fn append(
        &mut self,
        kind: u8,
        now: u64,
        payload: Vec<ciborium::Value>,
    ) -> Result<(), FenceError> {
        if now < self.view.last_time {
            return Err(FenceError::ClockRegressed);
        }
        let mut v = vec![
            codec::uint(self.view.seq + 1),
            codec::bytes(&self.view.prev),
            codec::uint(u64::from(kind)),
            codec::uint(now),
        ];
        v.extend(payload);
        let body = codec::encode(&codec::array(v));
        let tag = Sha256::digest(&body);
        let mut rec = (body.len() as u32).to_be_bytes().to_vec();
        rec.extend_from_slice(&body);
        rec.extend_from_slice(&tag);
        let value = codec::decode_canonical(&body, MAX_RECORD).map_err(corrupt)?;
        let mut f = Fields::new(&value).map_err(corrupt)?;
        f.u64().map_err(corrupt)?;
        f.fixed::<32>().map_err(corrupt)?;
        f.u8().map_err(corrupt)?;
        f.u64().map_err(corrupt)?;
        // Validate the transition on a copy before the write is acknowledged.
        let mut next = self.view.clone();
        next.apply(kind, now, &mut f)?;
        next.seq += 1;
        next.prev = tag.into();
        next.last_time = now;
        use std::io::Seek;
        let end = self
            .file
            .seek(std::io::SeekFrom::End(0))
            .map_err(|_| FenceError::Io)?;
        if self
            .file
            .write_all(&rec)
            .and_then(|_| self.file.sync_all())
            .is_err()
        {
            // A part record left here would damage the log once another
            // followed it. Best effort, as the disk is failing.
            let _ = self.file.set_len(end);
            return Err(FenceError::Io);
        }
        self.view = next;
        Ok(())
    }

    /// Item 1 and item 2 that are still missing, or the state's own blocker.
    pub fn blocked(&self) -> Vec<Blocker> {
        if self.state() != FenceState::Fenced {
            return vec![Blocker::State(self.state())];
        }
        let mut out: Vec<Blocker> = PARTS
            .iter()
            .enumerate()
            .filter(|(i, _)| self.view.item1[*i].is_none())
            .map(|(_, p)| Blocker::Item1(*p))
            .collect();
        if self.view.item2.is_none() {
            out.push(Blocker::Item2);
        }
        out
    }

    /// B confirms it serves nothing: `requested -> fenced`.
    pub fn fence(&mut self, now: u64) -> Result<(), FenceError> {
        if self.state() != FenceState::Requested {
            return Err(FenceError::Blocked(vec![Blocker::State(self.state())]));
        }
        self.append(K_FENCED, now, vec![])?;
        self.events.push(FenceEvent::Step { tag: 2 });
        Ok(())
    }

    /// Performs and records the parts of item 1 that are missing. A part is
    /// recorded only after the backend observed it. The first failure stops,
    /// and parts already recorded stay recorded.
    pub fn run_item1(&mut self, backend: &dyn Item1Backend, now: u64) -> Result<(), FenceError> {
        if self.state() != FenceState::Fenced {
            return Err(FenceError::Blocked(vec![Blocker::State(self.state())]));
        }
        let r = self.request_info();
        for (i, part) in PARTS.iter().enumerate() {
            if self.view.item1[i].is_some() {
                continue;
            }
            match part {
                Item1Part::SealRevoked => backend.revoke_seal(r.old_instance),
                Item1Part::ProvidersDisabled => backend.disable_providers(r.old_instance),
                Item1Part::GatewayRemoved => backend.remove_gateway(r.old_instance),
                Item1Part::IncarnationRecorded => backend.record_incarnation(&r),
            }
            .map_err(FenceError::Backend)?;
            self.append(K_ITEM1, now, vec![codec::uint(i as u64)])?;
            self.events.push(FenceEvent::Step { tag: 8 + i as u8 });
        }
        Ok(())
    }

    /// Logs a record that changes no state and returns its sequence, or 0 when
    /// the log did not take it. The refusal or rejection stands either way, and
    /// its event still reaches the journal. The record carries the time of the
    /// record before it, so it never moves the machine's clock.
    fn note(&mut self, kind: u8, payload: Vec<ciborium::Value>) -> u64 {
        match self.append(kind, self.view.last_time, payload) {
            Ok(()) => self.view.seq,
            Err(_) => 0,
        }
    }

    fn refuse(&mut self, kind: EvidenceKind, why: EvidenceRefusal) -> FenceError {
        let record = self.note(
            K_REFUSED,
            vec![codec::uint(kind as u64), codec::uint(why as u64)],
        );
        self.events
            .push(FenceEvent::EvidenceRefused { kind, why, record });
        FenceError::Evidence(why)
    }

    fn accept(&mut self, kind: EvidenceKind, now: u64) -> Result<(), FenceError> {
        self.append(K_ITEM2, now, vec![codec::uint(kind as u64)])?;
        self.events.push(FenceEvent::EvidenceAccepted { kind });
        Ok(())
    }

    fn window(&self, issued: u64, not_after: u64, now: u64) -> Result<(), EvidenceRefusal> {
        if not_after < issued || not_after - issued > MAX_VALIDITY_SECS {
            Err(EvidenceRefusal::ValidityTooLong)
        } else if now > not_after {
            Err(EvidenceRefusal::Expired)
        } else if issued > now + self.cfg.skew_secs {
            Err(EvidenceRefusal::NotYetValid)
        } else {
            Ok(())
        }
    }

    fn need_fenced(&self, now: u64) -> Result<(), FenceError> {
        if now < self.view.last_time {
            return Err(FenceError::ClockRegressed);
        }
        if self.state() == FenceState::Fenced {
            Ok(())
        } else {
            Err(FenceError::Blocked(vec![Blocker::State(self.state())]))
        }
    }

    /// Item 2, infrastructure: a termination record signed by a pinned key.
    pub fn record_infrastructure(
        &mut self,
        rec: &SignedTermination,
        now: u64,
    ) -> Result<(), FenceError> {
        self.need_fenced(now)?;
        let kind = EvidenceKind::InfrastructureRecord;
        let check = (|| {
            let key = self
                .cfg
                .infrastructure_keys
                .iter()
                .find(|k| k.key_id == rec.record.key_id)
                .ok_or(EvidenceRefusal::UnpinnedKey)?;
            if !verify_one(
                key,
                DOMAIN_TERMINATION,
                &rec.record.encode(),
                &rec.signature,
            ) {
                return Err(EvidenceRefusal::BadSignature);
            }
            rec.record.subject.check(&self.request_info())?;
            self.window(rec.record.terminated_at, rec.record.not_after, now)
        })();
        match check {
            Ok(()) => self.accept(kind, now),
            Err(_) if self.cfg.defeated() => self.accept(kind, now),
            Err(why) => Err(self.refuse(kind, why)),
        }
    }

    /// Item 2, manual: a quorum attestation, only when the manifest says so.
    pub fn record_manual_attestation(
        &mut self,
        att: &SignedAttestation,
        now: u64,
    ) -> Result<(), FenceError> {
        self.need_fenced(now)?;
        let kind = EvidenceKind::ManualAttestation;
        let check = (|| {
            if self.cfg.mode != FencingMode::Manual {
                return Err(EvidenceRefusal::NotManual);
            }
            let body = att.record.encode();
            if quorum_count(&self.cfg.quorum, DOMAIN_ATTEST, &body, &att.signatures)
                < self.cfg.quorum.threshold
            {
                return Err(EvidenceRefusal::BelowThreshold);
            }
            att.record.subject.check(&self.request_info())?;
            self.window(att.record.attested_at, att.record.not_after, now)
        })();
        match check {
            Ok(()) => self.accept(kind, now),
            Err(_) if self.cfg.defeated() => self.accept(kind, now),
            Err(why) => Err(self.refuse(kind, why)),
        }
    }

    /// Item 2, expiry: every credential and lease lifetime has passed since
    /// item 1 completed, so A's provider identities were already disabled.
    pub fn record_expiry_wait(&mut self, now: u64) -> Result<(), FenceError> {
        self.need_fenced(now)?;
        let kind = EvidenceKind::ExpiryWait;
        let check = match self.view.item1_done_at() {
            None => Err(EvidenceRefusal::Item1Incomplete),
            Some(t) if now < t.saturating_add(self.cfg.max_credential_lifetime_secs) => {
                Err(EvidenceRefusal::WaitNotElapsed)
            }
            Some(_) => Ok(()),
        };
        match check {
            Ok(()) => self.accept(kind, now),
            Err(_) if self.cfg.defeated() => self.accept(kind, now),
            Err(why) => Err(self.refuse(kind, why)),
        }
    }

    /// `fenced -> verified`: needs item 1 and item 2, else reports why.
    pub fn verify(&mut self, now: u64) -> Result<(), FenceError> {
        let blocked = self.blocked();
        if !blocked.is_empty() && !self.cfg.defeated() {
            return Err(FenceError::Blocked(blocked));
        }
        self.need_fenced(now)?;
        #[cfg(feature = "test-defeat-fencing-evidence")]
        {
            // Defeat run: record what is missing so the log stays consistent.
            for i in 0..4 {
                if self.view.item1[i].is_none() {
                    self.append(K_ITEM1, now, vec![codec::uint(i as u64)])?;
                }
            }
            if self.view.item2.is_none() {
                self.append(K_ITEM2, now, vec![codec::uint(3)])?;
            }
        }
        self.append(K_VERIFIED, now, vec![])?;
        self.events.push(FenceEvent::Step { tag: 3 });
        Ok(())
    }

    /// `verified -> activated`. Returns the new incarnation.
    pub fn activate(&mut self, now: u64) -> Result<u64, FenceError> {
        if self.state() != FenceState::Verified {
            return Err(FenceError::Blocked(self.blocked()));
        }
        self.append(K_ACTIVATED, now, vec![codec::uint(0)])?;
        self.events.push(FenceEvent::Step { tag: 4 });
        Ok(self.request_info().new_incarnation)
    }

    /// The quorum exception. Replaces item 2 only. Refused in the hardened
    /// profile. Audited with its end condition.
    pub fn activate_unfenced(
        &mut self,
        exc: &SignedException,
        now: u64,
    ) -> Result<u64, FenceError> {
        if self.cfg.profile == Profile::Hardened {
            return Err(FenceError::HardenedRefusesUnfenced);
        }
        self.need_fenced(now)?;
        let kind = EvidenceKind::ManualAttestation;
        let check = (|| {
            let c = &exc.record.end_condition;
            if c.is_empty() || c.len() > MAX_END_CONDITION {
                return Err(EvidenceRefusal::EndConditionInvalid);
            }
            if !self.view.complete() {
                return Err(EvidenceRefusal::Item1Incomplete);
            }
            let body = exc.record.encode();
            if quorum_count(&self.cfg.quorum, DOMAIN_UNFENCED, &body, &exc.signatures)
                < self.cfg.quorum.threshold
            {
                return Err(EvidenceRefusal::BelowThreshold);
            }
            exc.record.subject.check(&self.request_info())?;
            self.window(exc.record.signed_at, exc.record.not_after, now)
        })();
        if let Err(why) = check {
            return Err(self.refuse(kind, why));
        }
        let text = exc.record.end_condition.clone();
        self.append(K_EXCEPTION, now, vec![codec::text(&text)])?;
        self.append(K_ACTIVATED, now, vec![codec::uint(1)])?;
        self.events.push(FenceEvent::UnfencedActivation {
            end: Sha256::digest(text.as_bytes()).into(),
        });
        self.events.push(FenceEvent::Step { tag: 4 });
        Ok(self.request_info().new_incarnation)
    }

    /// Whether the store may take something that carries `incarnation`. Until
    /// activation the store serves nothing. After it, only the new incarnation.
    pub fn admit(&mut self, carrier: Carrier, incarnation: u64) -> Result<(), Admit> {
        if self.state() != FenceState::Activated {
            return Err(Admit::StillFenced);
        }
        if incarnation != self.request_info().new_incarnation {
            let record = self.note(K_REJECTED, vec![codec::uint(carrier as u64)]);
            self.events
                .push(FenceEvent::OldIncarnationRejected { carrier, record });
            return Err(Admit::OldIncarnation);
        }
        Ok(())
    }

    pub fn report(&self) -> Report {
        Report {
            state: self.state(),
            tier: TIER,
            not_proven: NOT_PROVEN,
            item1: PARTS
                .iter()
                .enumerate()
                .map(|(i, p)| (*p, self.view.item1[i].is_some()))
                .collect(),
            item2: self.view.item2.map(|(k, _)| k),
            blocked: self.blocked(),
            new_incarnation: self.request_info().new_incarnation,
            unfenced_end_condition: self.view.unfenced.clone(),
        }
    }
}

#[cfg(test)]
#[path = "fencing_tests.rs"]
mod tests;
