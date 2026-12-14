//! Team approvals (ADR 0001): the signed request, the approver interface, the
//! roster and the bundle verifier. This file holds no runtime state.
//!
//! * The signed request is the 17-field deterministic CBOR array of ADR 0001.
//!   Decoding re-encodes and compares bytes, so any other encoding of the same
//!   value is refused.
//! * An approver signs the SHA-256 of [`DOMAIN`] followed by the request bytes,
//!   hashed once, with ECDSA P-256 as a fixed 64-byte `r || s` in low-S form.
//!   The [`Approver`] trait is the seam: [`SoftwareApprover`] holds its key in
//!   a file under the caller's control, and
//!   [`crate::pkcs11_approver::Pkcs11Approver`] signs inside a PKCS#11 token.
//!   Both report [`ApproverTier::Software`]. The PKCS#11 adapter's tier label
//!   is `pkcs11-software-token`: it is proven against a software token only.
//!   A qualified hardware module would report [`ApproverTier::Hardware`].
//! * A [`Roster`] enrolls M-of-N approvers. Every entry is software today:
//!   a roster that enrolls a hardware entry is refused
//!   ([`ApprovalFault::HardwareUnsupported`]) because no hardware adapter or
//!   qualification exists. A verified bundle therefore always reports
//!   [`ApproverTier::Software`] and never claims hardware.
//! * [`verify_bundle`] counts each approver identity once, refuses mixed
//!   request hashes, unknown or revoked approvers, bad or high-S signatures,
//!   the requester signing its own request, an expired or future-dated
//!   request, and a payload that does not hash to the signed digest.
//!
//! Not proven here: any hardware module, a separate-device ceremony (the test
//! keys are files or software-token slots used by one process on one host
//! UID), and attestation.

use std::path::Path;

use ciborium::Value;
use p256::ecdsa::signature::hazmat::{PrehashSigner, PrehashVerifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::codec::{self, CodecError, Fields};

/// The exact ASCII domain separator of ADR 0001.
pub const DOMAIN: &[u8] = b"CCSD-APPROVAL-v1";
/// Request layout version.
pub const REQUEST_VERSION: u64 = 1;
/// Longest validity of one request (ADR 0001): 10 minutes, no grace.
pub const MAX_VALIDITY_SECS: u64 = 600;
/// Future issuance skew allowed (ADR 0001).
pub const MAX_FUTURE_SKEW_SECS: u64 = 30;
/// Longest target or requester identifier.
pub const MAX_ID_BYTES: usize = 1024;
/// Longest payload a bundle carries.
pub const MAX_APPROVAL_PAYLOAD: usize = 64 * 1024;
/// Most approvers in a roster.
pub const MAX_APPROVERS: usize = 16;
/// Longest bundle on the wire.
pub const MAX_BUNDLE_BYTES: usize = MAX_APPROVAL_PAYLOAD + 8 * 1024 + MAX_APPROVERS * 256;

/// What an approved request authorizes. The numbers are the versioned wire
/// enum. Policy, roster and export execute through `team_ops.rs`. The rotation
/// actions (6, 7 and 9) execute through `rotation_quorum.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ApprovalAction {
    /// Apply the payload as the new team policy.
    PolicyApply = 1,
    /// Apply the payload as the new roster (or the first roster).
    RosterChange = 2,
    /// Tier 2 export ceremony: bound to a recipient key hash.
    Export = 3,
    Read = 4,
    Retier = 5,
    RotationActivate = 6,
    RotationRetire = 7,
    KeyReplace = 8,
    /// Start the rotation job of a Tier 2 secret (ADR 0007).
    RotationStart = 9,
    /// Migrate the vault to another seal backend or rotate its KEK (ADR 0026).
    /// Executes through `seal_migration.rs`.
    SealMigrate = 10,
    /// Erase the retired seal material after a migration (ADR 0029). Executes
    /// through `seal_migration.rs`.
    SealRetire = 11,
    /// Clear the saved blocks of refused `TooManyIncidents` reports
    /// (ADR 0010). Executes through `incident_quorum.rs`.
    IncidentClear = 12,
}

