//! A thin blocking Postgres layer over `postgres-protocol`, the bought wire codec. Parameterized queries only.
//!
//! Blueprint domain: DATA. The codec encodes and parses every message and runs SCRAM-SHA-256 with SASLprep. This crate
//! keeps what Melt owns: the blocking `Connection` its callers use, its transaction guard, the pool and its async
//! checkout, the three-role `Pools`, LISTEN/NOTIFY, and TLS trust. `Connection::connect_tls` and `Pool::with_tls` add
//! TLS through `rustls`, with an explicit certificate authority and no fallback to plain text. Plain `connect` is for a
//! trusted network only. `ConnectOptions::from_config` reads the `MELT_DB_*` keys from a `melt_core::Config`. Design: `docs/design/pg.md`.

mod config;
mod conn;
pub mod escape;
mod grants;
mod pool;
mod tls;

pub use config::{CredentialMode, DbDefaults, CONFIG_KEYS};
pub use conn::{ConnectOptions, Connection, Notification, PgError, Rows, Transaction};
pub use grants::{Grants, Rights};
pub use pool::{Pool, PoolSetError, Pooled, Pools};
pub use tls::{TlsConfig, TlsError};
