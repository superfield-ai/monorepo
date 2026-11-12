//! The Chord join ticket this app mints for a signed-in user (chord/frames.md §4.1.1).
//!
//! The Chord server binds the role a ticket carries, never the role a join frame names, so the browser cannot
//! choose its own role. The ticket is `<payload hex>.<mac hex>`: the payload is the JSON object
//! `{"session","actor","role","exp"}` and the mac is HMAC-SHA256 of the payload under a key this app shares with
//! the Chord server. chord-server-rs verifies it. The format is the contract's, so this signer depends on no studio
//! crate; the tests prove the Chord server accepts what it mints.

use hmac::{Hmac, KeyInit, Mac};
use serde_json::json;
use sha2::Sha256;

/// The shortest key accepted, in bytes. The Chord server refuses a shorter one too.
pub const MIN_KEY_BYTES: usize = 32;

/// The key join tickets are signed with. The Chord server holds the same key.
pub struct ChordTicketKey(Vec<u8>);

impl std::fmt::Debug for ChordTicketKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChordTicketKey(..)")
    }
}

impl ChordTicketKey {
    pub fn new(secret: &[u8]) -> Result<Self, String> {
        if secret.len() < MIN_KEY_BYTES {
            return Err(format!(
                "the Chord ticket key needs at least {MIN_KEY_BYTES} bytes, got {}",
                secret.len()
            ));
        }
        Ok(ChordTicketKey(secret.to_vec()))
    }

    /// A ticket that binds `actor` to `role` in `session` until `exp` (unix seconds).
    pub fn mint(&self, session: &str, actor: &str, role: &str, exp: u64) -> String {
        let payload = json!({ "session": session, "actor": actor, "role": role, "exp": exp });
        let payload = serde_json::to_vec(&payload).expect("a JSON object serializes");
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.0)
            .expect("HMAC takes a key of any length");
        mac.update(&payload);
        let tag = mac.finalize().into_bytes();
        format!("{}.{}", hex(&payload), hex(&tag))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The current unix time in seconds.
pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
