//! Portable state and retained history for `contextctl` namespaces
//! (`ctx-retention-export`, `docs/contextctl/architecture.md` §§4, 12.1, 12.2).
//!
//! [`backup`] exports a manifested copy of a namespace and restores one through
//! staging under the destination's purge overlay. [`retention`] ages source,
//! projection, delivery and execution history under independent policies.
//! Both drive the store only through `contextctl`'s public API.

pub mod backup;
pub mod retention;
