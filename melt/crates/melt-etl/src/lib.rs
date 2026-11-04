//! Journaled, resumable ingestion. Blueprint domains: ETL (and the base of IMAP-ETL).
//!
//! The cursor advances only after the data is durably persisted, in the same transaction. The sink is idempotent,
//! so a replay never duplicates. A change in the source's identity opens a new epoch and keeps the old data.
//! A poison item is quarantined or halts the stream, never silently dropped. Every run is in the ledger, every
//! batch has a manifest, and reconciliation can prove nothing went missing.

pub mod csv;
pub mod http;
pub mod imap;
pub mod reconcile;
pub mod runner;
pub mod source;
pub mod store;

pub use runner::{Budget, Config, EtlError, Hooks, NoHooks, PoisonPolicy, Report, Runner, Status};
pub use source::{Cursor, Fetched, Item, Source, SourceError, VecSource};
