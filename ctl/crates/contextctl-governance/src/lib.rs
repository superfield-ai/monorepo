//! Governed corrections over `contextctl`: proposals with independent
//! acceptance, outcome feedback with lineage, and evidence clustering.
//!
//! This crate sits above `contextctl` and is depended on by nothing that ships
//! in the workspace binaries. Keeping it out of `forge-flowd`'s link graph
//! keeps forgectl's library test executable within its debug-info budget.

pub mod cluster;
pub mod feedback;
pub mod proposals;
