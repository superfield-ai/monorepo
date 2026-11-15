//! The off-host audit sink and its independent verifier (ADR 0011, ADR 0023).
//!
//! [`sink`] holds the [`sink::AuditSink`] trait, a write-once local
//! implementation and a socket pair ([`sink::SinkServer`], [`sink::RemoteSink`]).
//! [`verifier`] reads retained records back from a sink, checks the ES256
//! signatures and the hash chain, and signs a receipt through core's receipt
//! issuer only for a record it confirmed. A real object-lock store is an
//! adapter behind the trait and is not built.

pub mod sink;
pub mod verifier;
