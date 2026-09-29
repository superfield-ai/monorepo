//! Runbooks: safe upgrades through ci, then stage, then prod. Design: docs/design/runbooks.md.
//!
//! A runbook is a valid workctl flow using a small subset of its fields. This crate parses one, checks that it
//! keeps the fixed step catalog and the ci, stage, prod promotion chain, and builds the exemplar.
//! Built so far: the model, the catalog, and `validate`. Not built yet: the `melt runbook step` and `gate` commands
//! (receipts, attestations, run-time promotion check) and the event log.

pub mod catalog;
pub mod exemplar;
pub mod model;
pub mod validate;

pub use exemplar::{exemplar, to_yaml};
pub use model::{Env, Flow, Kind, Step};
pub use validate::{check, parse, validate, ParseError, Violation};
