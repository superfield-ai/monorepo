//! Native foundation service composition seam. Proposal only; no service is started.
use crate::backend::Capabilities;
use crate::conformance::foundation::FoundationContract;
use crate::conformance::Report;

// Plan: fastenv-seam-services
// Intent: one integrated credential-free native foundation service: authenticated client, authorized
//         images, lifecycle/journal, streams, controller reservations, declared network/health, fenced
//         volumes, telemetry and cleanup, publishing exactly the capabilities its conformance proved.
// Approach: compose the per-feature seams (`lifecycle::LifecycleServer`, `layer_cache::DescriptorSource`,
//           `log_pipeline::ScopedStreams`, `reservations::ControllerReservations`,
//           `network::RelayAuthority`, `watchdog::IndependentWatchdog`) behind one value. Capabilities are
//           derived from a validated foundation report; refused or uncovered cases publish nothing.
// Status: proposed scaffold; nothing implements `FoundationService`, and `Capabilities` publication is
//         unchanged everywhere. Full worker, agent, CI and recursive profiles stay with their own features.
#[derive(Debug)]
pub struct NativeFoundation<L, I, S, R, N, W> {
    pub lifecycle: L,
    pub images: I,
    pub streams: S,
    pub reservations: R,
    pub network: N,
    pub watchdog: W,
}
pub trait FoundationService {
    type Error;
    /// Publish only what `report` executed under `contract`; anything else is absent, never assumed.
    fn publish(
        &self,
        contract: &FoundationContract,
        report: &Report,
    ) -> Result<Capabilities, Self::Error>;
}
