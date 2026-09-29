//! Data layer. Blueprint domains: DATA, PRUNE.
//!
//! Built so far: `init` (layer one, databases and roles) and `schema` (layer two, the property graph tables).

pub mod audit;
pub mod init;
pub mod jsonschema;
pub mod migrate;
pub mod registry;
pub mod schema;
