//! A software WebAuthn authenticator and browser, for tests. It plays the client side of a passkey ceremony
//! with one P-256 key: it reads the server's options JSON, builds `clientDataJSON`, the authenticator data, a
//! `none` attestation object, and an ES256 assertion signature, and returns the `RegistrationResponseJSON` or
//! `AuthenticationResponseJSON` a browser would send.
//!
//! This is the supported passkey test helper for apps (`docs/design/http.md`, Testing passkey sign-in). An app adds `melt-test`
//! as a dev-dependency at its pinned Melt tag and drives its own HTTP passkey routes with it. It is real code
//! that signs with a real key. The server under test verifies every byte with the same `webauthn_rp` verifier
//! production uses, so a wrong key, origin, or relying-party id fails exactly as a browser's would.
//!
//! Production code in melt-auth writes no CBOR, COSE, or signature code: the server side is the bought
//! `webauthn_rp` verifier. The few CBOR bytes here are fixed shapes from the WebAuthn spec, written out by hand
//! so the helper adds no codec dependency. melt-auth's and melt-http's passkey tests use this one copy.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// User present.
pub const UP: u8 = 0x01;
/// User verified.
pub const UV: u8 = 0x04;
/// Attested credential data included.
const AT: u8 = 0x40;

/// A fresh P-256 signing key from OS randomness.
fn signing_key() -> SigningKey {
    loop {
        let mut b = [0u8; 32];
        getrandom::fill(&mut b).expect("randomness");
        if let Ok(k) = SigningKey::from_slice(&b) {
            return k;
        }
    }
}

/// Base64url without padding, the encoding WebAuthn JSON uses.
pub fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The inverse of [`b64`]. Panics on text that is not base64url.
pub fn unb64(text: &str) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(text).expect("base64url")
}

/// One authenticator holding one credential, and the browser it sits behind.
pub struct SoftAuthenticator {
    key: SigningKey,
    pub credential_id: Vec<u8>,
    /// The signature counter the next ceremony reports.
    pub counter: u32,
    /// Add one to the counter before each assertion. A synced passkey leaves it at zero.
    pub increment: bool,
    /// The origin the browser puts in `clientDataJSON`.
    pub origin: String,
    /// The relying-party id whose hash goes in the authenticator data. A real authenticator uses the
    /// options' `rpId`; a phishing page would use its own.
    pub rp_id: String,
    /// The attestation statement format.
    pub fmt: String,
    /// The flags byte, without the attested-data bit.
    pub flags: u8,
    /// Flip one bit of the assertion signature.
    pub tamper_signature: bool,
    /// The user handle the server gave at registration.
    pub user_handle: Option<String>,
}

