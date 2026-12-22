//! The off-host audit sink, its independent verifier and the audit shipper
//! (ADR 0011, ADR 0023, ADR 0024).
//!
//! [`sink`] holds the [`sink::AuditSink`] trait, a write-once local
//! implementation and a socket pair ([`sink::SinkServer`], [`sink::RemoteSink`]).
//! [`verifier`] reads retained records back from a sink, checks the ES256
//! signatures and the hash chain, and signs a receipt through core's receipt
//! issuer only for a record it confirmed. [`verifier_server`] puts that behind
//! a socket the shipper can ask. [`shipper`] carries core's records to the
//! sink and the receipt back to core. A real object-lock store is an adapter
//! behind the sink trait and is not built. [`programs`] holds each binary of
//! this crate as a library entry point.

pub mod alarm_watch;
pub mod checkpoint_service;
pub mod frozen_store;
pub mod programs;
pub mod shipper;
pub mod sink;
pub mod verifier;
pub mod verifier_server;
