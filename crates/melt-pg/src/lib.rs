//! Postgres wire protocol client. Parameterized queries only. Replaces sqlx and tokio-postgres.
//!
//! Blueprint domain: DATA. Authentication is SCRAM-SHA-256 only. TLS is not yet implemented,
//! so use it only on a trusted network until `rustls` support lands.

mod base64;
mod conn;
pub mod escape;
mod pool;
mod proto;
mod scram;

pub use conn::{ConnectOptions, Connection, Notification, PgError, Rows};
pub use pool::{Pool, PoolSetError, Pooled, Pools};
