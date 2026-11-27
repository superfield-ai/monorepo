//! The KMS core: envelope encryption with per-key derivation, key versions, rotation, and a short-lived key cache.
//! Blueprint: DATA-P-002, DATA-P-007, DATA-D-005, IMPL-DATA-RS-011/013/027/028, DATA-C-016.
//!
//! Master keys are 32 bytes, one per version. A data key for `(key_id, version)` is derived with
//! HKDF-SHA256 from that version's master key, so each entity type has its own key and one compromised
//! type key does not open another (DATA-T-007). Ciphertext is AES-256-GCM.
//!
//! Envelope: `base64url(version: 4 bytes big-endian ‖ nonce: 12 bytes ‖ ciphertext ‖ tag: 16 bytes)`, no padding.
//! The `key_id` and a caller `context` (for example the entity id and field name) are authenticated data.
//! A ciphertext moved to another type, entity, or field fails to decrypt.

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hkdf::Hkdf;
use melt_core::Redacted;
use sha2::Sha256;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const HEADER_LEN: usize = 4 + NONCE_LEN;
/// Blueprint DATA-P-007: data keys are cached in memory for at most five minutes.
pub const MAX_CACHE_TTL: Duration = Duration::from_secs(300);
/// The most data keys held in the cache at once.
pub const MAX_CACHED_KEYS: usize = 1024;
const INFO_PREFIX: &str = "melt-kms-v1|";

#[derive(Debug, PartialEq, Eq)]
pub enum KmsError {
    /// The envelope names a key version this KMS does not hold.
    UnknownKeyVersion(u32),
    /// Malformed envelope, wrong key id or context, or tampered data. The cause is not distinguished on purpose.
    DecryptFailed,
    BadEnvelope,
    /// The random source failed.
    Random,
    /// Encryption failed. Nothing was written.
    EncryptFailed,
    /// The data key could not be derived or the cipher could not be set up.
    Derive,
    NoKeys,
    DuplicateVersion(u32),
    /// A new master key must have a higher version than every existing one.
    VersionNotIncreasing(u32),
    /// A chunk index past the content's last chunk, or a chunk of the wrong length (`chunk`).
    BadChunk,
}

impl fmt::Display for KmsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KmsError::UnknownKeyVersion(v) => write!(f, "unknown key version {v}"),
            KmsError::DecryptFailed => write!(f, "decryption failed"),
            KmsError::BadEnvelope => write!(f, "malformed envelope"),
            KmsError::Random => write!(f, "random source failed"),
            KmsError::EncryptFailed => write!(f, "encryption failed"),
            KmsError::Derive => write!(f, "could not derive the data key"),
            KmsError::NoKeys => write!(f, "no master keys"),
            KmsError::DuplicateVersion(v) => write!(f, "duplicate key version {v}"),
            KmsError::VersionNotIncreasing(v) => write!(
                f,
                "key version {v} must be higher than all existing versions"
            ),
            KmsError::BadChunk => write!(f, "chunk index or length does not fit the content"),
        }
    }
}

impl std::error::Error for KmsError {}

type MasterKey = Redacted<Zeroizing<[u8; KEY_LEN]>>;

struct Cached {
    key: Zeroizing<[u8; KEY_LEN]>,
    fetched: Instant,
}

pub struct Kms {
    masters: Mutex<BTreeMap<u32, MasterKey>>,
    cache: Mutex<HashMap<(String, u32), Cached>>,
    ttl: Duration,
}

impl fmt::Debug for Kms {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let versions: Vec<u32> = self
            .masters
            .lock()
            .map(|m| m.keys().copied().collect())
            .unwrap_or_default();
        f.debug_struct("Kms")
            .field("versions", &versions)
            .field("keys", &"[redacted]")
            .finish()
    }
}

fn random<const N: usize>() -> Result<[u8; N], KmsError> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|_| KmsError::Random)?;
    Ok(b)
}

