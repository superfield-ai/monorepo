//! ECDSA P-256 keys for proof of possession.
//!
//! The signing profile is the one `ccsd/docs/adr/0001-approval-protocol.md`
//! sets for hardware compatibility: ECDSA over P-256 with SHA-256 (JOSE
//! `ES256`), a fixed 64-byte `r || s` signature normalized to low S, and a
//! public key as the 65-byte uncompressed SEC1 point. Platform's agent
//! discovery contract and `melt-auth` expect the same encoding.
//!
//! The store creates keys, signs with them, and describes them. A key belongs
//! to the UID of the peer that created it, and only that UID may use it. The
//! private key stays inside this module: no method returns it, and it is
//! zeroized when dropped. Keys live in memory only, and that is the decision
//! (ADR 0036): a restart loses every key, a workload makes a new one, and
//! identity is not CCSD-backed across a restart. Each UID may hold [`MAX_KEYS_PER_UID`] keys, so one UID
//! cannot exhaust the store. The owner may delete a key.
//!
//! One exception, the durable code-signing key (ADR 0040,
//! `ccsd/docs/adr/0040-durable-code-signing-keys-and-release-manifest.md`,
//! which amends ADR 0036 section 2 for this class only). An administrator
//! makes or imports it ([`crate::signing_keys`]), its private key is a Tier 1
//! vault entry, and core loads it here at start under a key ID that is the same
//! after every restart. It signs release manifests only
//! ([`KeyStore::sign_release_manifest`]): never proof of possession, never a
//! transaction, and its owner cannot delete it. A workload key never signs a
//! release manifest. It does not count against the per-UID quota.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ccsd_protocol::{
    KeyId, KEY_ID_LEN, PUBLIC_KEY_LEN, RECOVERABLE_SIGNATURE_LEN, SIGNATURE_LEN, SIGN_DOMAIN,
    TYPED_SIGN_DOMAIN,
};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use zeroize::Zeroizing;

/// Most keys one daemon holds. Creation fails beyond it.
pub const MAX_KEYS: usize = 4096;

/// Most keys one UID holds. It is far below [`MAX_KEYS`], so one UID that
/// fills its quota leaves room for every other UID.
pub const MAX_KEYS_PER_UID: usize = 64;

/// Why a key operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    /// No key has this ID.
    Unknown,
    /// The key belongs to a different UID.
    NotOwner,
    /// The system could not supply randomness, or the store is full.
    Unavailable,
    /// This UID already holds [`MAX_KEYS_PER_UID`] keys. Delete one first.
    QuotaExceeded,
    /// The key is of the other curve than the operation needs (ADR 0020).
    WrongKind,
    /// A code-signing key asked to do a workload key's operation, or the
    /// reverse (ADR 0040).
    WrongClass,
}

/// The private key of one entry. P-256 serves proof of possession and the
/// fixture-tier typed signing. secp256k1 serves typed signing a real chain
/// accepts (ADR 0020) and never `KeySign`.
enum Secret {
    P256(SigningKey),
    Secp256k1(k256::ecdsa::SigningKey),
}

struct Entry {
    owner_uid: u32,
    key: Secret,
    /// The name of a durable code-signing key (ADR 0040), `None` for a
    /// workload key.
    code_signing: Option<String>,
}

/// In-memory key store.
#[derive(Default)]
pub struct KeyStore {
    /// Shared with the handles [`KeyStore::share`] gives out.
    keys: Arc<Mutex<HashMap<KeyId, Entry>>>,
    /// Test-only: a delete keeps the key, the defeat run of ADR 0036.
    #[cfg(feature = "test-defeat-keep-workload-key")]
    keep_deleted: std::sync::atomic::AtomicBool,
}

impl KeyStore {
    /// Creates a key owned by `owner_uid`. Returns its ID and public key.
    pub fn create(&self, owner_uid: u32) -> Result<(KeyId, [u8; PUBLIC_KEY_LEN]), KeyError> {
        self.create_secret(owner_uid, false)
    }

