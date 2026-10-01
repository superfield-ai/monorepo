//! The recovery shard (blueprint AUTH-D-007). At enrollment the user gets a 24 word phrase and picks a second factor.
//! The server keeps only a sealed check value that opens with both. It cannot open it alone. Recovery proves the user
//! holds the phrase and the second factor. A wrong phrase, a wrong second factor, and a tampered shard all give the same
//! refusal.
//!
//! The key is Argon2id over the phrase's entropy and the second factor with a random salt, so neither input alone
//! yields it, and guessing the second factor costs one memory-hard hash per guess. The seal is the audited melt-cred
//! envelope, bound to the user id, so a shard cannot be moved to another account.

use crate::mnemonic::{self, MnemonicError};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use melt_cred::kms::Kms;
use zeroize::Zeroizing;

const SENTINEL: &[u8] = b"melt-recovery-v1";
const KEY_ID: &str = "melt-recovery-shard";
const SALT_LEN: usize = 16;
const MAX_SECOND_FACTOR: usize = 256;
pub const MIN_SECOND_FACTOR: usize = 8;

/// Argon2id cost. Below the floor a shard is refused at enrollment and at recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KdfParams {
    pub memory_kib: u32,
    pub passes: u32,
    pub lanes: u32,
}

impl KdfParams {
    /// The OWASP minimum for Argon2id. Nothing weaker is accepted.
    pub const FLOOR: KdfParams = KdfParams {
        memory_kib: 19_456,
        passes: 2,
        lanes: 1,
    };
    /// What enrollment uses unless told otherwise.
    pub const DEFAULT: KdfParams = KdfParams {
        memory_kib: 65_536,
        passes: 3,
        lanes: 1,
    };

    fn at_least_floor(self) -> bool {
        self.memory_kib >= Self::FLOOR.memory_kib
            && self.passes >= Self::FLOOR.passes
            && self.memory_kib <= 1 << 21
            && self.passes <= 16
            && self.lanes <= 16
    }
}

/// Every reason a recovery step fails looks the same from outside.
#[derive(Debug, PartialEq, Eq)]
pub enum RecoveryError {
    Refused,
    /// Enrollment only: the second factor is too short or too long, or the cost is below the floor.
    Weak(&'static str),
    NoRandomness,
}

impl std::fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RecoveryError::Refused => f.write_str("recovery refused"),
            RecoveryError::Weak(m) => f.write_str(m),
            RecoveryError::NoRandomness => f.write_str("the system has no randomness"),
        }
    }
}

impl std::error::Error for RecoveryError {}

impl From<MnemonicError> for RecoveryError {
    fn from(_: MnemonicError) -> Self {
        RecoveryError::Refused
    }
}

/// What the server stores for one user. Nothing in it opens without the phrase and the second factor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shard {
    pub params: KdfParams,
    pub salt: [u8; SALT_LEN],
    pub sealed: String,
}

fn derive(
    entropy: &[u8; mnemonic::ENTROPY_LEN],
    second_factor: &str,
    salt: &[u8; SALT_LEN],
    p: KdfParams,
) -> Result<Kms, RecoveryError> {
    let params = Params::new(p.memory_kib, p.passes, p.lanes, Some(32))
        .map_err(|_| RecoveryError::Refused)?;
    let mut password = Zeroizing::new(Vec::with_capacity(entropy.len() + second_factor.len()));
    // The entropy has a fixed length, so the two parts cannot be shifted against each other.
    password.extend_from_slice(entropy);
    password.extend_from_slice(second_factor.as_bytes());
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(&password, salt, &mut key[..])
        .map_err(|_| RecoveryError::Refused)?;
    Kms::new(vec![(1, *key)]).map_err(|_| RecoveryError::Refused)
}

/// Enroll `user_id`. Returns the shard to store and the phrase to show the user once.
pub fn enroll(
    user_id: &str,
    second_factor: &str,
    params: KdfParams,
) -> Result<(Shard, Zeroizing<String>), RecoveryError> {
    let chars = second_factor.chars().count();
    if !(MIN_SECOND_FACTOR..=MAX_SECOND_FACTOR).contains(&chars) {
        return Err(RecoveryError::Weak(
            "the second factor must be 8 to 256 characters",
        ));
    }
    if !params.at_least_floor() {
        return Err(RecoveryError::Weak("the key cost is below the minimum"));
    }
    seal_new(user_id, second_factor, params)
}

