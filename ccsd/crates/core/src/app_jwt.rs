//! The GitHub App JWT signing operation (ADR 0002, "core signs the App JWT").
//!
//! A GitHub App authenticates to GitHub with a short JWT signed by the App's
//! RSA private key (RS256). That JWT is a bearer credential with more
//! authority than any installation token, so the key must never reach the
//! provider broker, which parses provider responses. Core holds the key in the
//! vault and offers one typed operation, [`Runtime::sign_app_jwt`]. It signs
//! only a well-formed App JWT signing input, never arbitrary bytes. A generic
//! signing endpoint is forbidden by the ADR.
//!
//! The key. An administrator imports a vault entry under the reserved provider
//! identity `ccsd-app-key.<identity>`, where `<identity>` is the provider
//! identity a broker UID is configured for (`Config::brokers`). The value is
//! the App id as eight big-endian bytes followed by the key as PKCS#8 DER
//! (RSA, 2048 to 8192 bits). The import is refused unless the value parses, so
//! a bad key is found at import and not at the first sign. Build the value
//! with `printf '%016x' APP_ID | xxd -r -p; openssl pkcs8 -topk8 -nocrypt
//! -inform PEM -outform DER -in app.pem`. The entry is sealed like every other
//! vault entry. No broker release, static release, environment release,
//! verifier release or hash release serves it, and no operation returns it.
//! Core does not generate RSA keys: the bought `ring` crate imports one but
//! cannot create one.
//!
//! Rules, all fail closed, checked in this order:
//!
//! * The peer's kernel UID is a configured broker UID. The UID is never a
//!   field of the request.
//! * The store is normal, the vault is ready and no standing denial covers the
//!   peer or the store.
//! * The signing input is a well-formed App JWT: exactly two base64url
//!   segments, a header with `alg` `RS256` (and `typ` `JWT` when present) and
//!   nothing else, and a payload with exactly the integer claims `iat`, `exp`
//!   and `iss` and nothing else. Duplicate or extra fields are refused.
//! * The broker has a mint in progress: a journaled, unexpired mint intent for
//!   that UID (`begin_mint`). A broker that has not reserved a mint with core
//!   cannot obtain a signature.
//! * The key entry exists under the broker's own identity. A missing entry
//!   and another identity's entry look the same.
//! * `iss` equals the App id stored beside the key, `exp` is after `iat` and
//!   at most 600 seconds after it, `exp` is after now and at most 600 seconds
//!   after now, and `iat` is not in the future. These are GitHub's own rules.
//! * The signature is RSASSA-PKCS1-v1_5 with SHA-256. Its audit record
//!   (`AppJwtSign`, `detail` the SHA-256 of the signing input) is durable
//!   before the signature leaves core. A refusal is audited too.
//!
//! Honest scope. Proven with a test RSA key against the fixture GitHub App
//! server. No real GitHub App, key or installation was used. `ring` is a
//! bought, widely used library and has not been independently audited for this
//! use by us. The audit chain shows that a signature was made, not that GitHub
//! accepted it. Typed policy is not consulted: the authority is the broker
//! UID, the mint in progress and the JWT validator.

use ring::rand::SystemRandom;
use ring::signature::{RsaKeyPair, RSA_PKCS1_SHA256};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::*;

/// The vault provider identity of an App key entry is this prefix followed by
/// the broker's provider identity.
pub const APP_KEY_PROVIDER_PREFIX: &str = "ccsd-app-key.";

/// GitHub's own bound on an App JWT's lifetime: ten minutes.
pub const APP_JWT_MAX_LIFETIME_SECS: u64 = 600;

/// Why an App JWT signature was refused. Each fault has its own wire code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppJwtFault {
    /// The signing input is not an App JWT signing input of the exact shape.
    NotAppJwt,
    /// `iss` is not the App id stored with the key.
    WrongApp,
    /// The claims break GitHub's time rules: `exp` after `iat + 600`, `exp`
    /// not after `iat`, expired, more than ten minutes ahead, or `iat` in the
    /// future.
    BadLifetime,
    /// No key entry for this broker's identity, or the entry is unusable.
    NoKey,
    /// The broker has no unexpired mint in progress with core.
    NoMintInProgress,
    /// The vault value is not an App id and a usable RSA key.
    BadKey,
}

