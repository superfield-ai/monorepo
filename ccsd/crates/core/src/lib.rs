//! credd-core: sealed secret store, envelope AEAD, KEK management, audit signing,
//! and multisig verification.
//!
//! This is the privileged process. It owns the unsealed key material and has
//! no network listener and no JSON parser for untrusted input.
//!
//! Implemented so far: the local Unix socket daemon in [`daemon`] and the
//! in-memory key operations in [`keys`]. The durable store,
//! sealing, audit, and approval parts are not implemented.

pub mod daemon;
pub mod keys;