impl ApprovalAction {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::PolicyApply,
            2 => Self::RosterChange,
            3 => Self::Export,
            4 => Self::Read,
            5 => Self::Retier,
            6 => Self::RotationActivate,
            7 => Self::RotationRetire,
            8 => Self::KeyReplace,
            9 => Self::RotationStart,
            10 => Self::SealMigrate,
            11 => Self::SealRetire,
            12 => Self::IncidentClear,
            _ => return None,
        })
    }
}

/// How an approver's key is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ApproverTier {
    /// A key in a file or in memory. No hardware claim.
    Software = 1,
    /// Reserved for a later hardware adapter. Never produced here.
    Hardware = 2,
}

/// Why an approval was refused. The runtime maps each to a unique code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalFault {
    /// Not a canonical request, bundle, roster or envelope.
    Malformed,
    /// The payload does not hash to the signed digest, or is too large.
    PayloadMismatch,
    /// Past `expires_at` or past the monotonic deadline.
    Expired,
    /// Issued more than the allowed skew in the future, or valid for more
    /// than [`MAX_VALIDITY_SECS`].
    BadWindow,
    /// A signature names an approver the roster does not enroll.
    UnknownApprover,
    /// The approver is revoked, or the signed key is not the enrolled key.
    RevokedOrWrongKey,
    /// A signature does not verify, or is not low-S.
    BadSignature,
    /// An envelope signs a different request hash than the bundle's request.
    MixedRequest,
    /// The requester signed its own request.
    SelfApproval,
    /// Fewer distinct valid approvers than the roster's threshold.
    BelowQuorum,
    /// The roster is not valid: threshold, duplicates, keys or size.
    BadRoster,
    /// A roster entry claims hardware. No hardware adapter exists.
    HardwareUnsupported,
    /// The request's roster epoch is not the current one.
    RosterEpochMismatch,
    /// No roster is enrolled.
    NoRoster,
    /// The request, version or state hash is not the current one.
    StalePrecondition,
    /// The operation was already consumed.
    Replayed,
    /// No pending request with this operation ID in this incarnation.
    NotPending,
    /// The action is defined by ADR 0001 but not executed here.
    UnsupportedAction,
    /// The payload is not a team policy or does not fit the current state.
    BadPayload,
    /// A roster change adds or re-keys an approver that did not sign the
    /// request: a new key must prove possession (ADR 0001).
    PossessionMissing,
}

impl ApprovalFault {
    pub const COUNT: u16 = 20;
}

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

/// SHA-256 of `bytes`.
pub fn hash(bytes: &[u8]) -> [u8; 32] {
    sha256(&[bytes])
}

/// The signed request of ADR 0001.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub store_id: [u8; 16],
    pub store_incarnation: u64,
    pub operation_id: [u8; 16],
    pub nonce: [u8; 32],
    pub action: ApprovalAction,
    pub target: String,
    pub target_version: u64,
    pub expected_base_hash: [u8; 32],
    pub payload_hash: [u8; 32],
    pub requester_id: String,
    pub requester_assurance: u8,
    pub policy_epoch: u64,
    pub roster_epoch: u64,
    pub issued_at: u64,
    pub expires_at: u64,
    /// Mandatory for an export, null otherwise.
    pub recipient_key_hash: Option<[u8; 32]>,
}

