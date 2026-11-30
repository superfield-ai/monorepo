//! Helpers for testing password sign-in (`melt_auth::password`, owner decision of 7 November 2026).
//!
//! An app drives its own password routes against the real `melt_auth::password` store and a real Postgres. These
//! helpers make the passwords and request bodies, and scan what the app stored, logged, or answered for the
//! plaintext. Nothing on the server side is replaced.
//!
//! - [`generate`] makes a random password that meets the default policy.
//! - [`sign_in_json`] and [`rotate_json`] build request bodies an app's routes may take.
//! - [`scan`] looks for a password in any text, as itself, lowercased, in hex, and in base64 or base64url, the
//!   forms a careless store or log would hold. [`assert_absent`] fails the test when one is found, and its message
//!   names the place and the form, never the password.
//! - [`store_rotated_admin`] (feature `password-admin`, tests only) stores an administrator who has rotated, in a given
//!   pool, without CCSD, so a test can sign in as one with `Passwords::sign_in` and call `Passwords::create_user`. The
//!   production path, `Passwords::bootstrap_admin`, still takes only a CCSD client: this helper is outside melt-auth
//!   and reaches no binary.

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use serde_json::json;

const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789-_";

/// A random password of `len` characters from a 58-character alphabet. At 24 characters it carries about 140 bits.
/// The default policy's minimum is 15.
pub fn generate(len: usize) -> String {
    let mut raw = vec![0u8; len];
    getrandom::fill(&mut raw).expect("randomness");
    // 256 is not a multiple of 58, so a small bias remains. A test password needs no more.
    raw.iter()
        .map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char)
        .collect()
}

/// `{"subject": ..., "password": ...}`.
pub fn sign_in_json(subject: &str, password: &str) -> String {
    json!({ "subject": subject, "password": password }).to_string()
}

/// `{"current": ..., "new": ...}`.
pub fn rotate_json(current: &str, new: &str) -> String {
    json!({ "current": current, "new": new }).to_string()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The forms of `password` [`scan`] looks for, each with its name.
pub fn plaintext_forms(password: &str) -> Vec<(&'static str, String)> {
    byte_forms(password.as_bytes())
        .into_iter()
        .map(|(name, form)| (name, String::from_utf8_lossy(&form).into_owned()))
        .collect()
}

/// [`plaintext_forms`] of a secret that need not be text, as bytes. Bytes that are not UTF-8 have only their ASCII
/// letters lowercased.
pub fn byte_forms(secret: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    let lowercase = match std::str::from_utf8(secret) {
        Ok(text) => text.to_lowercase().into_bytes(),
        Err(_) => secret.to_ascii_lowercase(),
    };
    vec![
        ("plaintext", secret.to_vec()),
        ("lowercase", lowercase),
        ("hex", hex(secret).into_bytes()),
        ("base64", STANDARD.encode(secret).into_bytes()),
        (
            "base64 unpadded",
            STANDARD_NO_PAD.encode(secret).into_bytes(),
        ),
        ("base64url", URL_SAFE_NO_PAD.encode(secret).into_bytes()),
    ]
}

/// The names of the forms of `password` found in `haystack`, compared case-insensitively. Empty when none is.
pub fn scan(haystack: &str, password: &str) -> Vec<&'static str> {
    let hay = haystack.to_lowercase();
    plaintext_forms(password)
        .into_iter()
        .filter(|(_, form)| !form.is_empty() && hay.contains(&form.to_lowercase()))
        .map(|(name, _)| name)
        .collect()
}

/// Panic when any form of `password` is in `haystack`. `place` names where the text came from, such as
/// "password_credentials" or "the error". The message never holds the password.
pub fn assert_absent(place: &str, haystack: &str, password: &str) {
    let found = scan(haystack, password);
    assert!(
        found.is_empty(),
        "the password appears in {place} as {}",
        found.join(", ")
    );
}

/// Store `subject` as an administrator who has rotated their password, in the app database `pool` connects to as
/// the app role, and return the password. The row is the one `Passwords::rotate` leaves: Argon2id at melt-auth's
/// floor (`KdfParams::FLOOR`), with a random salt, not must-rotate. `created_by` is `melt-test`, so the row is never
/// the bootstrap administrator, and `Passwords::bootstrap_admin` still runs once. The table must exist
/// (`melt_auth::password::apply`). Feature `password-admin`, tests only: never turn it on in a normal dependency.
#[cfg(feature = "password-admin")]
pub fn store_rotated_admin(
    pool: &melt_pg::Pool,
    subject: &str,
) -> Result<String, melt_pg::PgError> {
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::{Algorithm, Argon2, Params, Version};
    use melt_auth::recovery::KdfParams;

    let password = generate(24);
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).expect("randomness");
    let salt = SaltString::encode_b64(&salt).expect("salt");
    let cost = KdfParams::FLOOR;
    let params = Params::new(cost.memory_kib, cost.passes, cost.lanes, None).expect("argon2 cost");
    let phc = Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password(password.as_bytes(), &salt)
        .expect("argon2 hash")
        .to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
        .to_string();
    pool.get(std::time::Duration::from_secs(5))?.query(
        "insert into password_credentials (subject, phc, must_rotate, admin, created_by, created_at, rotated_at) \
         values ($1, $2, false, true, 'melt-test', $3::bigint, $3::bigint)",
        &[Some(subject), Some(&phc), Some(&now)],
    )?;
    Ok(password)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_passwords_are_random_and_from_the_alphabet() {
        let a = generate(24);
        let b = generate(24);
        assert_eq!(a.chars().count(), 24);
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| ALPHABET.contains(&c)));
    }

    #[test]
    fn the_scan_finds_every_form_and_nothing_else() {
        let pw = "Tr0ub4dor&3-horse";
        assert_eq!(scan("nothing here", pw), Vec::<&str>::new());
        assert!(scan(&format!("x{pw}y"), pw).contains(&"plaintext"));
        assert!(scan(&hex(pw.as_bytes()).to_uppercase(), pw).contains(&"hex"));
        assert!(scan(&STANDARD.encode(pw), pw).contains(&"base64"));
        assert!(scan(&URL_SAFE_NO_PAD.encode(pw), pw).contains(&"base64url"));
    }

    #[test]
    fn a_secret_that_is_not_text_has_every_encoded_form() {
        let secret = [0xff, b'A', 0x00, b'b', 0xfe];
        let forms = byte_forms(&secret);
        assert_eq!(forms[0], ("plaintext", secret.to_vec()));
        assert_eq!(forms[1].1, [0xff, b'a', 0x00, b'b', 0xfe]);
        assert_eq!(forms[2].1, b"ff410062fe".to_vec());
        assert_eq!(forms[3].1, STANDARD.encode(secret).into_bytes());
        let text: Vec<_> = plaintext_forms("PassWord-1")
            .into_iter()
            .map(|(name, form)| (name, form.into_bytes()))
            .collect();
        assert_eq!(text, byte_forms(b"PassWord-1"));
    }

    #[test]
    #[should_panic(expected = "the password appears in the store as plaintext")]
    fn assert_absent_names_the_place_and_never_the_password() {
        assert_absent("the store", "row: hunter2hunter2", "hunter2hunter2");
    }

    #[test]
    fn bodies_are_json() {
        let v: serde_json::Value = serde_json::from_str(&sign_in_json("alice", "p\"w")).unwrap();
        assert_eq!(v["password"], "p\"w");
        let v: serde_json::Value = serde_json::from_str(&rotate_json("a", "b")).unwrap();
        assert_eq!(
            (v["current"].as_str(), v["new"].as_str()),
            (Some("a"), Some("b"))
        );
    }
}
