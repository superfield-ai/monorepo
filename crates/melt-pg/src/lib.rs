//! Postgres wire protocol client. Parameterized queries only. Replaces sqlx and tokio-postgres.
//!
//! Blueprint domain: DATA. Authentication is SCRAM-SHA-256 only. `Connection::connect_tls` and `Pool::with_tls` add
//! TLS through `rustls`, with an explicit certificate authority and no fallback to plain text. Plain `connect` is for
//! a trusted network only.

mod base64;
mod conn;
pub mod escape;
mod pool;
mod proto;
mod scram;
mod tls;

pub use conn::{ConnectOptions, Connection, Notification, PgError, Rows};
pub use pool::{Pool, PoolSetError, Pooled, Pools};
pub use tls::{TlsConfig, TlsError};
