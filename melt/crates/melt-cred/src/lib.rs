//! Credentials and keys. Blueprint domains: DATA, AUTH, WORKER.
//!
//! Built so far: `kms` (envelope encryption, per-key derivation, versions, rotation, short key cache), `chunk` (large
//! content sealed in bounded chunks, one envelope each) and `keyfile` (master keys from a permission-checked file).
//! `shamir` (M-of-N key splitting with checksummed shares and a verifier) and
//! `assembly` (a time-bounded, audited session that rebuilds a key once, for one use).
//! `ccsd` (a client for the CCSD `ccsd` daemon: P-256 key create, inspect, and sign over its socket). It links `ccsd-protocol` for the wire format.
//! `lease` (scoped, short-lived leases on secrets held sealed under the KMS, bound to a kernel uid, with expiry and
//! revoke) and `socket` (the local Unix socket that serves leases and identifies each peer by `SO_PEERCRED`).
//! The socket hands one `AuditRecord` per request to a fallible `AuditSink` before each reply, and fails ISSUE and
//! READ closed when the sink errs. melt-cred keeps no audit store itself: `melt deploy scheduler` supplies a
//! durable hash-chained file (`melt-cli/src/replica_credentials.rs`, `LeaseAuditLog`).
//! Not built yet: a durable audit log of melt-cred's own, Vault and Bitwarden import.

pub mod assembly;
pub mod ccsd;
pub mod chunk;
pub mod keyfile;
pub mod kms;
pub mod lease;
pub mod policy;
pub mod shamir;
pub mod socket;

/// The wrapper [`kms::Kms`] returns plaintext in. It is cleared when dropped.
pub use zeroize::Zeroizing;

// Plan: melt-runtime-credential-orchestration, ccsd-bind-session-to-container, ccsd-container-log-adapter
// Intent: Melt composes starts but CCSD owns activation and monitor authority; consumers read one contract.
// Approach: re-export CCSD protocol proposals through the existing ccsd-protocol dependency.
// Status: proposed scaffold; re-exports types only, issues no request, credential, signature or session.
pub use ccsd_protocol::binding;
pub use ccsd_protocol::log_monitor;
