//! Typed transaction signing and durable nonce management (ADR 0018).
//!
//! `KeySign` proves possession of a key. It is not a way to sign a
//! transaction: its domain differs and nothing checks what the bytes mean.
//! [`TypedSigner::sign`] is the narrow second operation. It signs the exact
//! bytes of one accepted format, under a typed policy, with the same keys
//! ([`KeyStore::sign_with_domain`]), so the private key never leaves
//! [`crate::keys`].
//!
//! Two formats are accepted. [`FORMAT_EVM_TRANSFER_1559`] is an EIP-1559
//! (type 2) native-value transfer with empty calldata, an empty access list and
//! a 20-byte destination, signed by a workload key. Contract creation,
//! calldata and every other transaction are refused
//! ([`TypedSignFault::NotATransfer`]). [`FORMAT_MELT_RELEASE_MANIFEST`] (ADR
//! 0040) is a canonical release manifest ([`crate::release_manifest`]), signed
//! by a durable code-signing key only, under the policy's `release_manifest`
//! object. Its nonce is the manifest `version`, and every signature and every
//! refusal is an audit record ([`ReleaseAudit`]). Every other format is refused
//! ([`TypedSignFault::UnknownFormat`]).
//! The request carries the SHA-256 of the bytes the approver saw
//! (`approved_digest`). Bytes that differ by one bit are refused
//! ([`TypedSignFault::BytesAltered`]) before anything is signed.
//!
//! The request nonce must equal the transaction's own nonce and exceed every
//! nonce the key has used. The nonce and the key's signing count are written
//! to the [`Ledger`] and fsynced before the key signs. A crash after the
//! write loses the signature and burns the nonce, which is safe. A restart
//! reads the ledger back, so a replayed or reused nonce stays refused and the
//! per-key budget stays spent. A ledger that cannot be written refuses the
//! request ([`TypedSignFault::Unavailable`]): no signature without a record.
//!
//! A signature is lasting authority. It stays valid after a lease, an
//! approval or a revocation, and no later local action withdraws it. It is not
//! a revocable lease, and the policy budget is what bounds how many exist.

use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Mutex;

use ccsd_protocol::{
    KeyId, KEY_ID_LEN, RECOVERABLE_SIGNATURE_LEN, SIGNATURE_LEN, TYPED_SIGN_DOMAIN,
};
use sha2::{Digest, Sha256};
use sha3::Keccak256;

use crate::keys::{KeyError, KeyStore};
use crate::release_manifest;

/// An EIP-1559 native-value transfer.
pub const FORMAT_EVM_TRANSFER_1559: u8 = 1;
/// A canonical Melt release manifest (ADR 0040). `melt-web-bundle` has the
/// same constant.
pub const FORMAT_MELT_RELEASE_MANIFEST: u8 = 2;

/// First refusal code of this family, in the `RuntimeRefused` number space.
/// The range runs to `TYPED_SIGN_CODE_BASE + 15`, above the watcher codes
/// (100 to 107).
pub const TYPED_SIGN_CODE_BASE: u16 = 110;

/// Most bytes of one transaction payload. A release manifest's limit is
/// [`release_manifest::MAX_MANIFEST_LEN`].
pub const MAX_PAYLOAD: usize = 4096;

const RECORD_LEN: usize = KEY_ID_LEN + 8 + 8;
const TAG_DOMAIN: &[u8] = b"ccsd-typed-nonce-v1\0";

/// Why a typed signing request was refused. Nothing was signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypedSignFault {
    UnknownFormat,
    /// The payload's SHA-256 is not the approved digest.
    BytesAltered,
    /// The bytes are not a canonical encoding of the format.
    Malformed,
    /// Calldata, contract creation or a non-empty access list.
    NotATransfer,
    ChainNotAllowed,
    DestinationNotAllowed,
    FeeTooHigh,
    ValueTooHigh,
    /// The request nonce is not the transaction's nonce.
    NonceMismatch,
    /// The nonce is not above every nonce this key has used.
    NonceReused,
    /// The key has signed its whole budget.
    BudgetExhausted,
    /// The ledger could not record the nonce, or the audit record of a release
    /// manifest could not be written. No signature was made.
    Unavailable,
    Key(KeyError),
    /// The manifest's environment is not in the policy.
    EnvironmentNotAllowed,
    /// The manifest's name is not in the policy.
    NameNotAllowed,
    /// A code-signing key asked to sign a transaction, or a workload key asked
    /// to sign a release manifest.
    WrongClass,
    /// The runtime refused to sign now (its state, a denial or the audit
    /// deadline). Holds the runtime's own refusal code.
    Runtime(u16),
}

