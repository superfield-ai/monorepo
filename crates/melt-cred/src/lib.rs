//! Credentials and keys. Blueprint domains: DATA, AUTH, WORKER.
//!
//! Built so far: `kms`, envelope encryption with per-key derivation, versions, rotation, and a short key cache.
//! Not built yet: leases, revocation, audit log, Shamir splits, the local socket, Vault and Bitwarden import.

pub mod kms;
