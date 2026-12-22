//! Isolated, non-serving synthesis interfaces (Hero Pass, docs/prototypes/hero-pass/coverage.md).
//! The Platform executable (`main.rs`) owns its own modules and does not use this library; none of these
//! proposals registers a production route. The binary-only modules (`requests.rs`, `claims.rs`, `eula.rs`,
//! `reviewed_dataset.rs`) hold the implemented behavior these seams point at.
//! The binary's `dispatch.rs` and `executor.rs` (main's dispatcher) and `blueprint.rs` (the Blueprint audit executor)
//! are not declared here: the library never compiles or shadows them.
pub mod acceptance;
pub mod cancel_reconcile;
pub mod customer_work;
pub mod engine_evaluation;
pub mod executors;
// The forge candidate and its one-flow synthesis (Hero Pass, docs/prototypes/forge-hero-pass/README.md). Isolated
// like the rest of this library: the executable declares none of it.
pub mod forge;
pub mod telemetry_catalog;
