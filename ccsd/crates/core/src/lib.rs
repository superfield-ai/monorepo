//! ccsd-core: sealed secret store, envelope AEAD, KEK management, audit signing,
//! and multisig verification.
//!
//! This is the privileged process. It owns the unsealed key material and has
//! no network listener and no JSON parser for untrusted input.
//!
//! Implemented so far: the local Unix socket daemon in [`daemon`], the
//! in-memory key operations in [`keys`], and the runtime policy, journal,
//! denial latch and signed audit subset in [`policy`], [`journal`], [`latch`],
//! [`audit`] and [`runtime`], and the software-sealed development vault in
//! [`seal`] and [`vault`], and the provider mint and revoke contract in
//! [`provider`] (proven against a local fake provider only), and the
//! per-request proxy authorization and static-key broker path in
//! [`runtime`] and [`broker`] (proven against in-process fixtures only). The runtime subset
//! is a library: no wire message reaches it yet. Hardened sealing, Tier 2
//! custody, approval, and any real provider adapter are not implemented.

pub mod audit;
pub mod broker;
pub mod codec;
pub mod daemon;
pub mod journal;
pub mod keys;
pub mod latch;
pub mod policy;
pub mod provider;
pub mod proxy;
pub mod runtime;
pub mod seal;
pub mod vault;