    /// Creates a secp256k1 key owned by `owner_uid` (ADR 0020). The public key
    /// is the 65-byte uncompressed point, whose Keccak-256 gives the address.
    pub fn create_secp256k1(
        &self,
        owner_uid: u32,
    ) -> Result<(KeyId, [u8; PUBLIC_KEY_LEN]), KeyError> {
        self.create_secret(owner_uid, true)
    }

    fn create_secret(
        &self,
        owner_uid: u32,
        secp256k1: bool,
    ) -> Result<(KeyId, [u8; PUBLIC_KEY_LEN]), KeyError> {
        let key = if secp256k1 {
            Secret::Secp256k1(random_k256_key()?)
        } else {
            Secret::P256(random_signing_key()?)
        };
        let mut id = [0u8; KEY_ID_LEN];
        getrandom::fill(&mut id).map_err(|_| KeyError::Unavailable)?;
        let public = secret_public(&key);
        let mut keys = self.keys.lock().unwrap();
        let held = keys
            .values()
            .filter(|e| e.owner_uid == owner_uid && e.code_signing.is_none())
            .count();
        if held >= MAX_KEYS_PER_UID {
            return Err(KeyError::QuotaExceeded);
        }
        if keys.len() >= MAX_KEYS || keys.contains_key(&id) {
            return Err(KeyError::Unavailable);
        }
        keys.insert(
            id,
            Entry {
                owner_uid,
                key,
                code_signing: None,
            },
        );
        Ok((id, public))
    }

    /// Loads a durable code-signing key under its stable `id` (ADR 0040). Only
    /// [`crate::signing_keys`] calls it, after core made, imported or unsealed
    /// the key. Loading the same name again replaces it. An `id` held by any
    /// other key is refused.
    pub(crate) fn load_code_signing(
        &self,
        id: KeyId,
        owner_uid: u32,
        name: &str,
        key: SigningKey,
    ) -> Result<[u8; PUBLIC_KEY_LEN], KeyError> {
        let public = public_key(&key);
        let mut keys = self.keys.lock().unwrap();
        if keys
            .get(&id)
            .is_some_and(|e| e.code_signing.as_deref() != Some(name))
        {
            return Err(KeyError::Unavailable);
        }
        keys.insert(
            id,
            Entry {
                owner_uid,
                key: Secret::P256(key),
                code_signing: Some(name.to_string()),
            },
        );
        Ok(public)
    }

    /// A second handle on the same keys. The runtime keeps one for each store
    /// it loaded code-signing keys into, so a crypto-erase can unload them.
    pub(crate) fn share(&self) -> KeyStore {
        KeyStore {
            keys: Arc::clone(&self.keys),
            #[cfg(feature = "test-defeat-keep-workload-key")]
            keep_deleted: Default::default(),
        }
    }

    /// Whether `other` is a handle on the same keys.
    pub(crate) fn same_keys(&self, other: &KeyStore) -> bool {
        Arc::ptr_eq(&self.keys, &other.keys)
    }

    /// Drops every code-signing key. Each private key is zeroized on drop.
    /// Workload keys stay.
    pub(crate) fn unload_all_code_signing(&self) {
        self.keys
            .lock()
            .unwrap()
            .retain(|_, e| e.code_signing.is_none());
    }

    /// Whether any key is held under `id`.
    pub(crate) fn holds(&self, id: &KeyId) -> bool {
        self.keys.lock().unwrap().contains_key(id)
    }

    /// The ID and public key of the loaded code-signing key `name`.
    pub(crate) fn code_signing_key(&self, name: &str) -> Option<(KeyId, [u8; PUBLIC_KEY_LEN])> {
        let keys = self.keys.lock().unwrap();
        keys.iter()
            .find(|(_, e)| e.code_signing.as_deref() == Some(name))
            .map(|(id, e)| (*id, secret_public(&e.key)))
    }

