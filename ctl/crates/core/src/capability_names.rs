//! The fixed vocabulary of container-capability names a step's `capabilities:` list may use.
//!
//! The vocabulary and its checks live in `forge-flow-model`, so the neutral flow crates need no
//! `forge-core`. This re-export keeps `forge_core::capability_names::...` resolving. The module doc
//! in `forge_flow_model::capability_names` says why the vocabulary check is separate from flowd.

pub use forge_flow_model::capability_names::*;
