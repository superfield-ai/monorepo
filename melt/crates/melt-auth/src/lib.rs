//! Authentication and authorization. Blueprint domains: AUTH, WORKER.
//!
//! Built so far: `token` (ES256 tokens with a pinned algorithm, four credential classes, capped lifetimes) and
//! `authenticator` (durable revocation, single-use delegated tokens, principals and scopes).
//! `ratelimit` (token buckets and progressive delay for the login path), and
//! `agents` (registry and issuance path, human-only, audited, revoke-on-change), and
//! `twins` (credentials good for one digital twin only, revoked at teardown).
//! `mnemonic` (BIP-39 recovery phrases) and `recovery` (the shard: phrase plus second factor through Argon2id).
//! `recovery_flow` (storage, audited recovery, revoke and notify devices, single-use re-enrollment grant).
//! `support_recovery` (M-of-N operator approval, a waiting period, and a cancel window for the person).
//! `purge` (one maintenance pass for expired ledger, token, and grant rows).
//! `challenge` (one-time ES256 proof-of-possession challenges for a named P-256 key, single use across processes).
//! `session` (browser sessions: a signed user token in an HttpOnly, Secure, SameSite=Strict cookie, revocation checked on every request).
//! `passkey` (WebAuthn registration and assertion through the bought `webauthn_rp` verifier; Melt keeps the storage, configuration, rate limit, and audit).
//! `password` (the primary credential since the owner decision of 7 November 2026: Argon2id hashes, an administrator
//! bootstrapped from CCSD, admin-issued one-time passwords, restricted sessions until rotation, no self sign-up).

pub mod agents;
pub mod authenticator;
pub mod challenge;
pub mod mnemonic;
pub mod passkey;
pub mod password;
pub mod purge;
pub mod ratelimit;
pub mod recovery;
pub mod recovery_flow;
pub mod session;
pub mod support_recovery;
pub mod token;
pub mod twins;
