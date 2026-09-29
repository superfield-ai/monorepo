//! Runbooks: safe upgrades through ci, then stage, then prod. Design: docs/design/runbooks.md.
//!
//! A runbook is a valid workctl flow using a small subset of its fields. This crate parses one, checks that it
//! keeps the fixed step catalog and the ci, stage, prod promotion chain, and builds the exemplar.
//! Built so far: the model, the catalog, `validate`, and the `engine` behind `melt runbook step`, `gate`, and `attest`:
//! sealed receipts and attestations, a run-time promotion check, eager rollback, and an event log.
//! `melt-cli` wires `validate`, `emit`, and `new-upgrade`. The commands that run steps are not wired yet.

pub mod catalog;
pub mod cmd;
pub mod depends;
pub mod engine;
pub mod exemplar;
pub mod model;
pub mod store;
pub mod validate;

pub use exemplar::{exemplar, to_yaml};
pub use model::{Env, Flow, Kind, Step};
pub use validate::{check, parse, validate, ParseError, Violation};