impl TypedSignFault {
    /// The `RuntimeRefused` code.
    pub fn code(&self) -> u16 {
        TYPED_SIGN_CODE_BASE
            + match self {
                Self::Runtime(code) => return *code,
                Self::UnknownFormat => 0,
                Self::BytesAltered => 1,
                Self::Malformed => 2,
                Self::NotATransfer => 3,
                Self::ChainNotAllowed => 4,
                Self::DestinationNotAllowed => 5,
                Self::FeeTooHigh => 6,
                Self::ValueTooHigh => 7,
                Self::NonceMismatch => 8,
                Self::NonceReused => 9,
                Self::BudgetExhausted => 10,
                Self::Unavailable => 11,
                Self::Key(_) => 12,
                Self::EnvironmentNotAllowed => 13,
                Self::NameNotAllowed => 14,
                Self::WrongClass => 15,
            }
    }
}

/// What the typed policy allows. An empty set allows nothing.
#[derive(Debug, Clone, Default)]
pub struct TypedPolicy {
    pub chain_ids: BTreeSet<u64>,
    pub destinations: BTreeSet<[u8; 20]>,
    pub max_fee_per_gas: u64,
    pub max_value: u64,
    /// Most signatures one key makes in its life. Zero allows none.
    pub budget_per_key: u64,
    /// What release manifests may be signed. `None` refuses format 2 as an
    /// unknown format.
    pub release_manifest: Option<ReleaseManifestPolicy>,
}

/// The `release_manifest` object of the typed policy. An empty set allows
/// nothing.
#[derive(Debug, Clone, Default)]
pub struct ReleaseManifestPolicy {
    pub environments: BTreeSet<String>,
    pub names: BTreeSet<String>,
    /// Most manifests one key signs in its life. Zero allows none.
    pub budget_per_key: u64,
}

/// Why [`ReleaseAudit::accepted`] did not record a signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditRefused {
    /// The runtime refuses to sign now, with this refusal code.
    Runtime(u16),
    /// The record could not be written.
    Unwritten,
}

impl From<AuditRefused> for TypedSignFault {
    fn from(r: AuditRefused) -> Self {
        match r {
            AuditRefused::Runtime(code) => Self::Runtime(code),
            AuditRefused::Unwritten => Self::Unavailable,
        }
    }
}

/// The audit side of release manifest signing, implemented by
/// [`crate::runtime::Runtime`]. `manifest` is the SHA-256 of the request's
/// payload.
pub trait ReleaseAudit {
    /// Whether core may sign for `uid` now. Writes nothing.
    fn admit(&self, uid: u32) -> Result<(), AuditRefused>;
    /// Durably records an accepted signature, then runs `sign`, which makes
    /// it. No denial or emergency stop returns between the two. `sign` does
    /// not run when the record is refused, and must not call back into this
    /// trait.
    fn accepted(
        &self,
        uid: u32,
        key: KeyId,
        manifest: [u8; 32],
        sign: &mut dyn FnMut(),
    ) -> Result<(), AuditRefused>;
    /// Records a refusal with its `RuntimeRefused` code. `key` is the
    /// caller's code-signing key when the request named one it owns. The record
    /// is bounded per UID (ADR 0040): past the limit it is counted for a
    /// summary, and the caller still gets its own code. An error replaces the
    /// caller's code: the refusal could not be recorded (ADR 0010).
    fn refused(
        &self,
        uid: u32,
        key: Option<KeyId>,
        code: u16,
        manifest: [u8; 32],
    ) -> Result<(), AuditRefused>;
}

/// The signature of one typed transaction. A P-256 key signs the domain-tagged
/// bytes (the fixture tier). A secp256k1 key signs the chain's own digest,
/// `keccak256(payload)`, and answers `r || s || v` (ADR 0020).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypedSignature {
    P256([u8; SIGNATURE_LEN]),
    Recoverable([u8; RECOVERABLE_SIGNATURE_LEN]),
}

