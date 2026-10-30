//! Review-only runtime composition; never registered with Runtime or melt deploy.
//! Existing `provider::LocalProvider`, `Runtime` and every default remain untouched.
use std::num::NonZeroU64;

use fastenv::backend::{Capabilities, Envelope, Generation, ImageRef, IncarnationId};
use fastenv::network::EndpointIntent;

// Plan: melt-runtime-fastenv-provider, melt-runtime-native-default, melt-runtime-delete-launcher,
//       melt-runtime-testhelpers-native
// Intent: make provider migration a deliberate, evidence-bearing consumer transition.
// Approach: name the provider explicitly; `ExistingLocal` is today's `Runtime` path and `LocalProvider`
//           shim, kept until melt-runtime-delete-launcher removes it after the final cutover (that chore's
//           inventory and blocker check are `launcher_retirement`).
// Status: shared vocabulary; no provider selection, default switch or launcher removal occurs.
#[derive(Debug, Clone)]
pub enum ProviderIntent {
    ExistingLocal,
    Native { profile: String },
    Docker { profile: String },
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observed<T> {
    Known(T),
    Pending,
    Unknown { operation: String },
    Unavailable,
}

// Plan: melt-runtime-fastenv-provider
// Intent: explicit native provider/profile selection, full-spec preflight before side effects, and
//         persistent desired-state versus observed-incarnation reconciliation with volume-safe rollback.
// Approach: the desired state is a `fastenv::backend::Envelope` (create/replace) at a pinned generation;
//           preflight is `Capabilities::admit` on the whole spec; stop and replace name the exact
//           incarnation, never a service name.
// Status: proposed scaffold; nothing implements `DeploymentReconciler` and no provider is registered.
#[derive(Debug, Clone)]
pub struct DeploymentIntent {
    pub desired: Envelope,
    pub desired_generation: Generation,
    pub provider: ProviderIntent,
    pub previous_incarnation: Observed<IncarnationId>,
    pub source_artifact_provenance: [u8; 32],
    pub retained_volume_fence: Option<NonZeroU64>,
}
pub trait DeploymentReconciler {
    type Preflighted;
    type Error;
    fn preflight(
        &self,
        intent: &DeploymentIntent,
        capabilities: &Capabilities,
    ) -> Result<Self::Preflighted, Self::Error>;
    fn reconcile(
        &self,
        preflighted: &Self::Preflighted,
    ) -> Result<Observed<IncarnationId>, Self::Error>;
}

// Plan: melt-runtime-native-default
// Intent: change the default to native only after every existing consumer's real profile passes.
// Approach: one row per consumer; a missing, weaker-tier or stale-base row keeps the old default.
// Status: record shape only; nothing reads it and the default is unchanged.
#[derive(Debug, Clone)]
pub struct ConsumerCutoverEvidence {
    pub consumer: String,
    pub profile: String,
    pub head: String,
    pub evidence_digest: Observed<[u8; 32]>,
}

// Plan: melt-runtime-testhelpers-native
// Intent: digest-pinned images and startup configurations for testpg/testmail/testrt on native without
//         changing image users, weakening isolation or skipping database/mail behavior.
// Approach: a per-helper profile; an unsupported profile refuses by field and the old helper stays.
// Status: record shape only; `testpg.rs`, `testmail.rs` and `testrt.rs` are unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestHelper {
    Postgres,
    Mail,
    Runtime,
}
#[derive(Debug, Clone)]
pub struct HelperImageProfile {
    pub helper: TestHelper,
    pub image: ImageRef,
    pub startup_uid: Observed<u32>,
    pub endpoints: Vec<EndpointIntent>,
}
