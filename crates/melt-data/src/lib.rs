//! Data layer. Blueprint domains: DATA, PRUNE.
//!
//! Built so far: `init` (layer one, databases and roles), `schema` (layer two, the property graph tables), `registry`,
//! `audit`, `migrate`, and `flags` (database feature flags and the four-stage pruning pipeline).

pub mod audit;
pub mod flags;
pub mod init;
pub mod jsonschema;
pub mod migrate;
pub mod registry;
pub mod schema;