impl ApprovalRequest {
    pub fn encode(&self) -> Vec<u8> {
        use codec::{array, bytes, uint};
        codec::encode(&array(vec![
            uint(REQUEST_VERSION),
            bytes(&self.store_id),
            uint(self.store_incarnation),
            bytes(&self.operation_id),
            bytes(&self.nonce),
            uint(self.action as u64),
            codec::text(&self.target),
            uint(self.target_version),
            bytes(&self.expected_base_hash),
            bytes(&self.payload_hash),
            codec::text(&self.requester_id),
            uint(u64::from(self.requester_assurance)),
            uint(self.policy_epoch),
            uint(self.roster_epoch),
            uint(self.issued_at),
            uint(self.expires_at),
            match &self.recipient_key_hash {
                Some(h) => bytes(h),
                None => Value::Null,
            },
        ]))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ApprovalFault> {
        let value = codec::decode_canonical(bytes, 4096).map_err(|_| ApprovalFault::Malformed)?;
        Self::from_value(&value).map_err(|_| ApprovalFault::Malformed)
    }

    fn from_value(value: &Value) -> Result<Self, CodecError> {
        let mut f = Fields::new(value)?;
        if f.u64()? != REQUEST_VERSION {
            return Err(CodecError::Shape);
        }
        let store_id = f.fixed()?;
        let store_incarnation = f.u64()?;
        let operation_id = f.fixed()?;
        let nonce = f.fixed()?;
        let action = ApprovalAction::from_u8(f.u8()?).ok_or(CodecError::Shape)?;
        let target = f.text(MAX_ID_BYTES)?.to_string();
        if target.chars().any(char::is_control) {
            return Err(CodecError::Shape);
        }
        let target_version = f.u64()?;
        let expected_base_hash = f.fixed()?;
        let payload_hash = f.fixed()?;
        let requester_id = f.text(MAX_ID_BYTES)?.to_string();
        if requester_id.chars().any(char::is_control) {
            return Err(CodecError::Shape);
        }
        let requester_assurance = f.u8()?;
        let policy_epoch = f.u64()?;
        let roster_epoch = f.u64()?;
        let issued_at = f.u64()?;
        let expires_at = f.u64()?;
        let recipient_key_hash = f.optional(|v| match v {
            Value::Bytes(b) if b.len() == 32 => {
                let mut o = [0u8; 32];
                o.copy_from_slice(b);
                Ok(o)
            }
            _ => Err(CodecError::Shape),
        })?;
        f.finish()?;
        // The recipient is mandatory for an export and null for every other
        // action (ADR 0001).
        if (action == ApprovalAction::Export) != recipient_key_hash.is_some() {
            return Err(CodecError::Shape);
        }
        Ok(ApprovalRequest {
            store_id,
            store_incarnation,
            operation_id,
            nonce,
            action,
            target,
            target_version,
            expected_base_hash,
            payload_hash,
            requester_id,
            requester_assurance,
            policy_epoch,
            roster_epoch,
            issued_at,
            expires_at,
            recipient_key_hash,
        })
    }

    /// SHA-256 of the canonical request bytes.
    pub fn request_hash(&self) -> [u8; 32] {
        hash(&self.encode())
    }

    /// The digest an approver signs: SHA-256 over [`DOMAIN`] then the request
    /// bytes, hashed once.
    pub fn signing_digest(&self) -> [u8; 32] {
        signing_digest(&self.encode())
    }
}

/// SHA-256 of [`DOMAIN`] followed by `request_bytes`.
pub fn signing_digest(request_bytes: &[u8]) -> [u8; 32] {
    sha256(&[DOMAIN, request_bytes])
}

/// The approver interface. [`SoftwareApprover`] and the PKCS#11 adapter
/// implement it. A qualified hardware module is a later implementation.
pub trait Approver {
    /// The enrolled identity of this approver.
    fn approver_id(&self) -> &str;
    /// The SEC1 uncompressed public key.
    fn public_key(&self) -> [u8; 65];
    fn tier(&self) -> ApproverTier;
    /// How the key is held, for a run record: `software` for a key in a file
    /// or in memory, `pkcs11-software-token` for the PKCS#11 adapter. Never
    /// `hardware` unless the tier is [`ApproverTier::Hardware`].
    fn tier_label(&self) -> &'static str {
        match self.tier() {
            ApproverTier::Software => "software",
            ApproverTier::Hardware => "hardware",
        }
    }
    /// Signs a prehashed 32-byte digest as a 64-byte `r || s`, low-S.
    fn sign_digest(&self, digest: &[u8; 32]) -> Result<[u8; 64], ApprovalFault>;