    /// Drops the code-signing key `name`. The private key is zeroized on drop.
    pub(crate) fn unload_code_signing(&self, name: &str) {
        self.keys
            .lock()
            .unwrap()
            .retain(|_, e| e.code_signing.as_deref() != Some(name));
    }

    /// Whether `id`, a key owned by `uid`, is a code-signing key.
    pub fn is_code_signing(&self, uid: u32, id: &KeyId) -> Result<bool, KeyError> {
        let keys = self.keys.lock().unwrap();
        Ok(owned(&keys, uid, id)?.code_signing.is_some())
    }

    /// Returns the public key of a key owned by `uid`.
    pub fn inspect(&self, uid: u32, id: &KeyId) -> Result<[u8; PUBLIC_KEY_LEN], KeyError> {
        let keys = self.keys.lock().unwrap();
        let entry = owned(&keys, uid, id)?;
        Ok(secret_public(&entry.key))
    }

    /// Signs [`SIGN_DOMAIN`] followed by `message` with a key owned by `uid`.
    pub fn sign(
        &self,
        uid: u32,
        id: &KeyId,
        message: &[u8],
    ) -> Result<[u8; SIGNATURE_LEN], KeyError> {
        self.sign_with_domain(uid, id, SIGN_DOMAIN, message)
    }

    /// Signs `domain` followed by `message` with a workload key owned by
    /// `uid`. `KeySign` uses [`SIGN_DOMAIN`] and typed transaction signing
    /// ([`crate::typed_sign`]) uses a different domain, so neither signature
    /// verifies as the other. A code-signing key is refused: its one operation
    /// is [`KeyStore::sign_release_manifest`].
    pub fn sign_with_domain(
        &self,
        uid: u32,
        id: &KeyId,
        domain: &[u8],
        message: &[u8],
    ) -> Result<[u8; SIGNATURE_LEN], KeyError> {
        let keys = self.keys.lock().unwrap();
        let entry = owned(&keys, uid, id)?;
        if entry.code_signing.is_some() {
            return Err(KeyError::WrongClass);
        }
        let mut signed = Vec::with_capacity(domain.len() + message.len());
        signed.extend_from_slice(domain);
        signed.extend_from_slice(message);
        let Secret::P256(key) = &entry.key else {
            return Err(KeyError::WrongKind);
        };
        Ok(sign_p256(key, &signed))
    }

    /// Signs `TYPED_SIGN_DOMAIN || format || manifest` with a code-signing key
    /// owned by `uid` (ADR 0040). The caller ([`crate::typed_sign`]) already
    /// parsed the manifest, ran policy, reserved the version and journaled the
    /// audit record.
    pub(crate) fn sign_release_manifest(
        &self,
        uid: u32,
        id: &KeyId,
        format: u8,
        manifest: &[u8],
    ) -> Result<[u8; SIGNATURE_LEN], KeyError> {
        let keys = self.keys.lock().unwrap();
        let entry = owned(&keys, uid, id)?;
        if entry.code_signing.is_none() {
            return Err(KeyError::WrongClass);
        }
        let Secret::P256(key) = &entry.key else {
            return Err(KeyError::WrongKind);
        };
        let signed = [TYPED_SIGN_DOMAIN, &[format], manifest].concat();
        Ok(sign_p256(key, &signed))
    }

    /// Signs the 32-byte `hash` with a secp256k1 key owned by `uid` and
    /// returns `r || s || v`: low S, `v` the recovery id (0 or 1). The caller
    /// computed `hash` (Keccak-256 of the exact transaction) and policy already
    /// ran, so this is the private-key operation for the typed path only.
    pub fn sign_recoverable(
        &self,
        uid: u32,
        id: &KeyId,
        hash: &[u8; 32],
    ) -> Result<[u8; RECOVERABLE_SIGNATURE_LEN], KeyError> {
        let keys = self.keys.lock().unwrap();
        let entry = owned(&keys, uid, id)?;
        let Secret::Secp256k1(key) = &entry.key else {
            return Err(KeyError::WrongKind);
        };
        let (sig, rec) = key.sign_prehash_recoverable(hash);
        let mut out = [0u8; RECOVERABLE_SIGNATURE_LEN];
        out[..64].copy_from_slice(&sig.to_bytes());
        out[64] = rec.to_byte();
        Ok(out)
    }

