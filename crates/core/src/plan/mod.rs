//! The plan store: the ledger as a directory of YAML files under its own git
//! repository, rather than one opaque bincode blob.
//!
//! `Database::load` and `Database::save` keep their signatures and delegate
//! here, so nothing above `crates/core/src/db.rs` knows the store changed.
//!
//! Submodules land one per implementation step; only the ones whose files
//! exist are declared, so the tree always compiles.

pub mod schema;
pub mod yaml;