    /// Signs `request` and returns the envelope.
    fn approve(&self, request: &ApprovalRequest) -> Result<ApprovalSig, ApprovalFault> {
        let digest = request.signing_digest();
        Ok(ApprovalSig {
            approver_id: self.approver_id().to_string(),
            key_id: key_id(&self.public_key()),
            request_hash: request.request_hash(),
            signature: self.sign_digest(&digest)?,
        })
    }
}

/// First 8 bytes of SHA-256 of the public key.
pub fn key_id(public_key: &[u8; 65]) -> [u8; 8] {
    let h = hash(public_key);
    let mut o = [0u8; 8];
    o.copy_from_slice(&h[..8]);
    o
}

/// A software approver: a P-256 key a file holds. The file is 64 lowercase hex
/// characters (the 32-byte scalar). The key is zeroized on drop.
pub struct SoftwareApprover {
    id: String,
    key: SigningKey,
}

impl SoftwareApprover {
    pub fn from_key(id: &str, key: SigningKey) -> Self {
        SoftwareApprover {
            id: id.to_string(),
            key,
        }
    }

    /// A new random key.
    pub fn generate(id: &str) -> Result<Self, ApprovalFault> {
        let key = crate::keys::random_signing_key().map_err(|_| ApprovalFault::Malformed)?;
        Ok(Self::from_key(id, key))
    }

    /// Reads the key file.
    pub fn load(id: &str, path: &Path) -> Result<Self, ApprovalFault> {
        use std::os::unix::fs::PermissionsExt;
        // A key another account can read is not a key this approver holds.
        let mode = std::fs::metadata(path)
            .map_err(|_| ApprovalFault::Malformed)?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(ApprovalFault::Malformed);
        }
        let text =
            Zeroizing::new(std::fs::read_to_string(path).map_err(|_| ApprovalFault::Malformed)?);
        let raw = Zeroizing::new(hex::decode(text.trim()).map_err(|_| ApprovalFault::Malformed)?);
        let key = SigningKey::from_slice(raw.as_ref()).map_err(|_| ApprovalFault::Malformed)?;
        Ok(Self::from_key(id, key))
    }

    /// Writes the key file, mode 0600, refusing to overwrite.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let hexed = Zeroizing::new(hex::encode(self.key.to_bytes()));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        let written = f
            .write_all(hexed.as_bytes())
            .and_then(|_| f.write_all(b"\n"))
            .and_then(|_| f.sync_all());
        if written.is_err() {
            drop(f);
            let _ = std::fs::remove_file(path);
        }
        written
    }
}

impl Approver for SoftwareApprover {
    fn approver_id(&self) -> &str {
        &self.id
    }
    fn public_key(&self) -> [u8; 65] {
        crate::keys::public_key(&self.key)
    }
    fn tier(&self) -> ApproverTier {
        ApproverTier::Software
    }
    fn sign_digest(&self, digest: &[u8; 32]) -> Result<[u8; 64], ApprovalFault> {
        let sig: Signature = self
            .key
            .sign_prehash(digest)
            .map_err(|_| ApprovalFault::BadSignature)?;
        let mut o = [0u8; 64];
        o.copy_from_slice(&sig.normalize_s().to_bytes());
        Ok(o)
    }
}

/// One approver's signature over a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalSig {
    pub approver_id: String,
    pub key_id: [u8; 8],
    pub request_hash: [u8; 32],
    pub signature: [u8; 64],
}

impl ApprovalSig {
    /// One envelope as a canonical array, for a file an approver hands back.
    pub fn encode(&self) -> Vec<u8> {
        use codec::{array, bytes};
        codec::encode(&array(vec![
            codec::text(&self.approver_id),
            bytes(&self.key_id),
            bytes(&self.request_hash),
            bytes(&self.signature),
        ]))
    }

