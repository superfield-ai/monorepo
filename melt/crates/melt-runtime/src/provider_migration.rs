//! Review-only runtime composition; never registered with Runtime or melt deploy.
//! Existing LocalProvider and all defaults remain untouched.
pub use fastenv::lifecycle as native;
pub use fastenv::lifecycle;
use std::num::NonZeroU64;

// Plan: melt-runtime-fastenv-provider, melt-runtime-native-default,
//       melt-runtime-delete-launcher, melt-runtime-testhelpers-native
// Intent: make provider migration a deliberate, evidence-bearing consumer transition.
// Approach: pin desired provider/profile and observed incarnation; preserve legacy callers
// until each real image/user/network/helper has its own acceptance evidence.
// Status: proposal; no provider selection, default switch or launcher removal occurs.
#[derive(Debug, Clone)]
pub enum ProviderIntent { ExistingLocal, Native { profile: String }, Docker { profile: String } }
#[derive(Debug, Clone)]
pub enum Observed<T> { Known(T), Pending, Unknown { operation: String }, Unavailable }
#[derive(Debug, Clone)]
pub struct DeploymentIntent {
    pub workload: native::WorkloadIntent,
    pub provider: ProviderIntent,
    pub previous_incarnation: Observed<String>,
    pub source_artifact_provenance: [u8; 32],
    pub retained_volume_fence: Option<NonZeroU64>,
}