/// Seal a new shard without the cost floor, so tests can build the weak shards the floor must refuse.
fn seal_new(
    user_id: &str,
    second_factor: &str,
    params: KdfParams,
) -> Result<(Shard, Zeroizing<String>), RecoveryError> {
    if user_id.is_empty() {
        return Err(RecoveryError::Weak("a shard needs a user id"));
    }
    let (phrase, entropy) = mnemonic::generate().map_err(|_| RecoveryError::NoRandomness)?;
    let mut salt = [0u8; SALT_LEN];
    getrandom::fill(&mut salt).map_err(|_| RecoveryError::NoRandomness)?;
    let kms = derive(&entropy, second_factor, &salt, params)?;
    let sealed = kms
        .encrypt(KEY_ID, user_id, SENTINEL)
        .map_err(|_| RecoveryError::Refused)?;
    Ok((
        Shard {
            params,
            salt,
            sealed,
        },
        phrase,
    ))
}

/// Check a phrase and second factor against `shard`. `Ok` means both are right for this user.
pub fn verify(
    user_id: &str,
    phrase: &str,
    second_factor: &str,
    shard: &Shard,
) -> Result<(), RecoveryError> {
    let entropy = mnemonic::parse(phrase)?;
    if !shard.params.at_least_floor() {
        return Err(RecoveryError::Refused);
    }
    let kms = derive(&entropy, second_factor, &shard.salt, shard.params)?;
    match kms.decrypt(KEY_ID, user_id, &shard.sealed) {
        Ok(plain) if plain.as_slice() == SENTINEL => Ok(()),
        _ => Err(RecoveryError::Refused),
    }
}

impl Shard {
    /// One line for storage: `v1$memory$passes$lanes$salt$sealed`.
    pub fn encode(&self) -> String {
        format!(
            "v1${}${}${}${}${}",
            self.params.memory_kib,
            self.params.passes,
            self.params.lanes,
            URL_SAFE_NO_PAD.encode(self.salt),
            self.sealed
        )
    }