    pub fn decode(raw: &[u8]) -> Result<Self, ApprovalFault> {
        let value = codec::decode_canonical(raw, 4096).map_err(|_| ApprovalFault::Malformed)?;
        let parse = || -> Result<ApprovalSig, CodecError> {
            let mut f = Fields::new(&value)?;
            let s = ApprovalSig {
                approver_id: f.text(MAX_ID_BYTES)?.to_string(),
                key_id: f.fixed()?,
                request_hash: f.fixed()?,
                signature: f.fixed()?,
            };
            f.finish()?;
            Ok(s)
        };
        parse().map_err(|_| ApprovalFault::Malformed)
    }
}

/// A request, its payload and the signatures collected for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    pub request: Vec<u8>,
    pub payload: Vec<u8>,
    pub sigs: Vec<ApprovalSig>,
}

impl Bundle {
    pub fn encode(&self) -> Vec<u8> {
        use codec::{array, bytes, uint};
        codec::encode(&array(vec![
            uint(1),
            bytes(&self.request),
            bytes(&self.payload),
            array(
                self.sigs
                    .iter()
                    .map(|s| {
                        array(vec![
                            codec::text(&s.approver_id),
                            bytes(&s.key_id),
                            bytes(&s.request_hash),
                            bytes(&s.signature),
                        ])
                    })
                    .collect(),
            ),
        ]))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ApprovalFault> {
        let value = codec::decode_canonical(bytes, MAX_BUNDLE_BYTES)
            .map_err(|_| ApprovalFault::Malformed)?;
        let parse = || -> Result<Bundle, CodecError> {
            let mut f = Fields::new(&value)?;
            if f.u64()? != 1 {
                return Err(CodecError::Shape);
            }
            let request = f.blob(4096)?.to_vec();
            let payload = f.blob(MAX_APPROVAL_PAYLOAD)?.to_vec();
            let mut list = f.array(MAX_APPROVERS * 2)?;
            f.finish()?;
            let mut sigs = Vec::new();
            while list.remaining() > 0 {
                let mut e = list.array(4)?;
                sigs.push(ApprovalSig {
                    approver_id: e.text(MAX_ID_BYTES)?.to_string(),
                    key_id: e.fixed()?,
                    request_hash: e.fixed()?,
                    signature: e.fixed()?,
                });
                e.finish()?;
            }
            Ok(Bundle {
                request,
                payload,
                sigs,
            })
        };
        parse().map_err(|_| ApprovalFault::Malformed)
    }
}

/// One enrolled approver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterEntry {
    pub id: String,
    pub public_key: [u8; 65],
    pub tier: ApproverTier,
    pub revoked: bool,
}

/// The enrolled approvers and the threshold (ADR 0001).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roster {
    pub store_id: [u8; 16],
    pub epoch: u64,
    pub threshold: u8,
    /// Sorted by `id`, ids distinct, public keys distinct.
    pub entries: Vec<RosterEntry>,
}