impl SoftAuthenticator {
    /// A new authenticator with a fresh key and a random 16-byte credential id, behind a browser at `origin`
    /// that signs for `rp_id`. Every public field can be changed before a ceremony to play a misbehaving client.
    pub fn new(origin: &str, rp_id: &str) -> SoftAuthenticator {
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).expect("randomness");
        SoftAuthenticator {
            key: signing_key(),
            credential_id: id.to_vec(),
            counter: 0,
            increment: true,
            origin: origin.to_string(),
            rp_id: rp_id.to_string(),
            fmt: "none".to_string(),
            flags: UP | UV,
            tamper_signature: false,
            user_handle: None,
        }
    }

    fn client_data(&self, kind: &str, options: &Value) -> Vec<u8> {
        let challenge = options["challenge"]
            .as_str()
            .expect("options carry a challenge");
        // The field order is the one the spec's serialization algorithm fixes.
        format!(
            r#"{{"type":"{kind}","challenge":"{challenge}","origin":"{}","crossOrigin":false}}"#,
            self.origin
        )
        .into_bytes()
    }

    fn rp_hash(&self) -> [u8; 32] {
        Sha256::digest(self.rp_id.as_bytes()).into()
    }

    fn point(&self) -> Vec<u8> {
        self.key
            .verifying_key()
            .to_sec1_point(false)
            .as_bytes()
            .to_vec()
    }

    /// The credential public key as a COSE_Key map: kty EC2, alg ES256, crv P-256, x, y.
    fn cose_key(&self) -> Vec<u8> {
        let p = self.point();
        let mut out = vec![0xa5, 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21, 0x58, 0x20];
        out.extend_from_slice(&p[1..33]);
        out.extend_from_slice(&[0x22, 0x58, 0x20]);
        out.extend_from_slice(&p[33..65]);
        out
    }

    /// The public key as DER SubjectPublicKeyInfo, for the response's `publicKey`.
    fn spki(&self) -> Vec<u8> {
        let mut out = vec![
            0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06,
            0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
        ];
        out.extend_from_slice(&self.point());
        out
    }

    fn text(s: &str) -> Vec<u8> {
        assert!(s.len() < 24);
        let mut out = vec![0x60 | s.len() as u8];
        out.extend_from_slice(s.as_bytes());
        out
    }

    /// Answer `navigator.credentials.create` for the options JSON. Returns the response JSON.
    pub fn register(&mut self, options_json: &str) -> String {
        let options: Value = serde_json::from_str(options_json).expect("options JSON");
        self.user_handle = options["user"]["id"].as_str().map(str::to_string);
        let client_data = self.client_data("webauthn.create", &options);
        let mut auth_data = self.rp_hash().to_vec();
        auth_data.push(self.flags | AT);
        auth_data.extend_from_slice(&self.counter.to_be_bytes());
        auth_data.extend_from_slice(&[0u8; 16]); // AAGUID
        auth_data.extend_from_slice(&(self.credential_id.len() as u16).to_be_bytes());
        auth_data.extend_from_slice(&self.credential_id);
        auth_data.extend_from_slice(&self.cose_key());
        let mut att = vec![0xa3];
        att.extend(Self::text("fmt"));
        att.extend(Self::text(&self.fmt));
        att.extend(Self::text("attStmt"));
        att.push(0xa0);
        att.extend(Self::text("authData"));
        assert!(auth_data.len() < 256);
        att.extend_from_slice(&[0x58, auth_data.len() as u8]);
        att.extend_from_slice(&auth_data);
        json!({
            "id": b64(&self.credential_id),
            "rawId": b64(&self.credential_id),
            "response": {
                "clientDataJSON": b64(&client_data),
                "authenticatorData": b64(&auth_data),
                "transports": ["internal"],
                "publicKey": b64(&self.spki()),
                "publicKeyAlgorithm": -7,
                "attestationObject": b64(&att),
            },
            "authenticatorAttachment": "platform",
            "clientExtensionResults": {},
            "type": "public-key",
        })
        .to_string()
    }

    /// Answer `navigator.credentials.get` for the options JSON. Returns the response JSON.
    pub fn assert(&mut self, options_json: &str) -> String {
        let options: Value = serde_json::from_str(options_json).expect("options JSON");
        if self.increment {
            self.counter += 1;
        }
        let client_data = self.client_data("webauthn.get", &options);
        let mut auth_data = self.rp_hash().to_vec();
        auth_data.push(self.flags);
        auth_data.extend_from_slice(&self.counter.to_be_bytes());
        let mut signed = auth_data.clone();
        signed.extend_from_slice(&Sha256::digest(&client_data));
        let sig: Signature = self.key.sign(&signed);
        let mut der = der_signature(&sig.to_bytes());
        if self.tamper_signature {
            let last = der.len() - 1;
            der[last] ^= 0x01;
        }
        let mut response = json!({
            "clientDataJSON": b64(&client_data),
            "authenticatorData": b64(&auth_data),
            "signature": b64(&der),
        });
        if let Some(h) = &self.user_handle {
            response["userHandle"] = json!(h);
        }
        json!({
            "id": b64(&self.credential_id),
            "rawId": b64(&self.credential_id),
            "response": response,
            "authenticatorAttachment": "platform",
            "clientExtensionResults": {},
            "type": "public-key",
        })
        .to_string()
    }
}

/// DER `SEQUENCE { INTEGER r, INTEGER s }` from a fixed `r || s` signature.
fn der_signature(rs: &[u8]) -> Vec<u8> {
    fn int(x: &[u8]) -> Vec<u8> {
        let mut v: Vec<u8> = x.iter().copied().skip_while(|b| *b == 0).collect();
        if v.is_empty() {
            v.push(0);
        }
        if v[0] & 0x80 != 0 {
            v.insert(0, 0);
        }
        let mut out = vec![0x02, v.len() as u8];
        out.extend(v);
        out
    }
    let mut body = int(&rs[..32]);
    body.extend(int(&rs[32..]));
    let mut out = vec![0x30, body.len() as u8];
    out.extend(body);
    out
}
