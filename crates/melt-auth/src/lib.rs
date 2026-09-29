//! Authentication and authorization. Blueprint domains: AUTH, WORKER.
//!
//! Built so far: `token` (ES256 tokens with a pinned algorithm, four credential classes, capped lifetimes) and
//! `authenticator` (durable revocation, single-use delegated tokens, principals and scopes).
//! Not built yet: passkeys, cookies, rate limits, recovery, M-of-N.

pub mod authenticator;
pub mod token;
