//! Throwaway synthesis review of the runtime chain. It compares typed proposals and returns the
//! structural mismatches; it never launches, binds, admits or authorizes anything, and no Runtime,
//! LocalProvider or melt deploy path calls it.
//!
//! Phase 2 refactor: these checks used to sit in the Platform example, which made Platform depend on
//! FastEnv directly. `scripts/product-deps.toml` allows Platform only Melt and Wham, so the FastEnv-level
//! review lives here and Platform reaches it through Melt.
use fastenv::containment::DescendantIntent;
use fastenv::lifecycle::{ExecutionIdentity, PreparedIdentity};
use fastenv::log_pipeline::{PublicLogCursor, RawMonitorCursor, StreamIntent, TelemetryIntent};
use fastenv::network::{DatagramFlowIntent, NetworkIntent};
use fastenv::placement::{lifecycle_obligations, Obligation, PlacementIntent};
use fastenv::sender_binding::SenderObservation;
use fastenv::watchdog::DeadlineIntent;

use crate::compose_plan::ComposeReview;
use crate::credential_start::StartRecipe;
use crate::scheduler::{SchedulerIntent, TriggerIntent};

pub struct RuntimeInputs {
    pub start: StartRecipe,
    pub prepared: PreparedIdentity,
    pub sender: SenderObservation,
    pub raw_log: StreamIntent<RawMonitorCursor>,
    pub public_log: StreamIntent<PublicLogCursor>,
    pub native_telemetry: TelemetryIntent,
    pub network: NetworkIntent,
    pub datagram: Option<DatagramFlowIntent>,
    pub descendants: Vec<DescendantIntent>,
    pub deadline: Option<DeadlineIntent>,
    pub placement: PlacementIntent,
    pub scheduler: SchedulerIntent,
    pub event_sources: Vec<TriggerIntent>,
    pub compose: ComposeReview,
}
pub struct RuntimeReview {
    pub inputs: RuntimeInputs,
    pub obligations: Vec<Obligation>,
    pub mismatched_bindings: Vec<&'static str>,
}
impl RuntimeReview {
    pub fn execution(&self) -> &ExecutionIdentity { &self.inputs.prepared.execution }
}

// Plan: melt-runtime-fastenv-provider, melt-runtime-credential-orchestration, fastenv-credential-activation,
//       fastenv-socket-sender-binding
// Intent: expose the desired deployment -> prepared identity -> sender -> streams/network/supervision chain.
// Approach: compare typed proposals and report inconsistent references; CCSD binding and product checks
//           happen in the Platform example on top of this review.
// Status: review-only wiring; matching fields are not authority, signature or runtime evidence.
pub fn review(inputs: RuntimeInputs) -> RuntimeReview {
    let mut mismatched_bindings = Vec::new();
    let execution = &inputs.prepared.execution;
    if inputs.start.intent.desired.scope != execution.scope
        || inputs.start.intent.desired_generation != execution.generation {
        mismatched_bindings.push("desired/prepared scope and generation");
    }
    if inputs.sender.claimed != *execution {
        mismatched_bindings.push("sender/prepared full execution identity");
    }
    if inputs.sender.peer_now.pid != execution.process.pid
        || inputs.sender.peer_now.start_time != execution.process.start_time
        || inputs.sender.peer_now.cgroup != execution.process.cgroup {
        mismatched_bindings.push("frame sender/pinned process identity");
    }
    let raw_mismatch = inputs.raw_log.resume_from.as_ref().is_some_and(|c| c.incarnation != execution.incarnation);
    let public_mismatch = inputs.public_log.resume_from.as_ref().is_some_and(|c| c.incarnation != execution.incarnation);
    if raw_mismatch
        || public_mismatch
        || inputs.native_telemetry.incarnation != execution.incarnation
        || inputs.native_telemetry.scope != execution.scope {
        mismatched_bindings.push("runtime/monitor/public telemetry incarnation");
    }
    if inputs.network.incarnation != execution.incarnation
        || inputs.network.generation != execution.generation
        || inputs.datagram.as_ref().is_some_and(|d| d.network.incarnation != execution.incarnation) {
        mismatched_bindings.push("network/datagram target incarnation and generation");
    }
    if inputs.descendants.iter().any(|d| d.parent_incarnation != execution.incarnation) {
        mismatched_bindings.push("descendant parent incarnation");
    }
    if inputs.deadline.as_ref().is_some_and(|d| d.incarnation != execution.incarnation || d.process != execution.process) {
        mismatched_bindings.push("watchdog deadline pinned process");
    }
    if inputs.scheduler.reservation.scope != execution.scope
        || inputs.scheduler.reservation.generation != execution.generation {
        mismatched_bindings.push("scheduler/reservation execution scope");
    }
    for deployment in &inputs.compose.proposed {
        if deployment.desired.scope == execution.scope
            && deployment.source_artifact_provenance != inputs.start.intent.source_artifact_provenance {
            mismatched_bindings.push("Compose/runtime provenance for same service");
        }
    }
    RuntimeReview { inputs, obligations: lifecycle_obligations(), mismatched_bindings }
}
