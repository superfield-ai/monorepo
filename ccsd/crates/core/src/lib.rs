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
//! [`runtime`] and [`broker`] (proven against in-process fixtures only), and
//! the TLS-terminating proxy transport in [`proxy`]. Since 27 October 2026
//! (Hero Pass, a non-deployable prototype) the daemon also dispatches the
//! `ccsd-protocol` control messages (types 32 to 57) to a [`runtime::Runtime`]
//! when one is attached with [`daemon::Daemon::with_runtime`]; the `ccsd`
//! binary attaches none and answers them `Unavailable`. Hardened sealing,
//! Tier 2 custody, approval, and any real provider adapter are not implemented.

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
