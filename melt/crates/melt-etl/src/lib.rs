//! Journaled, resumable ingestion. Blueprint domains: ETL (and the base of IMAP-ETL).
//!
//! The cursor advances only after the data is durably persisted, in the same transaction. The sink is idempotent,
//! so a replay never duplicates. A change in the source's identity opens a new epoch and keeps the old data.
//! A poison item is quarantined or halts the stream, never silently dropped. Every run is in the ledger, every
//! batch has a manifest, and reconciliation can prove nothing went missing.
//!
//! The `store` feature, on by default, holds everything that needs Postgres and the KMS: `runner`, `store`, and
//! `reconcile`. With `default-features = false`, the sources and their contract (`source`, `http`, `csv`, and `imap`
//! when that feature is on) and the runner's `Config` build with no melt-pg and no melt-cred in the tree, so a database-free worker can list
//! a source (melt/docs/design/etl.md).
//!
//! The `imap` feature, on by default, holds the IMAP source (`imap`) and its client, async-imap. Off, no async-imap
//! and no pin-utils enter the tree (RUSTSEC-2026-0441, melt/docs/decisions.md).
//!
//! A Melt app that lists items and then downloads each body calls `http::fetch_item` (or
//! `HttpApiSource::fetch_item`). It carries the source's retry bound, backoff and `Retry-After` (ETL-P-004) and a
//! byte cap whose excess is never read into memory (ETL-D-005), so no app writes its own attempt loop.
//!
//! A source whose cursor is an opaque provider token, such as a Microsoft Graph drive delta feed
//! (`graph::GraphDeltaSource`), implements `TokenSource` and runs through `Runner::run_tokens`.

pub mod config;
pub mod csv;
pub mod graph;
pub mod http;
#[cfg(feature = "imap")]
pub mod imap;
#[cfg(feature = "store")]
pub mod reconcile;
#[cfg(feature = "store")]
pub mod runner;
pub mod source;
#[cfg(feature = "store")]
pub mod store;

pub use config::{Budget, Config, PoisonPolicy};
pub use http::{fetch_item, ItemBody, ItemFetcher};
#[cfg(feature = "store")]
pub use runner::{EtlError, Hooks, NoHooks, Report, Runner, Status, TokenReport};
pub use source::{
    token_digest, Continuation, Cursor, Fetched, Item, Source, SourceError, TokenError, TokenPage,
    TokenSource, VecSource,
};
