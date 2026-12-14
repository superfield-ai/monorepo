//! Signed authorization audit records (architecture section 5, runtime subset).
//!
//! A record is deterministic CBOR, signed with ECDSA P-256 (ES256) over
//! [`AUDIT_DOMAIN`] followed by the record bytes. The record hash is SHA-256
//! of the record bytes followed by the signature. Each record names the hash
//! of its predecessor, so a chain breaks if any record is changed, dropped or
//! reordered inside its stream epoch.
//!
//! Deviation recorded in `ccsd/docs/architecture.md`: the architecture names
//! Ed25519. This subset reuses the existing P-256 key primitive, as the
//! feature requires. The audit key is generated per process start and is not
//! sealed: a restart begins a new stream epoch with a new key, and a pinned
//! key with cross-epoch continuity is not implemented.
//!
//! The audit key is not in the [`crate::keys::KeyStore`] and has its own
//! signing domain, so no `KeySign` caller can produce bytes that verify as an
//! audit record.

use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

use crate::codec::{self, CodecError, Fields};
use crate::keys;

pub const AUDIT_DOMAIN: &[u8] = b"ccsd-audit-record-v1\0";
pub const MAX_AUDIT_BYTES: usize = 1024;
/// Version 2 adds `detail`, a 32-byte digest the signature covers. A proxy
/// use-intent puts the validated request hash there (ADR 0009). Zero otherwise.
pub const AUDIT_VERSION: u64 = 2;

