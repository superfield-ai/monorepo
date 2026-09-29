//! Authentication and authorization. Blueprint domains: AUTH, WORKER.
//!
//! Built so far: `token` (ES256 tokens with a pinned algorithm, four credential classes, capped lifetimes) and
//! `authenticator` (durable revocation, single-use delegated tokens, principals and scopes).
//! `ratelimit` (token buckets and progressive delay for the login path), and
//! `agents` (registry and issuance path, human-only, audited, revoke-on-change), and
//! `twins` (credentials good for one digital twin only, revoked at teardown).
//! `mnemonic` (BIP-39 recovery phrases) and `recovery` (the shard: phrase plus second factor through Argon2id).
//! `recovery_flow` (storage, audited recovery, revoke and notify devices, single-use re-enrollment grant).
//! Not built yet: passkeys, cookies, M-of-N support recovery.

pub mod agents;
pub mod authenticator;
pub mod mnemonic;
pub mod ratelimit;
pub mod recovery;
pub mod recovery_flow;
pub mod token;
pub mod twins;
