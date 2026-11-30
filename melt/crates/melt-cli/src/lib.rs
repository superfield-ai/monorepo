//! The parts of the `melt` command that have a library surface: the checks of what a dev run left.
//!
//! - [`dev_leak`]: `melt dev scan` and `melt dev private-keys`.
//! - [`dev_clean`]: `melt dev check-clean`.
//!
//! Canonical doc: "Dev run checks" in `melt/docs/design/deploy.md`.

pub mod dev_clean;
pub mod dev_leak;
