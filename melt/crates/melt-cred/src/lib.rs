//! Credentials and keys. Blueprint domains: DATA, AUTH, WORKER.
//!
//! Built so far: `kms` (envelope encryption, per-key derivation, versions, rotation, short key cache) and `keyfile` (master keys from a permission-checked file).
//! `shamir` (M-of-N key splitting with checksummed shares and a verifier) and
//! `assembly` (a time-bounded, audited session that rebuilds a key once, for one use).
//! `ccsd` (a client for the CCSD `ccsd` daemon: P-256 key create, inspect, and sign over its socket). It links `ccsd-protocol` for the wire format.
//! Not built yet: leases, revocation, audit log, the local socket, Vault and Bitwarden import.

pub mod assembly;
pub mod ccsd;
pub mod keyfile;
pub mod kms;
pub mod policy;
pub mod shamir;

// Hero Pass proposal modules are inert; no production registration.
pub mod hero_pass;
