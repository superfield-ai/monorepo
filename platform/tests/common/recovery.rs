//! The one way a test makes a first claim over HTTP (`platform/docs/onboarding.md`, "Recovery-key protocol and
//! provisioning"). [`claim`] and [`claim_with`] run the whole protocol: a fresh agent key, a fresh recovery key
//! named as `recovery_public_key`, and both proofs, the recovery key's as `recovery_proof`. A test that needs only
//! a claimed agent calls one of them; a test of the claim protocol itself uses [`RecoveryKey`] directly. `sf pair`
//! does the same for tests that claim through the CLI. `tests/claim_paths.rs` fails when a test file claims by
//! hand outside the protocol tests, so a new test cannot miss the recovery key.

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

/// A completed first claim: the session token, the principal, and both keys.
pub struct Claimed {
    pub token: String,
    pub agent_id: String,
    /// The agent's key, held in the test process where CCSD would hold it.
    pub agent: RecoveryKey,
    /// The owner's recovery key the claim bound to the new tenant.
    pub recovery: RecoveryKey,
}

/// Claim `address` with fresh keys. `post(path, body)` sends one POST to the server under test and answers its
/// status and body, so the caller picks the transport (plain HTTP, or TLS with a private authority).
pub fn claim_with(address: &str, mut post: impl FnMut(&str, &Value) -> (u16, String)) -> Claimed {
    let (agent, recovery) = (RecoveryKey::new(), RecoveryKey::new());
    let (status, body) = post(
        "/v1/claims/challenges",
        &serde_json::json!({
            "pairing_address": address,
            "public_key": agent.public(),
            "recovery_public_key": recovery.public(),
        }),
    );
    assert_eq!(status, 201, "claim challenge: {body}");
    let c: Value = serde_json::from_str(&body).expect("a JSON claim challenge");
    let (status, body) = post(
        "/v1/claims",
        &serde_json::json!({
            "claim_id": c["claim_id"],
            "public_key": agent.public(),
            "signature": agent.sign(c["message"].as_str().expect("a claim message")),
            "recovery_proof": recovery.proof(&c),
        }),
    );
    assert_eq!(status, 201, "claim: {body}");
    let done: Value = serde_json::from_str(&body).expect("a JSON claim answer");
    Claimed {
        token: done["session"]["token"]
            .as_str()
            .expect("a session")
            .to_string(),
        agent_id: done["principal"]["agent_id"]
            .as_str()
            .expect("a principal")
            .to_string(),
        agent,
        recovery,
    }
}

/// [`claim_with`] over plain HTTP to `origin`, such as `http://127.0.0.1:port`.
pub fn claim(origin: &str, address: &str) -> Claimed {
    claim_with(address, |path, body| {
        let r = super::browser::call(&format!("{origin}{path}"), "POST", None, Some(body));
        (r.status, r.body)
    })
}
