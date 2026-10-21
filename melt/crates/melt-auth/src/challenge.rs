//! One-time proof-of-possession challenges over ECDSA P-256 (ES256).
//!
//! A server issues a challenge for one named public key and a caller-chosen context, such as an origin,
//! a protocol version, and a pairing address. The holder of the private key signs a domain prefix
//! followed by the exact challenge bytes and sends the signature back. The challenge is consumed by an
//! atomic update, so a replay or a race has exactly one winner. Challenges live in Postgres, so
//! single use holds across every process. If the store cannot be reached, verification is denied.
//!
//! The signing profile is the one `ccsd/docs/adr/0001-approval-protocol.md` sets: a 65-byte
//! uncompressed SEC1 public key and a fixed 64-byte `r || s` signature in low-S form. A high-S
//! signature is refused even though it is mathematically valid, so each challenge has one encoding of
//! its proof. A key held by CCSD signs its own domain prefix followed by the message it is given, so
//! the verifier takes that prefix as an argument. This crate links no CCSD code.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_pg::{PgError, Pool};
use p256::ecdsa::signature::Verifier as _;
use p256::ecdsa::{Signature, VerifyingKey};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// Layer-two DDL for the challenge table. Include it in the application's master seed.
pub const CHALLENGE_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS auth_challenges (
        id           UUID PRIMARY KEY,
        public_key   TEXT NOT NULL,
        message      TEXT NOT NULL,
        expires_at   BIGINT NOT NULL,
        consumed_at  TIMESTAMPTZ
    )",
    "CREATE INDEX IF NOT EXISTS auth_challenges_expires ON auth_challenges (expires_at)",
];

pub fn apply(admin: &mut melt_pg::Connection) -> Result<(), PgError> {
    for sql in CHALLENGE_DDL {
        admin.batch_execute(sql)?;
    }
    Ok(())
}

/// Length of a public key: an uncompressed SEC1 P-256 point, `0x04 || x || y`.
pub const PUBLIC_KEY_LEN: usize = 65;
/// Length of a signature: fixed `r || s`.
pub const SIGNATURE_LEN: usize = 64;
/// Longest a challenge may live. A pairing claim needs seconds, not hours.
pub const MAX_TTL_SECS: u64 = 600;
/// Longest accepted context.
pub const MAX_CONTEXT_LEN: usize = 4096;
/// First bytes of every challenge, so challenge bytes cannot be mistaken for another message.
pub const CHALLENGE_TAG: &[u8] = b"melt-auth-challenge-v1\0";

const NONCE_LEN: usize = 32;

/// An issued challenge. Send `id`, `message`, and `expires_at` to the key holder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    pub id: String,
    /// The exact bytes to sign, after the signer's own domain prefix.
    pub message: Vec<u8>,
    pub expires_at: u64,
}

#[derive(Debug)]
pub enum ChallengeError {
    /// The public key or signature is not a well-formed P-256 encoding, or the context or lifetime is out of range.
    Malformed,
    /// No challenge has this ID.
    Unknown,
    /// The challenge was already used.
    Replayed,
    /// The challenge is past its expiry.
    Expired,
    /// The response names a key other than the one the challenge was issued for.
    KeyMismatch,
    /// The signature is in high-S form. ADR 0001 accepts only low S.
    HighS,
    /// The signature does not verify over the domain prefix and the challenge bytes.
    BadSignature,
    /// The system could not supply randomness.
    Unavailable,
    /// The challenge store could not be reached. Verification is denied.
    StoreUnavailable(PgError),
}

impl fmt::Display for ChallengeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // What a client may see. The variant, not this text, tells the server how to log it.
        match self {
            ChallengeError::Malformed => write!(f, "malformed challenge response"),
            ChallengeError::Expired => write!(f, "challenge expired"),
            ChallengeError::Unavailable | ChallengeError::StoreUnavailable(_) => {
                write!(f, "authentication unavailable")
            }
            ChallengeError::Unknown
            | ChallengeError::Replayed
            | ChallengeError::KeyMismatch
            | ChallengeError::HighS
            | ChallengeError::BadSignature => write!(f, "unauthorized"),
        }
    }
}

impl std::error::Error for ChallengeError {}

impl From<PgError> for ChallengeError {
    fn from(e: PgError) -> Self {
        ChallengeError::StoreUnavailable(e)
    }
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

fn system_clock() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Issues and verifies challenges against the `auth_challenges` table.
pub struct ChallengeStore {
    pool: Pool,
    wait: Duration,
    clock: Clock,
}

impl ChallengeStore {
    /// `pool` connects as the app role to the app database.
    pub fn new(pool: Pool) -> ChallengeStore {
        ChallengeStore {
            pool,
            wait: Duration::from_secs(3),
            clock: Arc::new(system_clock),
        }
    }

    /// Replace the clock, in seconds since the Unix epoch. For tests.
    pub fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> ChallengeStore {
        self.clock = Arc::new(clock);
        self
    }