fn af(f: AppJwtFault) -> Refusal {
    Refusal::AppJwt(f)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    alg: String,
    typ: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claims {
    iat: u64,
    exp: u64,
    iss: u64,
}

/// The parsed claims of a well-formed App JWT signing input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppJwtClaims {
    pub iat: u64,
    pub exp: u64,
    pub iss: u64,
}

fn b64url(segment: &str) -> Option<Vec<u8>> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    URL_SAFE_NO_PAD.decode(segment).ok()
}

/// Parses a signing input as an App JWT: shape only, no time or app check.
pub fn parse_signing_input(input: &[u8]) -> Result<AppJwtClaims, AppJwtFault> {
    let bad = AppJwtFault::NotAppJwt;
    if input.len() > ccsd_protocol::MAX_APP_JWT_INPUT {
        return Err(bad);
    }
    let text = std::str::from_utf8(input).map_err(|_| bad)?;
    let mut parts = text.split('.');
    let (Some(h), Some(p), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(bad);
    };
    // serde reads a JSON array as a struct's fields in order, so an object is
    // demanded by its first byte before the strict field check.
    let object = |segment: &str| {
        b64url(segment)
            .filter(|b| b.first() == Some(&b'{'))
            .ok_or(bad)
    };
    let header: Header = serde_json::from_slice(&object(h)?).map_err(|_| bad)?;
    if header.alg != "RS256" || header.typ.is_some_and(|t| t != "JWT") {
        return Err(bad);
    }
    let c: Claims = serde_json::from_slice(&object(p)?).map_err(|_| bad)?;
    Ok(AppJwtClaims {
        iat: c.iat,
        exp: c.exp,
        iss: c.iss,
    })
}

/// GitHub's time rules for an App JWT, at `now`.
pub fn check_lifetime(c: &AppJwtClaims, now: u64) -> Result<(), AppJwtFault> {
    let ok = c.exp > c.iat
        && c.exp - c.iat <= APP_JWT_MAX_LIFETIME_SECS
        && c.exp > now
        && c.exp <= now.saturating_add(APP_JWT_MAX_LIFETIME_SECS)
        && c.iat <= now;
    if ok {
        Ok(())
    } else {
        Err(AppJwtFault::BadLifetime)
    }
}

/// The vault value of an App key: the App id, then the key's PKCS#8 DER.
pub fn encode_app_key(app_id: u64, pkcs8_der: &[u8]) -> Zeroizing<Vec<u8>> {
    let mut v = Vec::with_capacity(8 + pkcs8_der.len());
    v.extend_from_slice(&app_id.to_be_bytes());
    v.extend_from_slice(pkcs8_der);
    Zeroizing::new(v)
}

/// Parses a vault value into the App id and the RSA key. `ring` refuses a key
/// below 2048 bits and any encoding that is not a valid RSA PKCS#8 key.
fn decode_app_key(value: &[u8]) -> Result<(u64, RsaKeyPair), AppJwtFault> {
    let (id, der) = value.split_at_checked(8).ok_or(AppJwtFault::BadKey)?;
    let app_id = u64::from_be_bytes(id.try_into().map_err(|_| AppJwtFault::BadKey)?);
    if app_id == 0 {
        return Err(AppJwtFault::BadKey);
    }
    let key = RsaKeyPair::from_pkcs8(der).map_err(|_| AppJwtFault::BadKey)?;
    Ok((app_id, key))
}

/// Refuses an import of an App key entry whose value does not parse. Called
/// by the vault import for the reserved provider identities.
pub(super) fn check_import(provider: &str, value: &[u8]) -> Result<(), Refusal> {
    if provider.starts_with(APP_KEY_PROVIDER_PREFIX) {
        decode_app_key(value).map_err(af)?;
    }
    Ok(())
}

/// RSASSA-PKCS1-v1_5 with SHA-256 over `message`, one modulus long.
fn sign(key: &RsaKeyPair, message: &[u8]) -> Result<Vec<u8>, Refusal> {
    let mut sig = vec![0u8; key.public().modulus_len()];
    key.sign(&RSA_PKCS1_SHA256, &SystemRandom::new(), message, &mut sig)
        .map_err(|_| Refusal::Unavailable)?;
    Ok(sig)
}

