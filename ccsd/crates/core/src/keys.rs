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
//! zeroized when dropped. Keys live in memory only. The sealed store does not
//! exist yet, so a restart loses every key.

// SCOUT(ccsd-key-store-quota-delete-and-durability) EDIT: rewrite the module doc above once keys are sealed at rest
// (they survive a restart) or, if the store stays in memory, keep the sentence and mirror it in ccsd/docs/plan.md.
// Also document the per-UID quota and owner-only delete.
use std::collections::HashMap;
use std::sync::Mutex;

use ccsd_protocol::{KeyId, KEY_ID_LEN, PUBLIC_KEY_LEN, SIGNATURE_LEN, SIGN_DOMAIN};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use zeroize::Zeroizing;

// SCOUT(ccsd-key-store-quota-delete-and-durability) ADD: `pub const MAX_KEYS_PER_UID: usize = <n>;` (n well below
// MAX_KEYS / expected UIDs), so one UID filling its quota leaves room for every other UID.
/// Most keys one daemon holds. Creation fails beyond it.
pub const MAX_KEYS: usize = 4096;

/// Why a key operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    /// No key has this ID.
    Unknown,
    /// The key belongs to a different UID.
    NotOwner,
    /// The system could not supply randomness, or the store is full.
    Unavailable,
    // SCOUT(ccsd-key-store-quota-delete-and-durability) ADD: `QuotaExceeded` variant (this UID holds MAX_KEYS_PER_UID
    // keys), mapped to an ErrorCode in daemon.rs's DaemonOutcomeError::Key match; or reuse Unavailable and say so here.
}

struct Entry {
    owner_uid: u32,
    key: SigningKey,
}

// SCOUT(ccsd-key-store-quota-delete-and-durability) EDIT: either add a sealed backing file (e.g. `path: Option<PathBuf>`
// plus a seal key from crate::seal, written on create/delete, loaded by `KeyStore::open(dir) -> Result<Self, KeyError>`)
// so keys survive a restart, or keep it in memory and state in ccsd/docs/plan.md that identity is not CCSD-backed across a restart.
/// In-memory key store.
#[derive(Default)]
pub struct KeyStore {
    keys: Mutex<HashMap<KeyId, Entry>>,
}

impl KeyStore {
    /// Creates a key owned by `owner_uid`. Returns its ID and public key.
    pub fn create(&self, owner_uid: u32) -> Result<(KeyId, [u8; PUBLIC_KEY_LEN]), KeyError> {
        let key = random_signing_key()?;
        let mut id = [0u8; KEY_ID_LEN];
        getrandom::fill(&mut id).map_err(|_| KeyError::Unavailable)?;
        let public = public_key(&key);
        let mut keys = self.keys.lock().unwrap();
        // SCOUT(ccsd-key-store-quota-delete-and-durability) EDIT: also refuse when
        // `keys.values().filter(|e| e.owner_uid == owner_uid).count() >= MAX_KEYS_PER_UID` (or a per-UID count map),
        // and persist the new entry to the sealed store before returning Ok if keys become durable.
        if keys.len() >= MAX_KEYS || keys.contains_key(&id) {
            return Err(KeyError::Unavailable);
        }
        keys.insert(id, Entry { owner_uid, key });
        Ok((id, public))
    }

    /// Returns the public key of a key owned by `uid`.
    pub fn inspect(&self, uid: u32, id: &KeyId) -> Result<[u8; PUBLIC_KEY_LEN], KeyError> {
        let keys = self.keys.lock().unwrap();
        let entry = owned(&keys, uid, id)?;
        Ok(public_key(&entry.key))
    }

    /// Signs [`SIGN_DOMAIN`] followed by `message` with a key owned by `uid`.
    pub fn sign(
        &self,
        uid: u32,
        id: &KeyId,
        message: &[u8],
    ) -> Result<[u8; SIGNATURE_LEN], KeyError> {
        let keys = self.keys.lock().unwrap();
        let entry = owned(&keys, uid, id)?;
        let mut signed = Vec::with_capacity(SIGN_DOMAIN.len() + message.len());
        signed.extend_from_slice(SIGN_DOMAIN);
        signed.extend_from_slice(message);
        let signature: Signature = entry.key.sign(&signed);
        let mut out = [0u8; SIGNATURE_LEN];
        out.copy_from_slice(&signature.normalize_s().to_bytes());
        Ok(out)
    }

    // SCOUT(ccsd-key-store-quota-delete-and-durability) ADD: `pub fn delete(&self, uid: u32, id: &KeyId) -> Result<(), KeyError>`:
    // check ownership with `owned`, remove the entry (SigningKey zeroizes on drop), and remove it from the sealed store if any.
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
