//! Durable code-signing keys (ADR 0040): the key's name, its vault path, its
//! stable key ID, the one accepted import encoding and the public key file.
//!
//! A code-signing key is a P-256 key an administrator makes inside core or
//! imports. Its 32-byte private scalar is a Tier 1 vault entry at
//! `/ccsd/signing-keys/NAME`, owned by the UID that may sign with it, and no
//! release path opens that entry. Core loads it into
//! [`crate::keys::KeyStore`] at start. The calls and their checks are
//! [`crate::runtime::Runtime`]'s (`signing_key_ops.rs`). No error, log line,
//! audit record or reply here holds a key byte.

use p256::pkcs8::{EncodePublicKey, LineEnding, ObjectIdentifier, PrivateKeyInfoRef};
use sha2::{Digest, Sha256};

use ccsd_protocol::{KeyId, KEY_ID_LEN, PUBLIC_KEY_LEN};

/// The only custody tier a code-signing key has today.
pub const TIER: u8 = 1;
/// Longest accepted PKCS#8 DER. A P-256 key is under 200 bytes.
pub const MAX_PKCS8_LEN: usize = 4096;

const ID_DOMAIN: &[u8] = b"ccsd-signing-key-id-v1\0";
const EC_PUBLIC_KEY: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.2.1");
const PRIME256V1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.3.1.7");
const SECP256K1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.132.0.10");
const ED25519: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.101.112");

/// Why a code-signing key call was refused. The `Debug` name is the refusal
/// reason on the wire, so each names what is wrong. None holds key bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningKeyFault {
    /// The name is not `[a-z0-9-]{1,63}`.
    BadName,
    /// The owner is root.
    RootOwner,
    /// Tier 2 needs a signing ceremony, which CCSD does not have.
    Tier2SigningCeremonyMissing,
    /// A code-signing key is a Tier 1 key.
    UnsupportedTier,
    /// The name already holds a key.
    NameTaken,
    /// This private key is already held under another name.
    KeyAlreadyHeld,
    NoSuchKey,
    /// An import of a secp256k1 key.
    Secp256k1KeyRefused,
    /// An import of an Ed25519 key.
    Ed25519KeyRefused,
    /// An import of any other algorithm or curve.
    NotAP256Key,
    /// The bytes are not one PKCS#8 DER private key.
    MalformedPkcs8Der,
}

/// The vault path of the key `name`.
pub fn vault_path(name: &str) -> Result<String, SigningKeyFault> {
    if !crate::release_manifest::is_label(name) {
        return Err(SigningKeyFault::BadName);
    }
    Ok(format!("{}{name}", crate::vault::SIGNING_KEY_PREFIX))
}

/// The key's ID, derived from its public key. It is the same after every
/// restart, and the same private key imported again after a delete keeps its
/// ID, so the nonce ledger still holds every version it signed.
pub fn key_id(public: &[u8; PUBLIC_KEY_LEN]) -> KeyId {
    let mut h = Sha256::new();
    h.update(ID_DOMAIN);
    h.update(public);
    let mut id = [0u8; KEY_ID_LEN];
    id.copy_from_slice(&h.finalize()[..KEY_ID_LEN]);
    id
}

/// Reads one PKCS#8 DER P-256 private key. Every other algorithm, curve and
/// encoding is refused by name.
pub(crate) fn parse_pkcs8(der: &[u8]) -> Result<p256::ecdsa::SigningKey, SigningKeyFault> {
    use SigningKeyFault as F;
    if der.len() > MAX_PKCS8_LEN {
        return Err(F::MalformedPkcs8Der);
    }
    let info = PrivateKeyInfoRef::try_from(der).map_err(|_| F::MalformedPkcs8Der)?;
    let (algorithm, curve) = info.algorithm.oids().map_err(|_| F::MalformedPkcs8Der)?;
    match (algorithm, curve) {
        (EC_PUBLIC_KEY, Some(PRIME256V1)) => {}
        (EC_PUBLIC_KEY, Some(SECP256K1)) => return Err(F::Secp256k1KeyRefused),
        (ED25519, _) => return Err(F::Ed25519KeyRefused),
        _ => return Err(F::NotAP256Key),
    }
    // The secret key is zeroized on drop.
    let secret = p256::SecretKey::try_from(info).map_err(|_| F::MalformedPkcs8Der)?;
    Ok(p256::ecdsa::SigningKey::from(secret))
}

/// The public key as a PEM SubjectPublicKeyInfo file's text.
pub fn public_key_pem(public: &[u8; PUBLIC_KEY_LEN]) -> Option<String> {
    p256::PublicKey::from_sec1_bytes(public)
        .ok()?
        .to_public_key_pem(LineEnding::LF)
        .ok()
}