fn aad(key_id: &str, context: &str) -> Vec<u8> {
    // Length-prefix each part so ("ab","c") and ("a","bc") differ.
    let mut v = Vec::with_capacity(key_id.len() + context.len() + 8);
    v.extend_from_slice(&(key_id.len() as u32).to_be_bytes());
    v.extend_from_slice(key_id.as_bytes());
    v.extend_from_slice(&(context.len() as u32).to_be_bytes());
    v.extend_from_slice(context.as_bytes());
    v
}

impl Kms {
    /// `masters` maps version to key. The highest version encrypts. All versions decrypt.
    pub fn new(masters: Vec<(u32, [u8; KEY_LEN])>) -> Result<Kms, KmsError> {
        if masters.is_empty() {
            return Err(KmsError::NoKeys);
        }
        let mut map = BTreeMap::new();
        for (v, k) in masters {
            if map.insert(v, Redacted::new(Zeroizing::new(k))).is_some() {
                return Err(KmsError::DuplicateVersion(v));
            }
        }
        Ok(Kms {
            masters: Mutex::new(map),
            cache: Mutex::new(HashMap::new()),
            ttl: MAX_CACHE_TTL,
        })
    }

    /// Shorten the key cache lifetime. Values above five minutes are clamped.
    pub fn with_cache_ttl(mut self, ttl: Duration) -> Kms {
        self.ttl = ttl.min(MAX_CACHE_TTL);
        self
    }

    pub fn current_version(&self) -> u32 {
        *self
            .masters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .next_back()
            .expect("at least one key")
    }

    /// Every master key version this KMS holds, lowest first. Never a key.
    pub fn versions(&self) -> Vec<u32> {
        self.masters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .copied()
            .collect()
    }

    /// Add a master key with a higher version. Older versions stay readable, so old ciphertext still opens.
    pub fn rotate(&self, version: u32, key: [u8; KEY_LEN]) -> Result<(), KmsError> {
        let mut m = self.masters.lock().unwrap_or_else(|p| p.into_inner());
        if m.keys().next_back().is_some_and(|&top| version <= top) {
            return Err(KmsError::VersionNotIncreasing(version));
        }
        m.insert(version, Redacted::new(Zeroizing::new(key)));
        Ok(())
    }

