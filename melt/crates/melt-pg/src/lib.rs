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

pub use config::{CredentialMode, DbDefaults, CONFIG_KEYS};
pub use conn::{ConnectOptions, Connection, Notification, PgError, Rows, Transaction};
pub use grants::{Grants, Rights};
pub use pool::{Pool, PoolSetError, Pooled, Pools};
pub use tls::{TlsConfig, TlsError};

/// A SCRAM-SHA-256 verifier of `password`, in the form Postgres stores in `pg_authid.rolpassword`, with a fresh random
/// salt. Postgres stores a verifier it is given in place of a password unchanged, so a caller can set a role's password
/// without sending it and then compare the stored text with what it sent. The codec computes it ("Buy versus build",
/// step 5: SCRAM is never hand-written).
pub fn scram_verifier(password: &str) -> String {
    postgres_protocol::password::scram_sha_256(password.as_bytes())
}

#[cfg(test)]
mod tests {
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
