//! A local authorized registry for tests that run a real `fastenv serve` (Platform's task executor tests).
//!
//! Platform reaches FastEnv only through Melt (`scripts/product-deps.toml`), so this re-exports FastEnv's
//! stand-in instead of Platform linking it. The stand-in serves one layer built from files already on the
//! host over the authorized descriptor transport. It is a test stand-in, not ctl's registry.

pub use fastenv::conformance::registry_stand_in::{
    job_root_layer, job_root_layer_with, RegistryStandIn,
};
