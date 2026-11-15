//! Tier 2 custody: a key sealed to the quorum, never to the software KEK
//! (ADR 0005, ADR 0007).
//!
//! The quorum holds a P-256 key. Core is configured with its PUBLIC half
//! ([`QuorumKey`]). A Tier 2 entry's data key is wrapped to that public key
//! with an ephemeral ECDH, so after the commit core holds nothing that opens
//! the entry: it has no private half and the software KEK is not involved.
//! The entry is labelled with the approver tier of the quorum ([`QuorumKey::
//! approver_tier`], software or hardware) and the label is never hardware for
//! a quorum of software approvers.
//!
//! Envelope: `version(1) || ephemeral public key(65) || nonce(24) ||
//! ciphertext || tag`. The AEAD key is SHA-256 over a domain, the ECDH x
//! coordinate, the ephemeral key and the recipient key. The entry's data AAD
//! authenticates the envelope, so it opens only for its own entry.
//!
//! Not proven here: how the quorum holds the private half. In the software
//! profile it is a key a file or a process holds. No threshold sharing of that
//! key and no hardware module exists.

use p256::elliptic_curve::point::AffineCoordinates;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::{PublicKey, SecretKey};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::*;

const WRAP_DOMAIN: &[u8] = b"ccsd-quorum-wrap-v1\0";
const WRAP_VERSION: u8 = 1;
const PUB_LEN: usize = 65;

/// The quorum's public key and how its approvers hold their keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuorumKey {
    /// SEC1 uncompressed P-256 public key.
    pub public: [u8; PUB_LEN],
    /// 1 software, 2 hardware. A software quorum is never labelled hardware.
    pub approver_tier: u8,
}

impl QuorumKey {
    /// A key that parses as a P-256 point and names a tier, or none.
    pub fn new(public: [u8; PUB_LEN], approver_tier: u8) -> Option<QuorumKey> {
        PublicKey::from_sec1_bytes(&public).ok()?;
        matches!(approver_tier, 1 | 2).then_some(QuorumKey {
            public,
            approver_tier,
        })
    }
}

fn kdf(shared_x: &[u8], eph: &[u8], recipient: &[u8]) -> Zeroizing<[u8; KEY_LEN]> {
    let mut h = Sha256::new();
    h.update(WRAP_DOMAIN);
    h.update(shared_x);
    h.update(eph);
    h.update(recipient);
    Zeroizing::new(h.finalize().into())
}

fn ecdh(secret: &SecretKey, public: &PublicKey) -> Zeroizing<[u8; 32]> {
    let point = (public.to_projective() * *secret.to_nonzero_scalar()).to_affine();
    let mut x = Zeroizing::new([0u8; 32]);
    x.copy_from_slice(point.x().as_slice());
    x
}

fn ephemeral() -> Result<SecretKey, VaultFault> {
    for _ in 0..8 {
        let mut b = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut b[..]).map_err(|_| VaultFault::Seal(SealError::Unavailable))?;
        if let Ok(k) = SecretKey::from_slice(&b[..]) {
            return Ok(k);
        }
    }
    Err(VaultFault::Seal(SealError::Unavailable))
}

/// Wraps `dek` to the quorum key. `aad` is the entry's data AAD.
pub(super) fn wrap(q: &QuorumKey, dek: &[u8; KEY_LEN], aad: &[u8]) -> Result<Vec<u8>, VaultFault> {
    let recipient = PublicKey::from_sec1_bytes(&q.public).map_err(|_| VaultFault::Corrupt)?;
    let eph = ephemeral()?;
    let eph_pub = eph.public_key().to_sec1_point(false);
    let key = kdf(&ecdh(&eph, &recipient)[..], eph_pub.as_bytes(), &q.public);
    let (nonce, ct) = seal::aead_encrypt(&key, aad, dek)?;
    let mut out = Vec::with_capacity(1 + PUB_LEN + nonce.len() + ct.len());
    out.push(WRAP_VERSION);
    out.extend_from_slice(eph_pub.as_bytes());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

impl Vault {
    /// Test-only stand-in for the quorum's unseal ceremony: opens the value of
    /// `version` of `path` with the quorum's private key. Core has no such
    /// call outside tests.
    #[cfg(test)]
    pub(crate) fn open_with_quorum_key(
        &self,
        secret: &SecretKey,
        path: &str,
        version: u64,
    ) -> Option<Vec<u8>> {
        let e = self
            .entries
            .iter()
            .find(|e| e.path == path && e.version == version && e.state.holds_key())?;
        let w = &e.wrapped_dek;
        if w.len() < 1 + PUB_LEN + AEAD_NONCE_LEN || w[0] != WRAP_VERSION {
            return None;
        }
        let eph_pub = &w[1..1 + PUB_LEN];
        let nonce: [u8; AEAD_NONCE_LEN] = w[1 + PUB_LEN..1 + PUB_LEN + AEAD_NONCE_LEN]
            .try_into()
            .ok()?;
        let ct = &w[1 + PUB_LEN + AEAD_NONCE_LEN..];
        let eph = PublicKey::from_sec1_bytes(eph_pub).ok()?;
        let recipient = secret.public_key().to_sec1_point(false);
        let key = kdf(&ecdh(secret, &eph)[..], eph_pub, recipient.as_bytes());
        let aad = e.data_aad(&self.store_id);
        let dek = seal::aead_decrypt(&key, &nonce, &aad, ct).ok()?;
        let dek: [u8; KEY_LEN] = dek.as_slice().try_into().ok()?;
        let v = seal::aead_decrypt(&dek, &e.nonce, &aad, &e.ciphertext).ok()?;
        Some(v.to_vec())
    }
}