    /// Issue a challenge for `public_key` that lives `ttl_secs` seconds. `context` is bound into the
    /// challenge bytes; put everything the proof must commit to there.
    pub fn issue(
        &self,
        public_key: &[u8],
        context: &[u8],
        ttl_secs: u64,
    ) -> Result<Challenge, ChallengeError> {
        parse_public_key(public_key)?;
        if ttl_secs == 0 || ttl_secs > MAX_TTL_SECS || context.len() > MAX_CONTEXT_LEN {
            return Err(ChallengeError::Malformed);
        }
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|_| ChallengeError::Unavailable)?;
        let id = uuid::Uuid::new_v4();
        let expires_at = (self.clock)().saturating_add(ttl_secs);
        let message = encode(id.as_bytes(), &nonce, public_key, context, expires_at);
        let (id_text, key_text, msg_text, exp_text) = (
            id.to_string(),
            URL_SAFE_NO_PAD.encode(public_key),
            URL_SAFE_NO_PAD.encode(&message),
            expires_at.to_string(),
        );
        self.pool.get(self.wait)?.query(
            "insert into auth_challenges (id, public_key, message, expires_at) values ($1::uuid, $2, $3, $4::bigint)",
            &[Some(&id_text), Some(&key_text), Some(&msg_text), Some(&exp_text)],
        )?;
        Ok(Challenge {
            id: id_text,
            message,
            expires_at,
        })
    }

    /// Verify a response and consume the challenge. `domain` is the prefix the signer puts before the
    /// challenge bytes; pass an empty slice for a signer that signs the bytes as given. Succeeds for
    /// exactly one caller per challenge.
    pub fn verify(
        &self,
        id: &str,
        public_key: &[u8],
        domain: &[u8],
        signature: &[u8],
    ) -> Result<(), ChallengeError> {
        let presented = parse_public_key(public_key)?;
        let signature = parse_signature(signature)?;
        let id = uuid::Uuid::parse_str(id)
            .map_err(|_| ChallengeError::Malformed)?
            .to_string();
        let rows = self.pool.get(self.wait)?.query(
            "select public_key, message, expires_at from auth_challenges where id = $1::uuid",
            &[Some(&id)],
        )?;
        let row = rows.rows.first().ok_or(ChallengeError::Unknown)?;
        let field = |i: usize| row.get(i).and_then(|v| v.as_deref()).unwrap_or("");
        let expires_at: u64 = field(2).parse().map_err(|_| ChallengeError::Unknown)?;
        if (self.clock)() >= expires_at {
            return Err(ChallengeError::Expired);
        }
        let stored = URL_SAFE_NO_PAD
            .decode(field(0))
            .map_err(|_| ChallengeError::Unknown)?;
        if stored != public_key {
            return Err(ChallengeError::KeyMismatch);
        }
        let message = URL_SAFE_NO_PAD
            .decode(field(1))
            .map_err(|_| ChallengeError::Unknown)?;
        let mut signed = Vec::with_capacity(domain.len() + message.len());
        signed.extend_from_slice(domain);
        signed.extend_from_slice(&message);
        presented
            .verify(&signed, &signature)
            .map_err(|_| ChallengeError::BadSignature)?;
        // The only single-use guard: one conditional update, so exactly one caller wins however many race.
        let consumed = self.pool.get(self.wait)?.query(
            "update auth_challenges set consumed_at = now() where id = $1::uuid and consumed_at is null",
            &[Some(&id)],
        )?;
        if consumed.affected() != Some(1) {
            return Err(ChallengeError::Replayed);
        }
        Ok(())
    }

    /// Remove challenges that expired before `now`. They can no longer verify, so nothing is lost.
    pub fn purge_expired(&self, now: u64) -> Result<usize, PgError> {
        let n = now.to_string();
        Ok(self
            .pool
            .get(self.wait)?
            .query(
                "delete from auth_challenges where expires_at < $1::bigint",
                &[Some(&n)],
            )?
            .affected()
            .unwrap_or(0) as usize)
    }
}

fn parse_public_key(bytes: &[u8]) -> Result<VerifyingKey, ChallengeError> {
    if bytes.len() != PUBLIC_KEY_LEN || bytes[0] != 0x04 {
        return Err(ChallengeError::Malformed);
    }
    VerifyingKey::from_sec1_bytes(bytes).map_err(|_| ChallengeError::Malformed)
}

fn parse_signature(bytes: &[u8]) -> Result<Signature, ChallengeError> {
    if bytes.len() != SIGNATURE_LEN {
        return Err(ChallengeError::Malformed);
    }
    let signature = Signature::from_slice(bytes).map_err(|_| ChallengeError::Malformed)?;
    if signature.normalize_s() != signature {
        return Err(ChallengeError::HighS);
    }
    Ok(signature)
}

/// The challenge bytes: the tag, then each field as a 4-byte big-endian length and its bytes, then the
/// expiry as 8 bytes big-endian. Length prefixes keep one field from bleeding into the next.
fn encode(id: &[u8], nonce: &[u8], public_key: &[u8], context: &[u8], expires_at: u64) -> Vec<u8> {
    let mut out = CHALLENGE_TAG.to_vec();
    for field in [id, nonce, public_key, context] {
        out.extend_from_slice(&(field.len() as u32).to_be_bytes());
        out.extend_from_slice(field);
    }
    out.extend_from_slice(&expires_at.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_separates_fields() {
        let a = encode(b"i", b"n", b"k", b"ab", 1);
        let b = encode(b"i", b"n", b"ka", b"b", 1);
        assert_ne!(a, b);
        assert!(a.starts_with(CHALLENGE_TAG));
    }

    #[test]
    fn malformed_keys_and_signatures_are_refused() {
        assert!(matches!(
            parse_public_key(&[4u8; 33]),
            Err(ChallengeError::Malformed)
        ));
        assert!(matches!(
            parse_public_key(&[2u8; PUBLIC_KEY_LEN]),
            Err(ChallengeError::Malformed)
        ));
        assert!(matches!(
            parse_signature(&[1u8; 63]),
            Err(ChallengeError::Malformed)
        ));
    }
}