/// What an audit record says happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    PolicyApply = 1,
    SessionPrepare = 2,
    SessionBind = 3,
    SessionUse = 4,
    Denial = 5,
    Invalidate = 6,
    ReconcileConfirm = 7,
    VaultInit = 8,
    VaultImport = 9,
    VaultRetire = 10,
    /// A secret released to its broker: the use-intent of ADR 0008.
    VaultRelease = 11,
    VaultBackup = 12,
    VaultRestore = 13,
    /// A provider mint reserved or completed (ADR 0002).
    ProviderMint = 14,
    /// A provider revocation ordered or reported.
    ProviderRevoke = 15,
    /// One proxied request authorized: the use-intent of ADR 0009. `detail`
    /// is the hash of the validated request object.
    ProxyUse = 16,
    /// An active proxy stream was reauthorized. `detail` is the request hash.
    ProxyReauth = 17,
    /// A monitor reported a mandatory source healthy (outcome 0) or not.
    SourceHealth = 18,
    /// A bound session's local deadline was extended, or refused.
    SessionRenew = 19,
    /// A leak incident the monitor stored durably (ADR 0006). `detail` is the
    /// keyed fingerprint, never the matched bytes.
    LeakIncident = 20,
    /// The monitor's cursor for a source advanced durably.
    MonitorAck = 21,
    /// A recorded loss in a raw log source.
    MonitorGap = 22,
    /// An administrator stored a static secret version (ADR 0012). `detail`
    /// is the digest of the secret's name, never its value.
    SecretStore = 23,
    /// A static secret released to the consuming peer, or the refusal
    /// (ADR 0012). `detail` is the digest of the secret's name.
    SecretRelease = 24,
    /// One Postgres connection authorized for its static-key broker, or the
    /// refusal. `detail` is the hash of the connection descriptor: secret
    /// path, destination, database, role, client UID and connection id.
    DbConnect = 25,
    /// A SCRAM-SHA-256 verifier of a Postgres broker's role password sent to
    /// the authorized peer, or the refusal (ADR 0013, "The server's own
    /// bootstrap"). `detail` is the digest of the secret's name, never the
    /// password or the verifier.
    ScramVerifierRelease = 26,
    /// An Argon2id PHC string derived from a stored password sent to the
    /// authorized peer, or the refusal (ADR 0012, "The administrator's hash
    /// release"). `detail` is the digest of the secret's name, never the
    /// password or the hash.
    PasswordHashRelease = 27,
    /// One step of a manual rotation job (ADR 0007): started, a provider
    /// effect ordered, a step settled, or aborted, or the refusal. `session_id`
    /// holds the job id and `detail` binds the job, both versions, the new
    /// state and the deadline. Never a secret or a handle.
    RotationStep = 29,
    /// A GitHub App JWT signing input signed with the App key core holds
    /// (ADR 0002), or the refusal. `detail` is the SHA-256 of the signing
    /// input, which holds no secret: it is the unsigned JWT header and claims.
    AppJwtSign = 28,
    /// A team approval bundle executed (policy apply, roster change or Tier 2
    /// export ceremony), or the refusal (ADR 0001). `session_id` holds the
    /// operation id and `detail` the request hash. An allowed record carries
    /// [`OUTCOME_ALLOWED_SOFTWARE_APPROVERS`]: the approvers were software.
    TeamApproval = 30,
    /// One call from the optional MCP interface's UID (ADR 0016), allowed or
    /// refused. `detail` is the SHA-256 of a fixed domain and the wire message
    /// type, so it names the kind of call and holds no argument.
    McpCall = 31,
    /// One step of a shard migration (ADR 0019). Audit actions 40 to 45; the
    /// numbers below 40 belong to other features. `detail` is the migration's
    /// vault manifest hash. Never a key or a secret.
    MigrationBegin = 40,
    MigrationExport = 41,
    MigrationErase = 42,
    MigrationAbort = 43,
    MigrationReceive = 44,
    MigrationActivate = 45,
    /// A scheduled rotation's tick was refused for a reason only the tick
    /// produces ([`crate::runtime::ScheduleFault`], codes 140 to 144). The
    /// principal is the schedule's administrator. `session_id` holds the first
    /// 16 bytes of SHA-256 over a fixed domain and the schedule id. Audit
    /// actions 46 to 49 belong to other features. A step's own refusal is
    /// audited by the step.
    ScheduleRefused = 50,
    // Audit actions 51 to 53: receipts (ADR 0021).
    /// A retention receipt was ignored, or the acknowledged sequence advanced
    /// (ADR 0011). `detail` binds the event kind and the sequence.
    ReceiptRejected = 51,
    /// The acknowledged sequence advanced on a verified receipt (ADR 0011).
    ReceiptAdvanced = 52,
    /// The trust in acknowledgements, declared at start (ADR 0011). Outcome 1
    /// is the development trust of the shipper's own acknowledgement.
    ReceiptTrust = 53,
    /// The retention alert (10 s without a valid receipt, outcome 0) or the
    /// start of the denial (60 s, outcome 100 + refusal code 22) (ADR 0024).
    /// The principal is 0: no peer caused it. `detail` binds the head and the
    /// acknowledged sequence.
    ReceiptAlert = 54,
    // Audit actions 60 to 63: writer fencing (ADR 0025). 55 to 59 belong to
    // other features (54 is the retention alert).
    /// A step of the writer fencing state machine, or accepted evidence.
    /// `detail` binds the step tag, never a key or a signature.
    FenceStep = 60,
    /// Fencing evidence refused. The outcome is 180 plus the reason.
    FenceRefused = 61,
    /// `unfenced_activation`: a residual dual-writer window opened. Outcome 1.
    /// `detail` is the digest of the exception's end condition.
    UnfencedActivation = 62,
    /// Something carrying the old incarnation was refused after activation.
    OldIncarnationRejected = 63,
    /// A seal migration or KEK rotation committed, or its refusal (ADR 0026).
    /// `detail` is the new vault manifest hash. Audit actions 70 and 71.
    SealMigrate = 70,
    /// The retired seal material was erased after a restore drill (ADR 0026).
    SealRetire = 71,
    // Audit actions 80 and up belong to other features; 110 and up are
    // the deadline gates of ADR 0032.
    /// A `KeySign` refused because the receipt deadline passed (ADR 0032).
    /// Outcome 100 + refusal code 22. `detail` is zeros.
    KeySign = 110,
    /// A `KeySignTyped` refused because the receipt deadline passed
    /// (ADR 0032).
    TypedSign = 111,
    /// The audit signing key rotated while core runs (ADR 0036). The last
    /// record of the old epoch, signed under the old key. Outcome 0, or the
    /// refusal. `detail` is zeros.
    AuditKeyRotate = 112,
    /// The seal service behind the socket did not authenticate: a wrong peer
    /// UID or a key that is not the pinned one (ADR 0038). Outcome 100 + the
    /// refusal's audit code (42). `detail` is zeros. Nothing was sent to it.
    SealServiceRefused = 113,
    /// A release manifest signature (outcome 0), written before the signature
    /// is made, or its refusal (outcome 100 + the `RuntimeRefused` code).
    /// `detail` is the SHA-256 of the manifest bytes (ADR 0040).
    ReleaseManifestSign = 114,
    /// A durable code-signing key was created, imported or deleted (ADR 0040).
    /// `detail` is the SHA-256 of its 65-byte public key. A refusal has zeros.
    SigningKeyChange = 115,
    /// A journal write or fsync failed earlier (ADR 0010). Written when the
    /// journal writes again, before anything is answered. Principal 0, outcome
    /// 100 + refusal code 25. `detail` is zeros.
    JournalFault = 116,
    /// An administrator cleared the blocks of refused `TooManyIncidents`
    /// reports (outcome 0), or was refused (outcome 141 for a caller that is
    /// no administrator, 126 when no block is saved, otherwise 100 plus the
    /// audit refusal code). An allowed record's `detail` is the SHA-256 of
    /// a fixed domain and each cleared latch sequence, scope kind and scope
    /// ID; a refusal has zeros.
    IncidentBlockClear = 117,
    /// The journal passed 75 percent of a bound (ADR 0024, "Journal compaction
    /// and sizing"). One record per episode. Principal 0, outcome 0. `detail`
    /// holds the journal's bytes (8 bytes big endian) and its records (8
    /// bytes big endian), then zeros.
    JournalNearBound = 118,
    /// Core compacted its journal after the records up to the acknowledged
    /// sequence were shipped and verified (ADR 0024). Principal 0, outcome 0.
    /// `detail` holds the bytes and the records before (the first 16 bytes)
    /// and after (the next 16 bytes) the switch, each 8 bytes big endian.
    JournalCompacted = 119,
    /// A sync export (ADR 0041), written before the first sealed frame
    /// leaves, or its refusal. `session_id` is the target store ID and
    /// `detail` binds the target incarnation, the recipient key hash and each
    /// path's name digest, source version and row kind. A list for `--check`
    /// has zeros for `session_id` and the digest of the prefix. Never a value.
    SyncExport = 120,
    /// A sync import committed (ADR 0041), or its refusal. The first 8 bytes
    /// of `session_id` count the per-path records that follow; `detail` binds
    /// each installed or retired path's name digest, source version and kind.
    SyncImport = 121,
    /// One path a sync import installed or retired. `detail` is the name
    /// digest; `session_id` holds the source version (8 bytes big endian) and
    /// the row kind.
    SyncEntry = 122,
}

