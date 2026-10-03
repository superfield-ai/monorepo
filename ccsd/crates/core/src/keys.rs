//! Ed25519 keys for proof of possession.
//!
//! The store creates keys, signs with them, and describes them. A key belongs
//! to the UID of the peer that created it, and only that UID may use it. The
//! private key stays inside this module: no method returns it, and it is
//! zeroized when dropped. Keys live in memory only. The sealed store does not
//! exist yet, so a restart loses every key.

use std::collections::HashMap;
use std::sync::Mutex;

use credd_protocol::{KeyId, KEY_ID_LEN, PUBLIC_KEY_LEN, SIGNATURE_LEN, SIGN_DOMAIN};
use ed25519_dalek::{Signer, SigningKey};
use zeroize::Zeroizing;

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
}

struct Entry {
    owner_uid: u32,
    key: SigningKey,
}

/// In-memory key store.
#[derive(Default)]
pub struct KeyStore {
    keys: Mutex<HashMap<KeyId, Entry>>,
}

impl KeyStore {
    /// Creates a key owned by `owner_uid`. Returns its ID and public key.
    pub fn create(&self, owner_uid: u32) -> Result<(KeyId, [u8; PUBLIC_KEY_LEN]), KeyError> {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(seed.as_mut()).map_err(|_| KeyError::Unavailable)?;
        let mut id = [0u8; KEY_ID_LEN];
        getrandom::fill(&mut id).map_err(|_| KeyError::Unavailable)?;
        let key = SigningKey::from_bytes(&seed);
        let public = key.verifying_key().to_bytes();
        let mut keys = self.keys.lock().unwrap();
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
        Ok(entry.key.verifying_key().to_bytes())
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
        Ok(entry.key.sign(&signed).to_bytes())
    }
}

fn owned<'a>(keys: &'a HashMap<KeyId, Entry>, uid: u32, id: &KeyId) -> Result<&'a Entry, KeyError> {
    let entry = keys.get(id).ok_or(KeyError::Unknown)?;
    if entry.owner_uid != uid {
        return Err(KeyError::NotOwner);
    }
    Ok(entry)
}
