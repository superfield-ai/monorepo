//! Isolated, non-serving synthesis interfaces (Hero Pass, docs/prototypes/hero-pass/coverage.md), and the forge.
//! The Platform executable (`main.rs`) owns its own modules. It uses two modules of this library:
//! `ci_receipt`, the receipt verifier, always, and `forge`, only when `PLATFORM_FORGE_CONFIG` turns the forge on. None of the other proposals registers a production route. The binary-only modules (`requests.rs`, `claims.rs`, `eula.rs`,
//! `reviewed_dataset.rs`) hold the implemented behavior these seams point at.
//! The binary's `dispatch.rs` and `executor.rs` (main's dispatcher) and `blueprint.rs` (the Blueprint audit executor)
//! are not declared here: the library never compiles or shadows them.
pub mod acceptance;
pub mod cancel_reconcile;
// The receipt verifier. The executable's `ci_runs.rs` and the forge's proof of green both use this one copy.
pub mod ci_receipt;
pub mod customer_work;
pub mod engine_evaluation;
pub mod executors;
// The forge (docs/prototypes/forge-prototype-plan.md). The executable reaches it through this crate and never declares it
// as a module, so there is one copy, and a proof type with a private constructor is one the executable cannot forge.
pub mod forge;
pub mod surface_text;
pub mod telemetry_catalog;