/// Outcome codes. Values above 100 are refusals with a reason.
pub const OUTCOME_ALLOWED: u16 = 0;
/// Allowed as an explicit development reset: freshness unproven or the old
/// writer unfenced (ADR 0005, ADR 0010). Never produced in a hardened profile.
pub const OUTCOME_ALLOWED_DEVELOPMENT_RESET: u16 = 1;
/// Allowed on a weak path (`weak_path=true`, architecture section 4 and
/// ADR 0008): the plaintext of a static secret went to the consuming peer,
/// which holds a copy local revocation cannot recall (ADR 0012).
pub const OUTCOME_ALLOWED_WEAK_PATH: u16 = 2;
/// Allowed by a quorum of software approvers (ADR 0001). A hardware-backed
/// approval would be a distinct outcome. None exists, so none is claimed.
pub const OUTCOME_ALLOWED_SOFTWARE_APPROVERS: u16 = 3;
/// A crypto-erase journaled but did not finish: the seal revoke was not
/// confirmed or a secret file stayed (ADR 0019). No erase receipt was issued.
pub const OUTCOME_ERASE_INCOMPLETE: u16 = 4;
pub const OUTCOME_DENIED_BASE: u16 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    pub store_id: [u8; 16],
    pub incarnation: u64,
    pub stream_epoch: u64,
    pub sequence: u64,
    pub prev_hash: [u8; 32],
    pub event_id: [u8; 16],
    pub time: u64,
    pub principal_uid: u32,
    pub action: u8,
    pub session_id: [u8; 16],
    pub policy_epoch: u64,
    pub outcome: u16,
    /// A digest the record binds, or zeros. See [`AUDIT_VERSION`].
    pub detail: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedAudit {
    pub bytes: Vec<u8>,
    pub signature: [u8; 64],
}