impl Inner {
    fn refuse_app_jwt<T>(
        &mut self,
        uid: u32,
        digest: [u8; 32],
        why: Refusal,
    ) -> Result<T, Refusal> {
        let epoch = self.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            uid,
            AuditAction::AppJwtSign,
            [0; 16],
            epoch,
            refusal_code(&why),
        )
        .with_detail(digest);
        let t = (self.cfg.clock)().max(self.high_water);
        let _ = self.commit(Event::AuditOnly { time: t }, Some(meta));
        Err(why)
    }
}

impl Runtime {
    /// Signs one App JWT signing input for `peer_uid`, the kernel UID of the
    /// connected socket peer, with the App key at `path`. See the module
    /// documentation for every check. The key never leaves this function.
    pub fn sign_app_jwt(
        &self,
        peer_uid: u32,
        path: &str,
        signing_input: &[u8],
    ) -> Result<Vec<u8>, Refusal> {
        let mut g = self.guard()?;
        // Not a configured broker: nothing about the request is examined.
        let Some(identity) = g.cfg.brokers.get(&peer_uid).cloned() else {
            return Err(Refusal::Unauthorized);
        };
        g.require_normal()?;
        let digest: [u8; 32] = Sha256::digest(signing_input).into();
        // No signature with a held key while retention is lost (ADR 0032).
        if let Err(r) = g.audit_gate() {
            return g.refuse_app_jwt(peer_uid, digest, r);
        }
        g.vault_ready()?;
        let now = match g.now() {
            Ok(t) => t,
            Err(r) => return g.refuse_app_jwt(peer_uid, digest, r),
        };
        if g.is_denied(&Scope::Principal(peer_uid)) || g.is_denied(&Scope::Store) {
            return g.refuse_app_jwt(peer_uid, digest, Refusal::Denied);
        }
        #[cfg(any(test, feature = "test-defeat-app-jwt-check"))]
        let defeat = g.cfg.defeat_app_jwt_check;
        #[cfg(not(any(test, feature = "test-defeat-app-jwt-check")))]
        let defeat = false;
        let claims = match parse_signing_input(signing_input) {
            Ok(c) => Some(c),
            Err(_) if defeat => None,
            Err(f) => return g.refuse_app_jwt(peer_uid, digest, af(f)),
        };
        let minting = g.leases.values().any(|l| {
            l.broker_uid == peer_uid && l.state == LeaseState::Minting && now <= l.deadline
        });
        if !minting {
            let r = af(AppJwtFault::NoMintInProgress);
            return g.refuse_app_jwt(peer_uid, digest, r);
        }
        let wanted = format!("{APP_KEY_PROVIDER_PREFIX}{identity}");
        let found = g
            .vault
            .as_ref()
            .expect("checked")
            .latest_active(path)
            .map(|e| e.provider.clone());
        if found.as_deref() != Some(wanted.as_str()) {
            return g.refuse_app_jwt(peer_uid, digest, af(AppJwtFault::NoKey));
        }
        let opened = {
            let seal = g.seal.as_ref().expect("checked");
            let v = g.vault.as_ref().expect("checked");
            let entry = v.latest_active(path).expect("found above");
            v.open_entry(seal, entry)
        };
        let value = match opened {
            Ok(value) => value,
            Err(f) => {
                if matches!(f, VaultFault::Tampered | VaultFault::Seal(_)) {
                    g.vault_poisoned = true;
                }
                return Err(Refusal::Vault(f));
            }
        };
        let (app_id, key) = match decode_app_key(&value) {
            Ok(k) => k,
            Err(f) => return g.refuse_app_jwt(peer_uid, digest, af(f)),
        };
        drop(value);
        if let Some(claims) = claims.filter(|_| !defeat) {
            if claims.iss != app_id {
                return g.refuse_app_jwt(peer_uid, digest, af(AppJwtFault::WrongApp));
            }
            if let Err(f) = check_lifetime(&claims, now) {
                return g.refuse_app_jwt(peer_uid, digest, af(f));
            }
        }
        let signature = sign(&key, signing_input)?;
        // The record is durable before the signature leaves core.
        let epoch = g.policy.as_ref().map_or(0, |p| p.policy_epoch);
        let meta = Meta::new(
            peer_uid,
            AuditAction::AppJwtSign,
            [0; 16],
            epoch,
            OUTCOME_ALLOWED,
        )
        .with_detail(digest);
        g.commit(Event::AuditOnly { time: now }, Some(meta))?;
        Ok(signature)
    }
}

#[cfg(test)]
#[path = "app_jwt_tests.rs"]
mod tests;