    /// Whether `id` names a secp256k1 key owned by `uid`.
    pub fn is_secp256k1(&self, uid: u32, id: &KeyId) -> Result<bool, KeyError> {
        let keys = self.keys.lock().unwrap();
        Ok(matches!(owned(&keys, uid, id)?.key, Secret::Secp256k1(_)))
    }

    /// Deletes a workload key owned by `uid`. The private key is zeroized on
    /// drop. A code-signing key is refused: only an administrator deletes it.
    pub fn delete(&self, uid: u32, id: &KeyId) -> Result<(), KeyError> {
        let mut keys = self.keys.lock().unwrap();
        if owned(&keys, uid, id)?.code_signing.is_some() {
            return Err(KeyError::WrongClass);
        }
        #[cfg(feature = "test-defeat-keep-workload-key")]
        if self.keep_deleted.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        keys.remove(id);
        Ok(())
    }

    /// Test-only: from now on `delete` answers Ok and keeps the key, so a
    /// retired workload key stays usable (the defeat run of ADR 0036).
    #[cfg(feature = "test-defeat-keep-workload-key")]
    pub fn defeat_keep_deleted_keys(&self) {
        self.keep_deleted
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// ES256 over `signed`, as `r || s` with low S.
fn sign_p256(key: &SigningKey, signed: &[u8]) -> [u8; SIGNATURE_LEN] {
    let signature: Signature = key.sign(signed);
    let mut out = [0u8; SIGNATURE_LEN];
    out.copy_from_slice(&signature.normalize_s().to_bytes());
    out
}

/// A random private key from the OS. A random 32-byte string is a valid P-256
/// scalar with probability just under one, so retry until one is.
pub(crate) fn random_signing_key() -> Result<SigningKey, KeyError> {
    loop {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(seed.as_mut()).map_err(|_| KeyError::Unavailable)?;
        if let Ok(key) = SigningKey::from_slice(seed.as_ref()) {
            return Ok(key);
        }
    }
}

/// A random secp256k1 key from the OS. Retry until the scalar is in range.
fn random_k256_key() -> Result<k256::ecdsa::SigningKey, KeyError> {
    loop {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(seed.as_mut()).map_err(|_| KeyError::Unavailable)?;
        if let Ok(key) = k256::ecdsa::SigningKey::from_slice(seed.as_ref()) {
            return Ok(key);
        }
    }
}

fn secret_public(secret: &Secret) -> [u8; PUBLIC_KEY_LEN] {
    match secret {
        Secret::P256(key) => public_key(key),
        Secret::Secp256k1(key) => {
            let point = key.verifying_key().to_sec1_point(false);
            let mut out = [0u8; PUBLIC_KEY_LEN];
            out.copy_from_slice(point.as_bytes());
            out
        }
    }
}

/// The uncompressed SEC1 encoding of `key`'s public point.
pub(crate) fn public_key(key: &SigningKey) -> [u8; PUBLIC_KEY_LEN] {
    let point = key.verifying_key().to_sec1_point(false);
    let mut out = [0u8; PUBLIC_KEY_LEN];
    out.copy_from_slice(point.as_bytes());
    out
}

fn owned<'a>(keys: &'a HashMap<KeyId, Entry>, uid: u32, id: &KeyId) -> Result<&'a Entry, KeyError> {
    let entry = keys.get(id).ok_or(KeyError::Unknown)?;
    if entry.owner_uid != uid {
        return Err(KeyError::NotOwner);
    }
    Ok(entry)
}