    fn data_key(&self, key_id: &str, version: u32) -> Result<Zeroizing<[u8; KEY_LEN]>, KmsError> {
        let now = Instant::now();
        {
            let mut c = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            c.retain(|_, v| now.duration_since(v.fetched) < self.ttl);
            if let Some(hit) = c.get(&(key_id.to_string(), version)) {
                return Ok(hit.key.clone());
            }
        }
        let masters = self.masters.lock().unwrap_or_else(|p| p.into_inner());
        let master = masters
            .get(&version)
            .ok_or(KmsError::UnknownKeyVersion(version))?;
        let hk = Hkdf::<Sha256>::new(None, master.expose().as_ref());
        let mut out = Zeroizing::new([0u8; KEY_LEN]);
        hk.expand(format!("{INFO_PREFIX}{key_id}").as_bytes(), out.as_mut())
            .map_err(|_| KmsError::Derive)?;
        drop(masters);
        if !self.ttl.is_zero() {
            let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            // The cache is bounded in size as well as in time: drop the oldest key when it is full.
            if cache.len() >= MAX_CACHED_KEYS {
                if let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, c)| c.fetched)
                    .map(|(k, _)| k.clone())
                {
                    cache.remove(&oldest);
                }
            }
            cache.insert(
                (key_id.to_string(), version),
                Cached {
                    key: out.clone(),
                    fetched: now,
                },
            );
        }
        Ok(out)
    }

    /// Drop every cached data key now.
    pub fn purge_cache(&self) {
        self.cache.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }

    pub fn cached_keys(&self) -> usize {
        self.cache.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn encrypt(
        &self,
        key_id: &str,
        context: &str,
        plaintext: &[u8],
    ) -> Result<String, KmsError> {
        self.encrypt_with_nonce(key_id, context, plaintext, random::<NONCE_LEN>()?)
    }

    /// Fixed nonce for known-answer tests only. Never call with a reused nonce in production code.
    pub(crate) fn encrypt_with_nonce(
        &self,
        key_id: &str,
        context: &str,
        plaintext: &[u8],
        nonce: [u8; NONCE_LEN],
    ) -> Result<String, KmsError> {
        let version = self.current_version();
        let key = self.data_key(key_id, version)?;
        let cipher = Aes256Gcm::new_from_slice(key.as_ref()).map_err(|_| KmsError::Derive)?;
        let ct = cipher
            .encrypt(
                &Nonce::try_from(&nonce[..]).map_err(|_| KmsError::Derive)?,
                Payload {
                    msg: plaintext,
                    aad: &aad(key_id, context),
                },
            )
            .map_err(|_| KmsError::EncryptFailed)?;
        let mut out = Vec::with_capacity(HEADER_LEN + ct.len());
        out.extend_from_slice(&version.to_be_bytes());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        Ok(URL_SAFE_NO_PAD.encode(out))
    }

    /// The key version an envelope was written with, without decrypting it. The version is an unauthenticated header:
    /// it says which master key to try, and a wrong one fails to decrypt like any other tampering.
    pub fn version_of(envelope: &str) -> Result<u32, KmsError> {
        let raw = URL_SAFE_NO_PAD
            .decode(envelope)
            .map_err(|_| KmsError::BadEnvelope)?;
        if raw.len() < HEADER_LEN + TAG_LEN {
            return Err(KmsError::BadEnvelope);
        }
        Ok(u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]))
    }

    pub fn decrypt(
        &self,
        key_id: &str,
        context: &str,
        envelope: &str,
    ) -> Result<Zeroizing<Vec<u8>>, KmsError> {
        let raw = URL_SAFE_NO_PAD
            .decode(envelope)
            .map_err(|_| KmsError::BadEnvelope)?;
        if raw.len() < HEADER_LEN + TAG_LEN {
            return Err(KmsError::BadEnvelope);
        }
        let version = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let key = self.data_key(key_id, version)?;
        let cipher = Aes256Gcm::new_from_slice(key.as_ref()).map_err(|_| KmsError::Derive)?;
        let nonce = Nonce::try_from(&raw[4..HEADER_LEN]).map_err(|_| KmsError::BadEnvelope)?;
        cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: &raw[HEADER_LEN..],
                    aad: &aad(key_id, context),
                },
            )
            .map(Zeroizing::new)
            .map_err(|_| KmsError::DecryptFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn kms() -> Kms {
        Kms::new(vec![(1, [7u8; KEY_LEN])]).unwrap()
    }

    #[test]
    fn round_trip() {
        let k = kms();
        let env = k.encrypt("customer", "id-1/ssn", b"123-45-6789").unwrap();
        assert!(!env.contains("123-45"));
        assert_eq!(
            k.decrypt("customer", "id-1/ssn", &env).unwrap().as_slice(),
            b"123-45-6789"
        );
        assert_eq!(Kms::version_of(&env), Ok(1));
    }

    #[test]
    fn envelope_layout() {
        let raw = URL_SAFE_NO_PAD
            .decode(kms().encrypt("t", "c", b"hello").unwrap())
            .unwrap();
        assert_eq!(raw.len(), 4 + 12 + 5 + 16);
        assert_eq!(&raw[..4], &1u32.to_be_bytes());
    }

    #[test]
    fn empty_plaintext_works() {
        let k = kms();
        let env = k.encrypt("t", "c", b"").unwrap();
        assert!(k.decrypt("t", "c", &env).unwrap().is_empty());
    }

    #[test]
    fn wrong_type_context_or_tampering_fails_the_same_way() {
        let k = kms();
        let env = k.encrypt("customer", "id-1/ssn", b"secret").unwrap();
        assert_eq!(
            k.decrypt("person", "id-1/ssn", &env).unwrap_err(),
            KmsError::DecryptFailed,
            "other type's key"
        );
        assert_eq!(
            k.decrypt("customer", "id-2/ssn", &env).unwrap_err(),
            KmsError::DecryptFailed,
            "moved to another entity"
        );
        assert_eq!(
            k.decrypt("customer", "id-1/name", &env).unwrap_err(),
            KmsError::DecryptFailed,
            "moved to another field"
        );
        let mut raw = URL_SAFE_NO_PAD.decode(&env).unwrap();
        for i in [4, HEADER_LEN, raw.len() - 1] {
            let saved = raw[i];
            raw[i] ^= 1;
            assert_eq!(
                k.decrypt("customer", "id-1/ssn", &URL_SAFE_NO_PAD.encode(&raw))
                    .unwrap_err(),
                KmsError::DecryptFailed,
                "flip at {i}"
            );
            raw[i] = saved;
        }
    }

    #[test]
    fn context_boundaries_are_unambiguous() {
        let k = kms();
        let env = k.encrypt("ab", "c", b"x").unwrap();
        assert!(k.decrypt("a", "bc", &env).is_err());
    }

    #[test]
    fn malformed_envelopes_are_rejected() {
        let k = kms();
        for bad in ["", "!!!", "AAAA", &URL_SAFE_NO_PAD.encode([0u8; 31])] {
            assert_eq!(
                k.decrypt("t", "c", bad).unwrap_err(),
                KmsError::BadEnvelope,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn nonces_are_unique() {
        let k = kms();
        let mut seen = HashSet::new();
        for _ in 0..5000 {
            let raw = URL_SAFE_NO_PAD
                .decode(k.encrypt("t", "c", b"same").unwrap())
                .unwrap();
            assert!(seen.insert(raw[4..HEADER_LEN].to_vec()), "nonce repeated");
        }
    }

    #[test]
    fn rotation_keeps_old_data_readable_and_new_writes_use_the_new_key() {
        let k = kms();
        let old = k.encrypt("t", "c", b"before").unwrap();
        k.rotate(2, [9u8; KEY_LEN]).unwrap();
        assert_eq!(k.current_version(), 2);
        let new = k.encrypt("t", "c", b"after").unwrap();
        assert_eq!(
            (Kms::version_of(&old), Kms::version_of(&new)),
            (Ok(1), Ok(2))
        );
        assert_eq!(k.decrypt("t", "c", &old).unwrap().as_slice(), b"before");
        assert_eq!(k.decrypt("t", "c", &new).unwrap().as_slice(), b"after");
        assert_eq!(
            k.rotate(2, [1; KEY_LEN]),
            Err(KmsError::VersionNotIncreasing(2))
        );
        assert_eq!(
            k.rotate(1, [1; KEY_LEN]),
            Err(KmsError::VersionNotIncreasing(1))
        );
    }

    #[test]
    fn a_kms_without_the_old_version_cannot_read_old_data() {
        let old = kms().encrypt("t", "c", b"x").unwrap();
        let only_new = Kms::new(vec![(2, [9u8; KEY_LEN])]).unwrap();
        assert_eq!(
            only_new.decrypt("t", "c", &old).unwrap_err(),
            KmsError::UnknownKeyVersion(1)
        );
    }

    #[test]
    fn different_master_keys_do_not_interoperate() {
        let env = kms().encrypt("t", "c", b"x").unwrap();
        let other = Kms::new(vec![(1, [8u8; KEY_LEN])]).unwrap();
        assert_eq!(
            other.decrypt("t", "c", &env).unwrap_err(),
            KmsError::DecryptFailed
        );
    }

    #[test]
    fn constructor_checks() {
        assert_eq!(Kms::new(vec![]).unwrap_err(), KmsError::NoKeys);
        assert_eq!(
            Kms::new(vec![(1, [0; 32]), (1, [1; 32])]).unwrap_err(),
            KmsError::DuplicateVersion(1)
        );
    }

    #[test]
    fn cache_expires_and_is_bounded() {
        let k = kms().with_cache_ttl(Duration::from_millis(60));
        k.encrypt("a", "c", b"x").unwrap();
        k.encrypt("b", "c", b"x").unwrap();
        assert_eq!(k.cached_keys(), 2);
        std::thread::sleep(Duration::from_millis(90));
        k.encrypt("c", "c", b"x").unwrap();
        assert_eq!(k.cached_keys(), 1, "expired keys are evicted");
        k.purge_cache();
        assert_eq!(k.cached_keys(), 0);
        assert_eq!(
            kms().with_cache_ttl(Duration::from_secs(3600)).ttl,
            MAX_CACHE_TTL,
            "ttl is clamped to five minutes"
        );
    }

    #[test]
    fn the_cache_has_a_size_cap_and_drops_the_oldest_key() {
        let k = kms();
        for i in 0..(MAX_CACHED_KEYS + 50) {
            k.encrypt(&format!("type-{i}"), "c", b"x").unwrap();
        }
        assert_eq!(k.cached_keys(), MAX_CACHED_KEYS);
        // Everything still decrypts: an evicted key is just derived again.
        let env = k.encrypt("type-0", "c", b"again").unwrap();
        assert_eq!(k.decrypt("type-0", "c", &env).unwrap().as_slice(), b"again");
    }

    #[test]
    fn a_flipped_version_header_fails_like_other_tampering_when_the_version_exists() {
        let k = kms();
        k.rotate(2, [9u8; KEY_LEN]).unwrap();
        // An envelope written under version 2, with the header flipped to the other real version, fails as tampering.
        let env = k.encrypt("customer", "id-1/ssn", b"secret").unwrap();
        let mut raw = URL_SAFE_NO_PAD.decode(&env).unwrap();
        assert_eq!(&raw[..4], &2u32.to_be_bytes());
        raw[3] = 1;
        assert_eq!(
            k.decrypt("customer", "id-1/ssn", &URL_SAFE_NO_PAD.encode(&raw)),
            Err(KmsError::DecryptFailed)
        );
        // A version this KMS does not hold is reported as such, which is what an operator needs during a rotation.
        raw[3] = 77;
        assert_eq!(
            k.decrypt("customer", "id-1/ssn", &URL_SAFE_NO_PAD.encode(&raw)),
            Err(KmsError::UnknownKeyVersion(77))
        );
    }

    #[test]
    fn zero_cache_lifetime_keeps_no_derived_keys() {
        let k = kms().with_cache_ttl(Duration::ZERO);
        k.encrypt("a", "c", b"x").unwrap();
        assert_eq!(k.cached_keys(), 0);
    }

    #[test]
    fn debug_never_shows_keys() {
        let k = Kms::new(vec![(1, [0xAB; KEY_LEN])]).unwrap();
        let text = format!("{k:?}");
        assert!(
            !text.contains("171") && !text.to_lowercase().contains("ab, ab"),
            "{text}"
        );
        assert!(text.contains("redacted"));
    }

    #[test]
    fn known_answer_pins_the_construction() {
        // Guards the HKDF info string, AAD layout, and envelope format against accidental change.
        // The expected value was computed independently with Python `cryptography` (HKDF-SHA256, AES-256-GCM).
        let k = Kms::new(vec![(1, [1u8; KEY_LEN])]).unwrap();
        let env = k
            .encrypt_with_nonce("customer", "e/f", b"pin me", [2u8; NONCE_LEN])
            .unwrap();
        assert_eq!(
            env, KNOWN_ENVELOPE,
            "envelope format or derivation changed: {env}"
        );
        assert_eq!(
            k.decrypt("customer", "e/f", KNOWN_ENVELOPE)
                .unwrap()
                .as_slice(),
            b"pin me"
        );
    }

    const KNOWN_ENVELOPE: &str = "AAAAAQICAgICAgICAgICAlpN6XbIrUNBykvj1mxMSErC6vKHUaU";
}
