//! Authentication and authorization. Blueprint domains: AUTH, WORKER.
//!
//! Built so far: `token` (ES256 tokens with a pinned algorithm, four credential classes, capped lifetimes).
//! Not built yet: revocation, the request authenticator, passkeys, cookies, rate limits, recovery, M-of-N.

pub mod token;
