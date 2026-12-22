//! The product worker host: Melt runs a product's versioned flow as one queue task on the shared flow driver.
//!
//! The engine is the shared `forge-flow-model` (events, `reduce`, the event log) and `forge-flow` (the driver and its
//! three ports). This crate holds no transition logic. It supplies the ports a product worker needs
//! (`docs/design/flow.md`):
//!
//! * [`prompt_port::InferencePromptPort`]: a prompt step is a model call, or a batch (one item or many, keyed by
//!   custom id) that parks the task, through `melt-inference`. A reissued batch step adopts the recorded batch and submits nothing.
//! * [`log_store::AppOpLogStore`]: the event log in the product's Postgres, through the queue API's app ops. The
//!   worker holds no database credentials. `log_ops` (feature `api-server`) is the API server half.
//! * [`reply_protection::ReplyProtection`]: how the API server half keeps step replies out of the clear at rest,
//!   encrypted with melt-data's key service or kept in a product-side vault.
//! * No run port by default. A flow with a `run` step is refused by step id before any step starts, unless the caller
//!   supplies a job host ([`run_port`]).
//!
//! [`host::FlowHandler`] ties them together as a `melt_worker::Handler`.
//!
//! The graph runner this crate once held (`GraphIntent`, `HumanApproval`, the file journal, and the flowd wire
//! adapters) is gone. It was a second graph engine (design finding F9). Each removed item fails to compile:
//!
//! ```compile_fail
//! use melt_flow::graph::GraphIntent;
//! ```
//!
//! ```compile_fail
//! use melt_flow::graph::ActionIntent::HumanApproval;
//! ```
//!
//! ```compile_fail
//! use melt_flow::journal::FileJournal;
//! ```
//!
//! ```compile_fail
//! use melt_flow::runner::run_graph;
//! ```
//!
//! The dependency half (no database crate, no tonic, both shared flow crates, no ctl crate) is
//! `tests/boundary.rs`.

// Plan: melt-flow-product-worker-host
// Intent: melt-flow is the product worker host on the shared flow driver, not a second graph engine.
// Status: built. See melt/docs/architecture.md, "melt-flow".
pub mod host;
#[cfg(feature = "api-server")]
pub mod log_ops;
pub mod log_store;
pub mod prompt_port;
pub mod reply_protection;
// Hero Pass code of the forge plan (docs/prototypes/forge-hero-pass/README.md). Installed only for a supplied job host.
pub mod run_port;
