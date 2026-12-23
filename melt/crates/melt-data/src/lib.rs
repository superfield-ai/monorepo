//! Data layer. Blueprint domains: DATA, PRUNE.
//!
//! Built so far: `init` (layer one, databases and roles), `schema` (the property graph tables),
//! `converge` (the schema migration: it compares the wanted schema with the live catalog), `seed` (the older
//! compiled-in statement program, for applications not yet moved to `converge`), `moves` (data moves as a
//! versioned, journaled, batched background job), `registry`, `audit`, `flags` (database feature flags
//! and the four-stage pruning pipeline), and `prune` (usage signals, the dormant-by-design annotation,
//! and the pruning candidate report).
//!
//! There is no numbered chain of schema migrations (DATA-P-012 to DATA-P-014, DATA-D-017, DATA-D-018).

pub mod audit;
pub mod converge;
pub mod flags;
pub mod init;
pub mod jsonschema;
pub mod moves;
pub mod provision;
pub mod prune;
pub mod registry;
pub mod schema;
pub mod seed;
