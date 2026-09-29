//! Credentials and keys. Blueprint domains: DATA, AUTH, WORKER.
//!
//! Built so far: `kms` (envelope encryption, per-key derivation, versions, rotation, short key cache) and `keyfile` (master keys from a permission-checked file).
//! Not built yet: leases, revocation, audit log, Shamir splits, the local socket, Vault and Bitwarden import.

pub mod keyfile;
pub mod kms;