impl Roster {
    /// Checks `2 <= M <= active <= N`, distinct ids and keys, valid points,
    /// and software tier only.
    pub fn validate(&self) -> Result<(), ApprovalFault> {
        let n = self.entries.len();
        let active = self.entries.iter().filter(|e| !e.revoked).count();
        if self.epoch == 0
            || n > MAX_APPROVERS
            || self.threshold < 2
            || usize::from(self.threshold) > active
        {
            return Err(ApprovalFault::BadRoster);
        }
        for (i, e) in self.entries.iter().enumerate() {
            if e.tier == ApproverTier::Hardware {
                return Err(ApprovalFault::HardwareUnsupported);
            }
            if e.id.is_empty() || e.id.len() > MAX_ID_BYTES || e.id.chars().any(char::is_control) {
                return Err(ApprovalFault::BadRoster);
            }
            if VerifyingKey::from_sec1_bytes(&e.public_key).is_err() {
                return Err(ApprovalFault::BadRoster);
            }
            for o in &self.entries[..i] {
                if o.id >= e.id || o.public_key == e.public_key {
                    return Err(ApprovalFault::BadRoster);
                }
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Vec<u8> {
        use codec::{array, bytes, uint};
        codec::encode(&array(vec![
            uint(1),
            bytes(&self.store_id),
            uint(self.epoch),
            uint(u64::from(self.threshold)),
            array(
                self.entries
                    .iter()
                    .map(|e| {
                        array(vec![
                            codec::text(&e.id),
                            bytes(&e.public_key),
                            uint(e.tier as u64),
                            uint(u64::from(e.revoked)),
                        ])
                    })
                    .collect(),
            ),
        ]))
    }

    /// Canonical-or-refused, then validated.
    pub fn decode(bytes: &[u8]) -> Result<Self, ApprovalFault> {
        let value = codec::decode_canonical(bytes, MAX_APPROVAL_PAYLOAD)
            .map_err(|_| ApprovalFault::Malformed)?;
        let parse = || -> Result<Result<Roster, ApprovalFault>, CodecError> {
            let mut f = Fields::new(&value)?;
            if f.u64()? != 1 {
                return Err(CodecError::Shape);
            }
            let store_id = f.fixed()?;
            let epoch = f.u64()?;
            let threshold = f.u8()?;
            let mut list = f.array(MAX_APPROVERS)?;
            f.finish()?;
            let mut entries = Vec::new();
            while list.remaining() > 0 {
                let mut e = list.array(4)?;
                let id = e.text(MAX_ID_BYTES)?.to_string();
                let public_key = e.fixed()?;
                let tier = match e.u8()? {
                    1 => ApproverTier::Software,
                    2 => ApproverTier::Hardware,
                    _ => return Err(CodecError::Shape),
                };
                let revoked = match e.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(CodecError::Shape),
                };
                e.finish()?;
                entries.push(RosterEntry {
                    id,
                    public_key,
                    tier,
                    revoked,
                });
            }
            let r = Roster {
                store_id,
                epoch,
                threshold,
                entries,
            };
            Ok(r.validate().map(|_| r))
        };
        parse().map_err(|_| ApprovalFault::Malformed)?
    }

    pub fn hash(&self) -> [u8; 32] {
        hash(&self.encode())
    }

    fn entry(&self, id: &str) -> Option<&RosterEntry> {
        self.entries.iter().find(|e| e.id == id)
    }
}

/// What a verified bundle proves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub request: ApprovalRequest,
    pub request_hash: [u8; 32],
    /// Distinct approvers whose signatures verified, sorted.
    pub signers: Vec<String>,
    /// Approvers only the proof roster enrolls (a roster change's new keys):
    /// their signatures prove possession and never count toward quorum.
    pub proven: Vec<String>,
    /// Always software today: it never claims hardware.
    pub tier: ApproverTier,
}

/// Verification options. `defeat_quorum` exists for the defeat run of the
/// missing-share test and is set only under the `test-defeat-approval-quorum`
/// feature.
#[derive(Debug, Clone, Copy, Default)]
pub struct VerifyOptions<'a> {
    #[cfg(test)]
    pub defeat_quorum: bool,
    /// The roster a roster change proposes. A signer it enrolls with its own
    /// key and the current roster does not is a possession proof.
    pub proof_roster: Option<&'a Roster>,
    /// The first roster: `roster` is the proposed roster, the request names
    /// roster epoch 0 and every active approver must sign.
    pub bootstrap: bool,
}

