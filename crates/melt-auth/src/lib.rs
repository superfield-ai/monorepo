//! Authentication and authorization. Blueprint domains: AUTH, WORKER.
//!
//! Built so far: `token` (ES256 tokens with a pinned algorithm, four credential classes, capped lifetimes) and
//! `authenticator` (durable revocation, single-use delegated tokens, principals and scopes).
//! `ratelimit` (token buckets and progressive delay for the login path), and
//! `agents` (registry and issuance path, human-only, audited, revoke-on-change), and
//! `twins` (credentials good for one digital twin only, revoked at teardown).
//! Not built yet: passkeys, cookies, recovery, M-of-N.

pub mod agents;
pub mod authenticator;
pub mod ratelimit;
pub mod token;
pub mod twins;