/// A request to sign one transaction.
pub struct TypedRequest<'a> {
    pub key_id: KeyId,
    pub format: u8,
    pub nonce: u64,
    pub approved_digest: [u8; 32],
    pub payload: &'a [u8],
}

/// The durable record of nonces and signing counts, one per key.
pub struct Ledger {
    file: File,
    keys: HashMap<KeyId, (u64, u64)>,
    #[cfg(test)]
    pub(crate) skip_write: bool,
}

fn tag(key: &KeyId, nonce: u64, count: u64) -> [u8; 8] {
    let mut h = Sha256::new();
    h.update(TAG_DOMAIN);
    h.update(key);
    h.update(nonce.to_be_bytes());
    h.update(count.to_be_bytes());
    let d = h.finalize();
    let mut out = [0u8; 8];
    out.copy_from_slice(&d[..8]);
    out
}

impl Ledger {
    /// Opens or creates the ledger at `path` and replays it. A torn last
    /// record from a crash is dropped. Any other damage refuses the file.
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let mut keys: HashMap<KeyId, (u64, u64)> = HashMap::new();
        let whole = bytes.len() / RECORD_LEN;
        let mut good = 0;
        for i in 0..whole {
            let r = &bytes[i * RECORD_LEN..(i + 1) * RECORD_LEN];
            let key: KeyId = r[..KEY_ID_LEN].try_into().unwrap();
            let nonce = u64::from_be_bytes(r[KEY_ID_LEN..KEY_ID_LEN + 8].try_into().unwrap());
            let entry = keys.entry(key).or_insert((0, 0));
            let count = entry.1 + 1;
            if r[KEY_ID_LEN + 8..] != tag(&key, nonce, count) {
                if i + 1 == whole && bytes.len() % RECORD_LEN == 0 {
                    break;
                }
                return Err(io::Error::new(io::ErrorKind::InvalidData, "ledger damaged"));
            }
            *entry = (nonce.max(entry.0), count);
            good = i + 1;
        }
        if good * RECORD_LEN != bytes.len() {
            file.set_len((good * RECORD_LEN) as u64)?;
            file.sync_all()?;
        }
        Ok(Self {
            file,
            keys,
            #[cfg(test)]
            skip_write: false,
        })
    }

    /// Nonces used, as `(highest, count)`, for a key.
    pub fn state(&self, key: &KeyId) -> Option<(u64, u64)> {
        self.keys.get(key).copied()
    }

    fn reserve(&mut self, key: &KeyId, nonce: u64, budget: u64) -> Result<(), TypedSignFault> {
        let (high, count) = self.keys.get(key).copied().unwrap_or((0, 0));
        if count > 0 && nonce <= high {
            return Err(TypedSignFault::NonceReused);
        }
        if count >= budget {
            return Err(TypedSignFault::BudgetExhausted);
        }
        let count = count + 1;
        let mut rec = Vec::with_capacity(RECORD_LEN);
        rec.extend_from_slice(key);
        rec.extend_from_slice(&nonce.to_be_bytes());
        rec.extend_from_slice(&tag(key, nonce, count));
        #[cfg(test)]
        let write = !self.skip_write;
        #[cfg(not(test))]
        let write = true;
        if write {
            use std::io::Seek;
            let appended = self
                .file
                .seek(io::SeekFrom::End(0))
                .and_then(|_| self.file.write_all(&rec))
                .and_then(|_| self.file.sync_all());
            if appended.is_err() {
                return Err(TypedSignFault::Unavailable);
            }
        }
        self.keys.insert(*key, (nonce, count));
        Ok(())
    }
}

/// Signs typed transactions under a policy and a durable ledger.
pub struct TypedSigner {
    policy: TypedPolicy,
    ledger: Mutex<Ledger>,
    #[cfg(test)]
    pub(crate) skip_digest_check: bool,
}