/// Verifies `bundle` against `roster` at wall-clock `now` (UTC seconds).
pub fn verify_bundle(
    bundle: &Bundle,
    roster: &Roster,
    now: u64,
    opts: VerifyOptions<'_>,
) -> Result<Verified, ApprovalFault> {
    roster.validate()?;
    let request = ApprovalRequest::decode(&bundle.request)?;
    if request.store_id != roster.store_id {
        return Err(ApprovalFault::Malformed);
    }
    if hash(&bundle.payload) != request.payload_hash {
        return Err(ApprovalFault::PayloadMismatch);
    }
    check_window(&request, now)?;
    let want_epoch = if opts.bootstrap { 0 } else { roster.epoch };
    if request.roster_epoch != want_epoch {
        return Err(ApprovalFault::RosterEpochMismatch);
    }
    let request_hash = hash(&bundle.request);
    let digest = signing_digest(&bundle.request);
    let mut signers: Vec<String> = Vec::new();
    let mut proven: Vec<String> = Vec::new();
    for s in &bundle.sigs {
        if s.request_hash != request_hash {
            return Err(ApprovalFault::MixedRequest);
        }
        let current = roster.entry(&s.approver_id);
        let proof = opts
            .proof_roster
            .and_then(|p| p.entry(&s.approver_id))
            .filter(|e| !e.revoked && key_id(&e.public_key) == s.key_id);
        let (entry, is_proof) = match current {
            Some(e) if !e.revoked && key_id(&e.public_key) == s.key_id => (e, false),
            Some(_) if proof.is_none() => return Err(ApprovalFault::RevokedOrWrongKey),
            _ => match proof {
                Some(e) => (e, true),
                None => return Err(ApprovalFault::UnknownApprover),
            },
        };
        if s.approver_id == request.requester_id {
            return Err(ApprovalFault::SelfApproval);
        }
        let vk = VerifyingKey::from_sec1_bytes(&entry.public_key)
            .map_err(|_| ApprovalFault::BadRoster)?;
        let sig = Signature::from_slice(&s.signature).map_err(|_| ApprovalFault::BadSignature)?;
        if sig.normalize_s() != sig {
            return Err(ApprovalFault::BadSignature);
        }
        vk.verify_prehash(&digest, &sig)
            .map_err(|_| ApprovalFault::BadSignature)?;
        let list = if is_proof { &mut proven } else { &mut signers };
        if !list.contains(&s.approver_id) {
            list.push(s.approver_id.clone());
        }
    }
    signers.sort();
    proven.sort();
    #[cfg(test)]
    let defeat = opts.defeat_quorum;
    #[cfg(not(test))]
    let defeat = false;
    let needed = if defeat {
        1
    } else if opts.bootstrap {
        roster.entries.iter().filter(|e| !e.revoked).count()
    } else {
        usize::from(roster.threshold)
    };
    if signers.len() < needed {
        return Err(ApprovalFault::BelowQuorum);
    }
    Ok(Verified {
        request,
        request_hash,
        signers,
        proven,
        tier: ApproverTier::Software,
    })
}

/// The time window of ADR 0001: at most [`MAX_VALIDITY_SECS`], at most
/// [`MAX_FUTURE_SKEW_SECS`] in the future, no grace after expiry.
pub fn check_window(request: &ApprovalRequest, now: u64) -> Result<(), ApprovalFault> {
    if request.expires_at <= request.issued_at
        || request.expires_at - request.issued_at > MAX_VALIDITY_SECS
    {
        return Err(ApprovalFault::BadWindow);
    }
    if request.issued_at > now.saturating_add(MAX_FUTURE_SKEW_SECS) {
        return Err(ApprovalFault::BadWindow);
    }
    if now >= request.expires_at {
        return Err(ApprovalFault::Expired);
    }
    Ok(())
}

