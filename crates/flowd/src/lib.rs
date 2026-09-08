//! flowd's library half — everything `src/main.rs` wires together, exposed
//! as a library so `tests/` (integration tests exercising a real installed
//! layout) and `crates/flowd/src/*`'s own unit tests can reach it without a
//! subprocess. See `docs/technical/daemon.md` and `docs/technical/flowd.md`
//! for what flowd is; this crate's module doc comments say what
//! `flowd-bound-scaffold` specifically ported/built/deferred.

pub mod capability;
pub mod config;
pub mod ledger;
pub mod network;
pub mod peercred;
pub mod proxy;
pub mod reconcile;
pub mod secrets;
pub mod selfcheck;
pub mod server;
pub mod spawn;
