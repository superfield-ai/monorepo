//! ticket — the app-signed join ticket that carries a connection's role
//! (chord/frames.md §4.1.1, SUITE-4).
//!
//! The app that holds the user's session (the Melt reference web app, for
//! one) mints a ticket naming the Chord session, the actor, the role and an
//! expiry, and signs it with a key it shares with this server. The server
//! binds the role the ticket carries. It never binds the role a join frame
//! names, because the browser writes the join frame.
//!
//! Wire form: `<payload hex>.<mac hex>`, lowercase hex. The payload is the
//! UTF-8 JSON object `{"session":..,"actor":..,"role":..,"exp":<unix secs>}`.
//! The mac is HMAC-SHA256 of the payload bytes under the shared key.

use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// The shortest shared key accepted, in bytes.
pub const MIN_KEY_BYTES: usize = 32;

/// The shared HMAC key the app signs tickets with and this server verifies
/// them with.
#[derive(Clone)]
pub struct JoinTicketKey(Vec<u8>);

impl std::fmt::Debug for JoinTicketKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JoinTicketKey(..)")
    }
}

impl JoinTicketKey {
    /// A key from its secret bytes. Refuses a key shorter than
    /// [`MIN_KEY_BYTES`].
    pub fn new(secret: &[u8]) -> Result<Self, String> {
        if secret.len() < MIN_KEY_BYTES {
            return Err(format!(
                "a join-ticket key needs at least {MIN_KEY_BYTES} bytes, got {}",
                secret.len()
            ));
        }
        Ok(JoinTicketKey(secret.to_vec()))
    }

    fn mac(&self) -> HmacSha256 {
        HmacSha256::new_from_slice(&self.0).expect("HMAC takes a key of any length")
    }
}

/// What a valid ticket binds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinTicket {
    pub session: String,
    pub actor: String,
    pub role: String,
    pub exp: u64,
}

/// Mint a ticket. The app side of the contract, kept here so tests and the
/// in-process Vamp journeys can join a server that requires tickets.
pub fn mint_join_ticket(
    key: &JoinTicketKey,
    session: &str,
    actor: &str,
    role: &str,
    exp: u64,
) -> String {
    let payload = json!({ "session": session, "actor": actor, "role": role, "exp": exp });
    let payload = serde_json::to_vec(&payload).expect("a JSON object serializes");
    let mut mac = key.mac();
    mac.update(&payload);
    let tag = mac.finalize().into_bytes();
    format!("{}.{}", hex(&payload), hex(&tag))
}

/// Verify `ticket` under `key` at `now` (unix seconds). Returns what it binds
/// when the mac holds, the payload is well formed, and `exp` is later than
/// `now`. Anything else is `None`.
pub fn verify_join_ticket(key: &JoinTicketKey, ticket: &str, now: u64) -> Option<JoinTicket> {
    let (payload_hex, tag_hex) = ticket.split_once('.')?;
    let payload = unhex(payload_hex)?;
    let tag = unhex(tag_hex)?;
    let mut mac = key.mac();
    mac.update(&payload);
    mac.verify_slice(&tag).ok()?;

    let claims: Value = serde_json::from_slice(&payload).ok()?;
    let ticket = JoinTicket {
        session: claims.get("session")?.as_str()?.to_string(),
        actor: claims.get("actor")?.as_str()?.to_string(),
        role: claims.get("role")?.as_str()?.to_string(),
        exp: claims.get("exp")?.as_u64()?,
    };
    (ticket.exp > now).then_some(ticket)
}

/// The current unix time in seconds.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            let pair = s.get(i..i + 2)?;
            if !pair.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
                return None;
            }
            u8::from_str_radix(pair, 16).ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> JoinTicketKey {
        JoinTicketKey::new(&[7u8; 32]).unwrap()
    }

    #[test]
    fn a_minted_ticket_verifies_and_binds_its_fields() {
        let t = mint_join_ticket(&key(), "s", "ada", "viewer", 100);
        let got = verify_join_ticket(&key(), &t, 99).unwrap();
        assert_eq!(
            got,
            JoinTicket {
                session: "s".into(),
                actor: "ada".into(),
                role: "viewer".into(),
                exp: 100
            }
        );
    }

    #[test]
    fn an_expired_a_tampered_or_a_foreign_ticket_is_refused() {
        let t = mint_join_ticket(&key(), "s", "ada", "viewer", 100);
        assert!(verify_join_ticket(&key(), &t, 100).is_none(), "expired");
        let other = JoinTicketKey::new(&[8u8; 32]).unwrap();
        assert!(verify_join_ticket(&other, &t, 1).is_none(), "foreign key");
        // Swap the role in the payload and keep the old mac.
        let (_, tag) = t.split_once('.').unwrap();
        let forged = br#"{"actor":"ada","exp":100,"role":"editor","session":"s"}"#;
        let forged = format!("{}.{tag}", hex(forged));
        assert!(verify_join_ticket(&key(), &forged, 1).is_none(), "tampered");
        for junk in ["", ".", "zz.zz", "abc", "00.00"] {
            assert!(verify_join_ticket(&key(), junk, 1).is_none(), "{junk}");
        }
    }

    #[test]
    fn a_short_key_is_refused() {
        assert!(JoinTicketKey::new(&[1u8; 31]).is_err());
    }
}