/// `s` with every control character escaped, so a request cannot move the
/// cursor or forge a line in an approver's terminal.
fn printable(s: &str) -> String {
    s.chars()
        .flat_map(|c| {
            if c.is_control() {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

/// What an approver sees before signing: every security-relevant field, one
/// per line. The approver CLI prints it. It verifies the payload hash first.
pub fn render_request(request: &ApprovalRequest, payload: &[u8]) -> Result<String, ApprovalFault> {
    if hash(payload) != request.payload_hash {
        return Err(ApprovalFault::PayloadMismatch);
    }
    let mut s = String::new();
    let mut line = |k: &str, v: String| {
        s.push_str(k);
        s.push_str(": ");
        s.push_str(&v);
        s.push('\n');
    };
    line("action", format!("{:?}", request.action));
    line("target", printable(&request.target));
    line("target_version", request.target_version.to_string());
    line(
        "expected_base_hash",
        hex::encode(request.expected_base_hash),
    );
    line("payload_hash", hex::encode(request.payload_hash));
    line("payload_bytes", payload.len().to_string());
    line("requester", printable(&request.requester_id));
    line(
        "requester_assurance",
        request.requester_assurance.to_string(),
    );
    line("store_id", hex::encode(request.store_id));
    line("store_incarnation", request.store_incarnation.to_string());
    line("operation_id", hex::encode(request.operation_id));
    line("policy_epoch", request.policy_epoch.to_string());
    line("roster_epoch", request.roster_epoch.to_string());
    line("issued_at", request.issued_at.to_string());
    line("expires_at", request.expires_at.to_string());
    line(
        "recipient_key_hash",
        request
            .recipient_key_hash
            .map_or("none".to_string(), hex::encode),
    );
    Ok(s)
}

#[cfg(test)]
mod export_golden_tests {
    use super::*;

    fn export_request(payload: &[u8], target: &str, version: u64) -> ApprovalRequest {
        ApprovalRequest {
            store_id: [1; 16],
            store_incarnation: 2,
            operation_id: [3; 16],
            nonce: [4; 32],
            action: ApprovalAction::Export,
            target: target.into(),
            target_version: version,
            expected_base_hash: [5; 32],
            payload_hash: hash(payload),
            requester_id: "uid:1000".into(),
            requester_assurance: 0,
            policy_epoch: 6,
            roster_epoch: 7,
            issued_at: 8,
            expires_at: 9,
            recipient_key_hash: Some([10; 32]),
        }
    }

    /// The single-path Export with an empty payload keeps the bytes it had
    /// before the sync export existed (ADR 0041). The golden is the encoding
    /// at the base commit of that feature.
    #[test]
    fn the_single_path_export_with_an_empty_payload_keeps_its_bytes() {
        let r = export_request(&[], "/app/db/password", 3);
        assert_eq!(hex::encode(r.encode()), SINGLE_PATH_GOLDEN);
        assert_eq!(ApprovalRequest::decode(&r.encode()).unwrap(), r);
    }

    /// A sync Export: the prefix as target, version 0, and the hash of the
    /// canonical (target store, incarnation, path and version list) payload.
    #[test]
    fn the_sync_export_request_and_payload_have_golden_encodings() {
        let payload = crate::runtime::sync_approval_payload(
            &[11; 16],
            4,
            &[("/x/staging/a".into(), 1), ("/x/staging/b".into(), 2)],
        );
        assert_eq!(hex::encode(&payload), SYNC_PAYLOAD_GOLDEN);
        let r = export_request(&payload, "/x/staging", 0);
        assert_eq!(hex::encode(r.encode()), SYNC_REQUEST_GOLDEN);
        let (store, inc, rows) = crate::runtime::decode_sync_approval_payload(&payload).unwrap();
        assert_eq!((store, inc, rows.len()), ([11; 16], 4, 2));
        // A payload that is not canonical, or names an invalid path, does not
        // decode.
        let mut bad = payload.clone();
        bad.push(0);
        assert!(crate::runtime::decode_sync_approval_payload(&bad).is_none());
        let bad = crate::runtime::sync_approval_payload(&[11; 16], 4, &[("x y".into(), 1)]);
        assert!(crate::runtime::decode_sync_approval_payload(&bad).is_none());
    }

    const SINGLE_PATH_GOLDEN: &str = "910150010101010101010101010101010101010250030303030303030303030303030303035820040404040404040404040404040404040404040404040404040404040404040403702f6170702f64622f70617373776f726403582005050505050505050505050505050505050505050505050505050505050505055820e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855687569643a31303030000607080958200a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
    const SYNC_PAYLOAD_GOLDEN: &str = "83500b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0482826c2f782f73746167696e672f6101826c2f782f73746167696e672f6202";
    const SYNC_REQUEST_GOLDEN: &str = "9101500101010101010101010101010101010102500303030303030303030303030303030358200404040404040404040404040404040404040404040404040404040404040404036a2f782f73746167696e670058200505050505050505050505050505050505050505050505050505050505050505582027a27b54f97339aec74497c2e065fa285efbaec4f5ba6cfcfbcc52bd2c7b6174687569643a31303030000607080958200a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
}