impl TypedSigner {
    pub fn new(policy: TypedPolicy, ledger: Ledger) -> Self {
        Self {
            policy,
            ledger: Mutex::new(ledger),
            #[cfg(test)]
            skip_digest_check: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn ledger_mut(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap()
    }

    /// Checks `req` against the format and the policy, records its nonce, then
    /// signs `TYPED_SIGN_DOMAIN || format || payload` with the key `uid` owns.
    /// With no audit side, a release manifest is never signed.
    pub fn sign(
        &self,
        keys: &KeyStore,
        uid: u32,
        req: &TypedRequest<'_>,
    ) -> Result<TypedSignature, TypedSignFault> {
        self.sign_audited(keys, uid, req, None)
    }

    /// As [`TypedSigner::sign`]. A release manifest (format 2) is signed only
    /// after `audit` recorded it, and each of its refusals is recorded too.
    pub fn sign_audited(
        &self,
        keys: &KeyStore,
        uid: u32,
        req: &TypedRequest<'_>,
        audit: Option<&dyn ReleaseAudit>,
    ) -> Result<TypedSignature, TypedSignFault> {
        match req.format {
            FORMAT_EVM_TRANSFER_1559 => self.sign_transfer(keys, uid, req),
            FORMAT_MELT_RELEASE_MANIFEST => {
                let signed = self.sign_manifest(keys, uid, req, audit);
                if let (Err(fault), Some(audit)) = (&signed, audit) {
                    // The key is named only when the caller owns it.
                    let key = keys
                        .is_code_signing(uid, &req.key_id)
                        .ok()
                        .filter(|owned| *owned)
                        .map(|_| req.key_id);
                    let recorded =
                        audit.refused(uid, key, fault.code(), Sha256::digest(req.payload).into());
                    // `Unavailable` (121) already says no record was made.
                    if *fault != TypedSignFault::Unavailable {
                        recorded?;
                    }
                }
                signed.map(TypedSignature::P256)
            }
            _ => Err(TypedSignFault::UnknownFormat),
        }
    }

    fn check_bytes(&self, req: &TypedRequest<'_>, limit: usize) -> Result<(), TypedSignFault> {
        if req.payload.len() > limit {
            return Err(TypedSignFault::Malformed);
        }
        #[cfg(test)]
        let check_digest = !self.skip_digest_check;
        #[cfg(not(test))]
        let check_digest = true;
        if check_digest && Sha256::digest(req.payload).as_slice() != req.approved_digest {
            return Err(TypedSignFault::BytesAltered);
        }
        Ok(())
    }

    /// Format 2, in the order of ADR 0040: format, size, digest, parse,
    /// policy, nonce, key class and ownership, ledger, audit record, signature.
    fn sign_manifest(
        &self,
        keys: &KeyStore,
        uid: u32,
        req: &TypedRequest<'_>,
        audit: Option<&dyn ReleaseAudit>,
    ) -> Result<[u8; SIGNATURE_LEN], TypedSignFault> {
        let policy = self
            .policy
            .release_manifest
            .as_ref()
            .ok_or(TypedSignFault::UnknownFormat)?;
        self.check_bytes(req, release_manifest::MAX_MANIFEST_LEN)?;
        let manifest =
            release_manifest::parse(req.payload).map_err(|_| TypedSignFault::Malformed)?;
        if !policy.environments.contains(&manifest.environment) {
            return Err(TypedSignFault::EnvironmentNotAllowed);
        }
        if !policy.names.contains(&manifest.name) {
            return Err(TypedSignFault::NameNotAllowed);
        }
        if manifest.version != req.nonce {
            return Err(TypedSignFault::NonceMismatch);
        }
        // Ownership first: a peer cannot burn another peer's versions.
        if !keys
            .is_code_signing(uid, &req.key_id)
            .map_err(TypedSignFault::Key)?
        {
            return Err(TypedSignFault::WrongClass);
        }
        // No audit side, no record, so no signature.
        let audit = audit.ok_or(TypedSignFault::Unavailable)?;
        // A store that may not sign now must not spend the version.
        audit.admit(uid)?;
        self.ledger
            .lock()
            .unwrap()
            .reserve(&req.key_id, req.nonce, policy.budget_per_key)?;
        let mut signature = None;
        audit.accepted(
            uid,
            req.key_id,
            Sha256::digest(req.payload).into(),
            &mut || {
                signature =
                    Some(keys.sign_release_manifest(uid, &req.key_id, req.format, req.payload));
            },
        )?;
        signature
            .ok_or(TypedSignFault::Unavailable)?
            .map_err(TypedSignFault::Key)
    }

    fn sign_transfer(
        &self,
        keys: &KeyStore,
        uid: u32,
        req: &TypedRequest<'_>,
    ) -> Result<TypedSignature, TypedSignFault> {
        self.check_bytes(req, MAX_PAYLOAD)?;
        let tx = parse_transfer(req.payload)?;
        self.check_policy(&tx)?;
        if tx.nonce != req.nonce {
            return Err(TypedSignFault::NonceMismatch);
        }
        // Ownership first: a peer cannot burn another peer's nonces.
        if keys
            .is_code_signing(uid, &req.key_id)
            .map_err(TypedSignFault::Key)?
        {
            return Err(TypedSignFault::WrongClass);
        }
        let secp256k1 = keys
            .is_secp256k1(uid, &req.key_id)
            .map_err(TypedSignFault::Key)?;
        self.ledger
            .lock()
            .unwrap()
            .reserve(&req.key_id, req.nonce, self.policy.budget_per_key)?;
        if secp256k1 {
            // The chain recovers the signer from keccak256 of these exact
            // bytes, so no private domain tag can go in front of them.
            let hash: [u8; 32] = Keccak256::digest(req.payload).into();
            return keys
                .sign_recoverable(uid, &req.key_id, &hash)
                .map(TypedSignature::Recoverable)
                .map_err(TypedSignFault::Key);
        }
        let mut message = Vec::with_capacity(1 + req.payload.len());
        message.push(req.format);
        message.extend_from_slice(req.payload);
        keys.sign_with_domain(uid, &req.key_id, TYPED_SIGN_DOMAIN, &message)
            .map(TypedSignature::P256)
            .map_err(TypedSignFault::Key)
    }

    fn check_policy(&self, tx: &Transfer) -> Result<(), TypedSignFault> {
        let p = &self.policy;
        if !p.chain_ids.contains(&tx.chain_id) {
            return Err(TypedSignFault::ChainNotAllowed);
        }
        if !p.destinations.contains(&tx.to) {
            return Err(TypedSignFault::DestinationNotAllowed);
        }
        if tx.max_fee > p.max_fee_per_gas || tx.max_priority_fee > tx.max_fee {
            return Err(TypedSignFault::FeeTooHigh);
        }
        if tx.value > p.max_value {
            return Err(TypedSignFault::ValueTooHigh);
        }
        Ok(())
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    ledger: std::path::PathBuf,
    chain_ids: Vec<u64>,
    /// 20-byte destinations as 40 hex digits.
    destinations: Vec<String>,
    max_fee_per_gas: u64,
    max_value: u64,
    budget_per_key: u64,
    release_manifest: Option<ReleaseManifestFile>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseManifestFile {
    environments: Vec<String>,
    names: Vec<String>,
    budget_per_key: u64,
}

impl ReleaseManifestFile {
    fn policy(self) -> Result<ReleaseManifestPolicy, String> {
        // A value no manifest can hold is a typing error, refused by name.
        if let Some(bad) = self
            .environments
            .iter()
            .chain(&self.names)
            .find(|v| !release_manifest::is_label(v))
        {
            return Err(format!(
                "release_manifest: {bad:?} is not [a-z0-9-]{{1,63}}"
            ));
        }
        Ok(ReleaseManifestPolicy {
            environments: self.environments.into_iter().collect(),
            names: self.names.into_iter().collect(),
            budget_per_key: self.budget_per_key,
        })
    }
}

impl TypedSigner {
    /// Reads a `--typed-sign` file: the policy and the ledger path.
    pub fn from_file(file: &str) -> Result<Self, String> {
        let text = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
        let f: PolicyFile = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let mut destinations = BTreeSet::new();
        for d in &f.destinations {
            let b = hex::decode(d).map_err(|e| format!("destination {d:?}: {e}"))?;
            let b: [u8; 20] = b
                .try_into()
                .map_err(|_| format!("destination {d:?} is not 20 bytes"))?;
            destinations.insert(b);
        }
        let release_manifest = f
            .release_manifest
            .map(ReleaseManifestFile::policy)
            .transpose()?;
        let ledger = Ledger::open(&f.ledger).map_err(|e| format!("ledger: {e}"))?;
        Ok(Self::new(
            TypedPolicy {
                chain_ids: f.chain_ids.into_iter().collect(),
                destinations,
                max_fee_per_gas: f.max_fee_per_gas,
                max_value: f.max_value,
                budget_per_key: f.budget_per_key,
                release_manifest,
            },
            ledger,
        ))
    }
}

/// The fields of an accepted transfer.
#[derive(Debug, PartialEq, Eq)]
pub struct Transfer {
    pub chain_id: u64,
    pub nonce: u64,
    pub max_priority_fee: u64,
    pub max_fee: u64,
    pub gas_limit: u64,
    pub to: [u8; 20],
    pub value: u64,
}

enum Item<'a> {
    Str(&'a [u8]),
    List(&'a [u8]),
}

/// Reads one canonical RLP item from the front of `b`.
fn item(b: &[u8]) -> Result<(Item<'_>, &[u8]), TypedSignFault> {
    let bad = TypedSignFault::Malformed;
    let (&first, rest) = b.split_first().ok_or(bad)?;
    let (is_list, len, rest) = match first {
        0x00..=0x7f => return Ok((Item::Str(&b[..1]), rest)),
        0x80..=0xb7 => (false, (first - 0x80) as usize, rest),
        0xc0..=0xf7 => (true, (first - 0xc0) as usize, rest),
        _ => {
            let is_list = first >= 0xf8;
            let n = (first - if is_list { 0xf7 } else { 0xb7 }) as usize;
            if n > 2 || rest.len() < n || rest[0] == 0 {
                return Err(bad);
            }
            let len = rest[..n].iter().fold(0usize, |a, &x| (a << 8) | x as usize);
            if len < 56 {
                return Err(bad);
            }
            (is_list, len, &rest[n..])
        }
    };
    if rest.len() < len {
        return Err(bad);
    }
    let (body, rest) = rest.split_at(len);
    if !is_list && len == 1 && body[0] < 0x80 {
        return Err(bad);
    }
    Ok((
        if is_list {
            Item::List(body)
        } else {
            Item::Str(body)
        },
        rest,
    ))
}

fn uint(i: Item<'_>) -> Result<u64, TypedSignFault> {
    match i {
        Item::Str(s) if s.len() <= 8 && s.first() != Some(&0) => {
            Ok(s.iter().fold(0u64, |a, &x| (a << 8) | x as u64))
        }
        _ => Err(TypedSignFault::Malformed),
    }
}

/// Parses `0x02 || rlp([chain_id, nonce, max_priority_fee, max_fee, gas_limit,
/// to, value, data, access_list])` and nothing else.
pub fn parse_transfer(payload: &[u8]) -> Result<Transfer, TypedSignFault> {
    let bad = TypedSignFault::Malformed;
    let (&ty, rlp) = payload.split_first().ok_or(bad)?;
    if ty != 0x02 {
        return Err(bad);
    }
    let (Item::List(mut body), rest) = item(rlp)? else {
        return Err(bad);
    };
    if !rest.is_empty() {
        return Err(bad);
    }
    let mut next = || -> Result<Item<'_>, TypedSignFault> {
        let (i, r) = item(body)?;
        body = r;
        Ok(i)
    };
    let chain_id = uint(next()?)?;
    let nonce = uint(next()?)?;
    let max_priority_fee = uint(next()?)?;
    let max_fee = uint(next()?)?;
    let gas_limit = uint(next()?)?;
    let to = match next()? {
        Item::Str(s) if s.len() == 20 => <[u8; 20]>::try_from(s).unwrap(),
        Item::Str([]) => return Err(TypedSignFault::NotATransfer),
        _ => return Err(bad),
    };
    let value = uint(next()?)?;
    match next()? {
        Item::Str([]) => {}
        Item::Str(_) => return Err(TypedSignFault::NotATransfer),
        _ => return Err(bad),
    }
    match next()? {
        Item::List([]) => {}
        Item::List(_) => return Err(TypedSignFault::NotATransfer),
        _ => return Err(bad),
    }
    if !body.is_empty() {
        return Err(bad);
    }
    Ok(Transfer {
        chain_id,
        nonce,
        max_priority_fee,
        max_fee,
        gas_limit,
        to,
        value,
    })
}

#[cfg(test)]
#[path = "typed_sign_tests.rs"]
mod tests;
