//! The pure flow model shared by `forge-core` and `forge-flow`.
//!
//! * [`types`]: steps, outcomes, conclusions and the persisted execution record.
//! * [`expr`]: the typed `${{ }}` AST and strict evaluator.
//! * [`versioned`]: that grammar applied to a versioned flow's steps.
//! * [`conditions`]: the one branch/`if:` condition evaluator.
//! * [`transitions`]: the pure step-to-step transition functions.
//!
//! No process, vendor or persistence dependency may enter this crate. See
//! `tests/boundary.rs`, which proves it from `cargo tree`.

pub mod conditions;
pub mod expr;
pub mod transitions;
pub mod types;
pub mod versioned;
