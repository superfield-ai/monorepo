//! The signed bytes, the signer seam, `manifest.sig`, and the trusted public keys.

use std::path::Path;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use ccsd_protocol::TYPED_SIGN_DOMAIN;
use p256::ecdsa::signature::Verifier as _;
use p256::ecdsa::{Signature, VerifyingKey};
use p256::pkcs8::DecodePublicKey as _;
use sha2::{Digest as _, Sha256};

use crate::bundle::{read_bounded, Refusal};
use crate::manifest::lower_hex;

/// CCSD's typed-sign format byte for a Melt release manifest. CCSD's constant of the same name must equal it.
pub const FORMAT_MELT_RELEASE_MANIFEST: u8 = 2;

/// Largest trusted key file read. A P-256 public key in PEM is under 200 bytes.
const MAX_KEY_FILE_LEN: u64 = 4096;

/// What a signer answers for one manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManifestSignature {
    /// ES256: `r || s`, low S.
    pub signature: [u8; 64],
    /// The signing key's public key as the 65-byte uncompressed SEC1 point.
    pub public_key: [u8; 65],
}

/// Why a signer did not sign. [`crate::sign`] hands it back unchanged, so a caller can downcast it.
pub type SignerError = Box<dyn std::error::Error + Send + Sync>;

/// Signs a release manifest with a key this crate never sees.
pub trait ManifestSigner {
    /// Signs `manifest`, the canonical bytes of release `version`.
    ///
    /// The signer receives the manifest only. Its contract, as in CCSD's `KeySignTyped`, is to sign
    /// [`signed_bytes`]: `TYPED_SIGN_DOMAIN`, then [`FORMAT_MELT_RELEASE_MANIFEST`], then the manifest.
    fn sign_manifest(
        &mut self,
        version: u64,
        manifest: &[u8],
    ) -> Result<ManifestSignature, SignerError>;
}

/// The exact bytes the signature covers.
pub fn signed_bytes(manifest: &[u8]) -> Vec<u8> {
    [TYPED_SIGN_DOMAIN, &[FORMAT_MELT_RELEASE_MANIFEST], manifest].concat()
}

/// A key's fingerprint: the first 16 hex digits of the SHA-256 of its 65-byte SEC1 public key.
pub fn fingerprint(public_key: &[u8; 65]) -> String {
    hex(&Sha256::digest(public_key)[..8])
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `signature` is a low-S ES256 signature by `key` over [`signed_bytes`] of `manifest`.
pub(crate) fn verifies(key: &VerifyingKey, manifest: &[u8], signature: &[u8; 64]) -> bool {
    let Ok(signature) = Signature::from_slice(signature) else {
        return false;
    };
    // A high S is the second encoding of one signature. CCSD never makes one, so it is refused.
    signature.normalize_s() == signature && key.verify(&signed_bytes(manifest), &signature).is_ok()
}

/// `manifest.sig`: `es256 <fingerprint> <base64 r||s>` and a newline.
pub(crate) fn signature_line(fingerprint: &str, signature: &[u8; 64]) -> String {
    format!("es256 {fingerprint} {}\n", STANDARD.encode(signature))
}

/// The fingerprint and signature of a `manifest.sig` that is exactly what [`signature_line`] writes.
pub(crate) fn parse_signature_line(bytes: &[u8]) -> Option<(String, [u8; 64])> {
    let line = std::str::from_utf8(bytes).ok()?.strip_suffix('\n')?;
    let (print, encoded) = line.strip_prefix("es256 ")?.split_once(' ')?;
    if !lower_hex(print, 16) {
        return None;
    }
    // The engine refuses a space, a newline, missing padding and non-zero trailing bits.
    let signature = STANDARD.decode(encoded).ok()?.try_into().ok()?;
    Some((print.to_string(), signature))
}

/// A public key the deploy side pins. It is public, not secret.
#[derive(Debug, Clone)]
pub struct TrustedKey {
    pub(crate) key: VerifyingKey,
    fingerprint: String,
}

impl TrustedKey {
    /// Reads a PEM SubjectPublicKeyInfo P-256 public key, the form `ccsd-ctl signing-key public` writes. Any other
    /// file, curve or encoding is refused as [`Refusal::TrustedKey`].
    pub fn read(path: &Path) -> Result<TrustedKey, Refusal> {
        let refused = || Refusal::TrustedKey(path.to_path_buf());
        // A trusted key path may be a link: the operator chose it.
        let bytes = read_bounded(path, MAX_KEY_FILE_LEN, true).map_err(|_| refused())?;
        let pem = std::str::from_utf8(&bytes).map_err(|_| refused())?;
        let key = VerifyingKey::from_public_key_pem(pem).map_err(|_| refused())?;
        let point = key.to_sec1_point(false);
        let public_key: [u8; 65] = point.as_bytes().try_into().map_err(|_| refused())?;
        Ok(TrustedKey {
            fingerprint: fingerprint(&public_key),
            key,
        })
    }

    /// The fingerprint `manifest.sig` names this key by.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}