impl AuditRecord {
    pub fn encode(&self) -> Vec<u8> {
        codec::encode(&codec::array(vec![
            codec::uint(AUDIT_VERSION),
            codec::bytes(&self.store_id),
            codec::uint(self.incarnation),
            codec::uint(self.stream_epoch),
            codec::uint(self.sequence),
            codec::bytes(&self.prev_hash),
            codec::bytes(&self.event_id),
            codec::uint(self.time),
            codec::uint(u64::from(self.principal_uid)),
            codec::uint(u64::from(self.action)),
            codec::bytes(&self.session_id),
            codec::uint(self.policy_epoch),
            codec::uint(u64::from(self.outcome)),
            codec::bytes(&self.detail),
        ]))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let value = codec::decode_canonical(bytes, MAX_AUDIT_BYTES)?;
        let mut f = Fields::new(&value)?;
        if f.u64()? != AUDIT_VERSION {
            return Err(CodecError::Shape);
        }
        let rec = AuditRecord {
            store_id: f.fixed()?,
            incarnation: f.u64()?,
            stream_epoch: f.u64()?,
            sequence: f.u64()?,
            prev_hash: f.fixed()?,
            event_id: f.fixed()?,
            time: f.u64()?,
            principal_uid: f.u32()?,
            action: f.u8()?,
            session_id: f.fixed()?,
            policy_epoch: f.u64()?,
            outcome: u16::try_from(f.u64()?).map_err(|_| CodecError::Shape)?,
            detail: f.fixed()?,
        };
        f.finish()?;
        Ok(rec)
    }
}

impl SignedAudit {
    /// SHA-256 of the record bytes followed by the signature.
    pub fn hash(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(&self.bytes);
        h.update(self.signature);
        h.finalize().into()
    }

    pub fn verify(&self, key: &VerifyingKey) -> bool {
        let Ok(sig) = Signature::from_slice(&self.signature) else {
            return false;
        };
        key.verify(&signed_input(&self.bytes), &sig).is_ok()
    }
}

fn signed_input(record: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(AUDIT_DOMAIN.len() + record.len());
    v.extend_from_slice(AUDIT_DOMAIN);
    v.extend_from_slice(record);
    v
}

/// The genesis reference of a stream epoch: binds the store, incarnation and
/// epoch to the head hash of the previous epoch (zeros for the first).
pub fn genesis_hash(
    store_id: &[u8; 16],
    incarnation: u64,
    epoch: u64,
    prev_head: &[u8; 32],
) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"ccsd-audit-genesis-v1\0");
    h.update(store_id);
    h.update(incarnation.to_le_bytes());
    h.update(epoch.to_le_bytes());
    h.update(prev_head);
    h.finalize().into()
}

/// Signs audit records for one stream epoch.
pub struct AuditSigner {
    key: SigningKey,
}

impl AuditSigner {
    pub fn generate() -> Result<Self, keys::KeyError> {
        Ok(Self {
            key: keys::random_signing_key()?,
        })
    }

    pub fn public_key(&self) -> [u8; 65] {
        keys::public_key(&self.key)
    }

    pub fn sign(&self, record: &AuditRecord) -> SignedAudit {
        let bytes = record.encode();
        let sig: Signature = self.key.sign(&signed_input(&bytes));
        let mut signature = [0u8; 64];
        signature.copy_from_slice(&sig.normalize_s().to_bytes());
        SignedAudit { bytes, signature }
    }
}

pub fn verifying_key(public: &[u8; 65]) -> Option<VerifyingKey> {
    VerifyingKey::from_sec1_bytes(public).ok()
}
