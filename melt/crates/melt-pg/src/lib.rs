//! A thin blocking Postgres layer over `postgres-protocol`, the bought wire codec. Parameterized queries only.
//!
//! Blueprint domain: DATA. The codec encodes and parses every message and runs SCRAM-SHA-256 with SASLprep. This crate
//! keeps what Melt owns: the blocking `Connection` its callers use, its transaction guard, the pool and its async
//! checkout, the three-role `Pools`, LISTEN/NOTIFY, and TLS trust. `Connection::connect_tls` and `Pool::with_tls` add
//! TLS through `rustls`, with an explicit certificate authority and no fallback to plain text. Plain `connect` is for a
//! trusted network only. `ConnectOptions::from_config` reads the `MELT_DB_*` keys from a `melt_core::Config`. Design: `docs/design/pg.md`.

mod config;
mod conn;
pub mod escape;
mod grants;
mod pool;
mod tls;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use postgres_protocol::authentication::sasl::{ChannelBinding, ScramSha256};
use sha2::Sha256;

pub use config::{CredentialMode, DbDefaults, CONFIG_KEYS};
pub use conn::{ConnectOptions, Connection, Notification, PgError, Rows, Transaction};
pub use grants::{Grants, Rights};
pub use pool::{
    Clock, Pool, PoolSetError, Pooled, Pools, DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_LIFETIME,
};
pub use tls::{TlsConfig, TlsError};

/// A SCRAM-SHA-256 verifier of `password`, in the form Postgres stores in `pg_authid.rolpassword`, with a fresh random
/// salt. Postgres stores a verifier it is given in place of a password unchanged, so a caller can set a role's password
/// without sending it and then compare the stored text with what it sent. The codec computes it ("Buy versus build",
/// step 5: SCRAM is never hand-written).
pub fn scram_verifier(password: &str) -> String {
    postgres_protocol::password::scram_sha_256(password.as_bytes())
}

/// Whether `verifier`, a `pg_authid.rolpassword` text, is a SCRAM-SHA-256 verifier of `password`. False for any other
/// stored form, and for an iteration count above the codec's limit.
///
/// The codec does the SCRAM ("Buy versus build", step 5). Its client derives the keys from `password` with the
/// verifier's salt and iteration count, in one exchange played here with no server, and accepts the server's closing
/// signature only when it was made with the server key those derive. Here it is made with the verifier's server key, so
/// the codec accepts it exactly when the two keys are the same. The one step made here is that HMAC, over the exchange's
/// three messages as RFC 5802 joins them.
pub fn scram_verifier_matches(password: &str, verifier: &str) -> bool {
    try_match(password, verifier).unwrap_or(false)
}

fn try_match(password: &str, verifier: &str) -> Option<bool> {
    let (parameters, keys) = verifier.strip_prefix("SCRAM-SHA-256$")?.split_once('$')?;
    let (iterations, salt) = parameters.split_once(':')?;
    let iterations: u32 = iterations.parse().ok()?;
    let server_key = STANDARD.decode(keys.split_once(':')?.1).ok()?;
    let mut client = ScramSha256::new(password.as_bytes(), ChannelBinding::unsupported());
    // The client's first message is the channel binding header `n,,` and then `n=,r=<nonce>`.
    let first = std::str::from_utf8(client.message()).ok()?;
    let bare = first.strip_prefix("n,,")?.to_string();
    let nonce = bare.strip_prefix("n=,r=")?;
    // A server's nonce begins with the client's.
    let challenge = format!("r={nonce}melt,s={salt},i={iterations}");
    client.update(challenge.as_bytes()).ok()?;
    let proof = std::str::from_utf8(client.message()).ok()?;
    let exchange = format!("{bare},{challenge},{}", proof.rsplit_once(",p=")?.0);
    let mut mac = Hmac::<Sha256>::new_from_slice(&server_key).ok()?;
    mac.update(exchange.as_bytes());
    let closing = format!("v={}", STANDARD.encode(mac.finalize().into_bytes()));
    Some(client.finish(closing.as_bytes()).is_ok())
}

#[cfg(test)]
mod tests {
    use super::{scram_verifier, scram_verifier_matches};

    #[test]
    fn a_scram_verifier_matches_its_own_password_and_no_other() {
        let v = scram_verifier("init-host-pw");
        assert!(scram_verifier_matches("init-host-pw", &v));
        for other in ["init-host-pW", "init-host-pw ", "", "another"] {
            assert!(!scram_verifier_matches(other, &v), "{other:?}");
        }
        // melt-cli's init-host tests match verifiers a real server stored. Here every malformed or other stored form is
        // refused.
        let salt_and_keys = v.split_once(':').unwrap().1;
        for stored in [
            String::new(),
            "md5d41d8cd98f00b204e9800998ecf8427e".into(),
            "init-host-pw".into(),
            "SCRAM-SHA-256$".into(),
            "SCRAM-SHA-256$4096".into(),
            "SCRAM-SHA-256$4096:c2FsdA==$nokeys".into(),
            format!("SCRAM-SHA-256$x:{salt_and_keys}"),
            // The same salt and keys under another iteration count.
            format!("SCRAM-SHA-256$4095:{salt_and_keys}"),
            format!("SCRAM-SHA-256$4000000000:{salt_and_keys}"),
        ] {
            assert!(
                !scram_verifier_matches("init-host-pw", &stored),
                "{stored:?}"
            );
        }
    }

    #[test]
    fn a_scram_verifier_has_the_stored_form_a_fresh_salt_and_never_the_password() {
        let (a, b) = (
            super::scram_verifier("init-host-pw"),
            super::scram_verifier("init-host-pw"),
        );
        assert!(a.starts_with("SCRAM-SHA-256$4096:"), "{a}");
        assert_ne!(a, b, "each verifier has its own salt");
        assert!(!a.contains("init-host-pw"));
    }
}