    pub fn decode(text: &str) -> Option<Shard> {
        let mut parts = text.split('$');
        if parts.next()? != "v1" {
            return None;
        }
        let params = KdfParams {
            memory_kib: parts.next()?.parse().ok()?,
            passes: parts.next()?.parse().ok()?,
            lanes: parts.next()?.parse().ok()?,
        };
        let salt: [u8; SALT_LEN] = URL_SAFE_NO_PAD
            .decode(parts.next()?)
            .ok()?
            .try_into()
            .ok()?;
        let sealed = parts.next()?.to_string();
        if parts.next().is_some() || sealed.is_empty() {
            return None;
        }
        Some(Shard {
            params,
            salt,
            sealed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FACTOR: &str = "correct horse battery";
    const FLOOR: KdfParams = KdfParams::FLOOR;

    fn setup() -> (Shard, String) {
        let (shard, phrase) = enroll("user-1", FACTOR, FLOOR).unwrap();
        (shard, phrase.to_string())
    }

    #[test]
    fn the_right_phrase_and_second_factor_verify() {
        let (shard, phrase) = setup();
        assert_eq!(verify("user-1", &phrase, FACTOR, &shard), Ok(()));
        // Typed sloppily, it still verifies.
        assert_eq!(
            verify(
                "user-1",
                &format!("  {}  ", phrase.to_uppercase()),
                FACTOR,
                &shard
            ),
            Ok(())
        );
    }

    #[test]
    fn either_input_wrong_gives_the_same_refusal() {
        let (shard, phrase) = setup();
        let (_, other_phrase) = setup();
        for (label, p, f) in [
            ("wrong second factor", phrase.as_str(), "correct horse batterz"),
            ("empty second factor", phrase.as_str(), ""),
            ("wrong phrase", other_phrase.as_str(), FACTOR),
            ("bad checksum", "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon zoo", FACTOR),
            ("not a phrase", "hello world", FACTOR),
        ] {
            assert_eq!(verify("user-1", p, f, &shard), Err(RecoveryError::Refused), "{label}");
        }
    }

    #[test]
    fn a_shard_cannot_be_used_for_another_user() {
        let (shard, phrase) = setup();
        assert_eq!(
            verify("user-2", &phrase, FACTOR, &shard),
            Err(RecoveryError::Refused)
        );
    }

    #[test]
    fn a_tampered_or_downgraded_shard_is_refused() {
        let (shard, phrase) = setup();
        let mut edited = shard.clone();
        let mid = edited.sealed.len() / 2;
        let flipped = if edited.sealed.as_bytes()[mid] == b'A' {
            "B"
        } else {
            "A"
        };
        edited.sealed.replace_range(mid..mid + 1, flipped);
        assert_eq!(
            verify("user-1", &phrase, FACTOR, &edited),
            Err(RecoveryError::Refused)
        );
        let mut salted = shard.clone();
        salted.salt[0] ^= 1;
        assert_eq!(
            verify("user-1", &phrase, FACTOR, &salted),
            Err(RecoveryError::Refused)
        );
        // A stored cost below the floor is refused even when everything else is right.
        let weak = Shard {
            params: KdfParams {
                memory_kib: 8,
                passes: 1,
                lanes: 1,
            },
            ..shard
        };
        assert_eq!(
            verify("user-1", &phrase, FACTOR, &weak),
            Err(RecoveryError::Refused)
        );
    }

    #[test]
    fn a_correctly_made_shard_with_a_weak_cost_is_still_refused() {
        let weak = KdfParams {
            memory_kib: 64,
            passes: 1,
            lanes: 1,
        };
        let (shard, phrase) = seal_new("user-1", FACTOR, weak).unwrap();
        // Positive control: the same verification path opens it once the floor is out of the way.
        let kms = derive(
            &mnemonic::parse(&phrase).unwrap(),
            FACTOR,
            &shard.salt,
            weak,
        )
        .unwrap();
        assert!(kms.decrypt(KEY_ID, "user-1", &shard.sealed).is_ok());
        assert_eq!(
            verify("user-1", &phrase, FACTOR, &shard),
            Err(RecoveryError::Refused)
        );
    }

    #[test]
    fn a_sealed_value_that_is_not_the_sentinel_does_not_verify() {
        let (shard, phrase) = setup();
        let kms = derive(
            &mnemonic::parse(&phrase).unwrap(),
            FACTOR,
            &shard.salt,
            FLOOR,
        )
        .unwrap();
        let forged = Shard {
            sealed: kms.encrypt(KEY_ID, "user-1", b"something else").unwrap(),
            ..shard.clone()
        };
        assert_eq!(
            verify("user-1", &phrase, FACTOR, &forged),
            Err(RecoveryError::Refused)
        );
        let genuine = Shard {
            sealed: kms.encrypt(KEY_ID, "user-1", SENTINEL).unwrap(),
            ..shard
        };
        assert_eq!(verify("user-1", &phrase, FACTOR, &genuine), Ok(()));
    }

    #[test]
    fn enrollment_refuses_weak_input() {
        for (label, factor, params) in [
            ("short", "short", FLOOR),
            ("seven", "1234567", FLOOR),
            ("too long", &"x".repeat(257), FLOOR),
            (
                "cheap memory",
                FACTOR,
                KdfParams {
                    memory_kib: 19_455,
                    ..FLOOR
                },
            ),
            ("cheap passes", FACTOR, KdfParams { passes: 1, ..FLOOR }),
            (
                "absurd memory",
                FACTOR,
                KdfParams {
                    memory_kib: (1 << 21) + 1,
                    ..FLOOR
                },
            ),
        ] {
            assert!(
                matches!(enroll("u", factor, params), Err(RecoveryError::Weak(_))),
                "{label}"
            );
        }
        assert!(enroll("u", FACTOR, KdfParams { lanes: 0, ..FLOOR }).is_err());
        assert!(matches!(
            enroll("", FACTOR, FLOOR),
            Err(RecoveryError::Weak(_))
        ));
        assert!(enroll("u", &"x".repeat(256), FLOOR).is_ok());
        assert!(enroll("u", "12345678", FLOOR).is_ok());
    }

    #[test]
    fn two_enrollments_differ_in_salt_phrase_and_seal() {
        let (a, pa) = enroll("u", FACTOR, FLOOR).unwrap();
        let (b, pb) = enroll("u", FACTOR, FLOOR).unwrap();
        assert_ne!(a.salt, b.salt);
        assert_ne!(a.sealed, b.sealed);
        assert_ne!(pa.as_str(), pb.as_str());
    }

    #[test]
    fn the_stored_form_round_trips_and_rejects_junk() {
        let (shard, phrase) = setup();
        let text = shard.encode();
        let back = Shard::decode(&text).unwrap();
        assert_eq!(back, shard);
        assert_eq!(verify("user-1", &phrase, FACTOR, &back), Ok(()));
        for junk in [
            "",
            "v2$1$2$3$AAAA$x",
            "v1$a$2$1$AAAA$x",
            "v1$19456$2$1$short$x",
            &format!("{text}$extra"),
            "v1$19456$2$1$AAAAAAAAAAAAAAAAAAAAAA$",
        ] {
            assert_eq!(Shard::decode(junk), None, "{junk}");
        }
    }

    #[test]
    fn the_shard_never_contains_the_phrase_or_second_factor() {
        let (shard, phrase) = setup();
        let stored = shard.encode();
        assert!(!stored.contains(FACTOR));
        let longest = phrase.split(' ').max_by_key(|w| w.len()).unwrap();
        assert!(longest.len() >= 6 && !stored.contains(longest), "{longest}");
    }
}
