//! The owner's recovery key in a first claim, for tests that claim over raw HTTP (`platform/docs/onboarding.md`,
//! "Recovery-key protocol and provisioning"). The claim challenge request names the key's public half as
//! `recovery_public_key`, and the submission carries [`RecoveryKey::proof`] as `recovery_proof`. `sf pair` does the
//! same for tests that claim through the CLI.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use serde_json::Value;

/// A fresh recovery key, held in the test process as the owner would hold it offline.
pub struct RecoveryKey(pub SigningKey);

impl Default for RecoveryKey {
    fn default() -> Self {
        Self::new()
    }
}

impl RecoveryKey {
    pub fn new() -> RecoveryKey {
        RecoveryKey(melt_auth::token::generate_signing_key().expect("a random P-256 key"))
    }

    /// The public key, SEC1 uncompressed and base64url, as Platform names keys.
    pub fn public(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0.verifying_key().to_sec1_point(false).as_bytes())
    }

    /// The fingerprint Platform reports: SHA-256 over the public key, base64url.
    pub fn fingerprint(&self) -> String {
        use sha2::Digest;
        URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(
            self.0.verifying_key().to_sec1_point(false).as_bytes(),
        ))
    }

    /// Sign CCSD's domain followed by a base64url challenge message, low S, as every Platform proof is signed.
    pub fn sign(&self, message_b64: &str) -> String {
        let message = URL_SAFE_NO_PAD
            .decode(message_b64)
            .expect("base64url message");
        let mut signed = melt_cred::ccsd::SIGN_DOMAIN.to_vec();
        signed.extend_from_slice(&message);
        let sig: Signature = self.0.sign(&signed);
        URL_SAFE_NO_PAD.encode(sig.normalize_s().to_bytes())
    }

    /// The `recovery_proof` for a `POST /v1/claims/challenges` answer: this key's signature over the recovery
    /// challenge issued for that claim.
    pub fn proof(&self, challenge: &Value) -> Value {
        let rc = &challenge["recovery_challenge"];
        serde_json::json!({
            "challenge_id": rc["challenge_id"],
            "public_key": self.public(),
            "signature": self.sign(rc["message"].as_str().expect("a recovery challenge message")),
        })
    }
}
