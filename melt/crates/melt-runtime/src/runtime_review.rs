//! Throwaway synthesis review of the runtime chain. It compares typed proposals and returns the
//! structural mismatches; it never launches, binds, admits or authorizes anything, and no Runtime,
//! LocalProvider or melt deploy path calls it.
//!
//! Phase 2 refactor: these checks used to sit in the Platform example, which made Platform depend on
//! FastEnv directly. `scripts/product-deps.toml` allows Platform only Melt and Wham, so the FastEnv-level
//! review lives here and Platform reaches it through Melt.
use fastenv::conformance::acceptance::{
    AcceptanceRefusal, RecordedRun, I5_DEFEAT_RUN, NATIVE_CONTAINMENT_PROTOTYPE,
};
use fastenv::containment::DescendantIntent;
use fastenv::lifecycle::{ExecutionIdentity, PreparedIdentity};
use fastenv::log_pipeline::{PublicLogCursor, RawMonitorCursor, StreamIntent, TelemetryIntent};
use fastenv::network::{DatagramFlowIntent, NetworkIntent};
use fastenv::placement::{
    lifecycle_obligations, native_nesting_standing, org_vm_design_record, require_org_vm_design,
    DecisionUnrecorded, NestingRelation, NestingStanding, Obligation, OrgVmDesignQuestion,
    PlacementIntent, SiblingPlacementDecision,
};
use fastenv::sender_binding::SenderObservation;
use fastenv::watchdog::DeadlineIntent;

use crate::compose_plan::ComposeReview;
use crate::credential_start::StartRecipe;
use crate::launcher_retirement::{removal_blockers, RemovalBlocker};
use crate::provider_migration::ConsumerCutoverEvidence;
use crate::scheduler::{SchedulerIntent, TriggerIntent, RECOVERY_ACCEPTANCE};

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
    /// How each proposed child relates to its parent; a sibling is never native nesting.
    pub nesting: Vec<NestingRelation>,
    /// Recorded acceptance or defeat runs, unverified copies. None is required to build a review.
    pub recorded_runs: Vec<RecordedRun>,
    pub consumer_cutover: Vec<ConsumerCutoverEvidence>,
}
pub struct RuntimeReview {
    pub inputs: RuntimeInputs,
    pub obligations: Vec<Obligation>,
    pub mismatched_bindings: Vec<&'static str>,
    /// Per runtime acceptance contract, every reason it is not accepted. Never empty while proposals.
    pub acceptance: Vec<(&'static str, Vec<AcceptanceRefusal>)>,
    pub nesting: Vec<NestingStanding>,
    pub sibling_decision: Result<(), DecisionUnrecorded>,
    /// Open org VM design questions when the placement is an org VM.
    pub org_vm_design_open: Vec<OrgVmDesignQuestion>,
    pub launcher_removal_blockers: Vec<RemovalBlocker>,
}
impl RuntimeReview {
    pub fn execution(&self) -> &ExecutionIdentity {
        &self.inputs.prepared.execution
    }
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
        || inputs.start.intent.desired_generation != execution.generation
    {
        mismatched_bindings.push("desired/prepared scope and generation");
    }
    if inputs.sender.claimed != *execution {
        mismatched_bindings.push("sender/prepared full execution identity");
    }
    if inputs.sender.peer_now.pid != execution.process.pid
        || inputs.sender.peer_now.start_time != execution.process.start_time
        || inputs.sender.peer_now.cgroup != execution.process.cgroup
    {
        mismatched_bindings.push("frame sender/pinned process identity");
    }
    let raw_mismatch = inputs
        .raw_log
        .resume_from
        .as_ref()
        .is_some_and(|c| c.incarnation != execution.incarnation);
    let public_mismatch = inputs
        .public_log
        .resume_from
        .as_ref()
        .is_some_and(|c| c.incarnation != execution.incarnation);
    if raw_mismatch
        || public_mismatch
        || inputs.native_telemetry.incarnation != execution.incarnation
        || inputs.native_telemetry.scope != execution.scope
    {
        mismatched_bindings.push("runtime/monitor/public telemetry incarnation");
    }
    if inputs.network.incarnation != execution.incarnation
        || inputs.network.generation != execution.generation
        || inputs
            .datagram
            .as_ref()
            .is_some_and(|d| d.network.incarnation != execution.incarnation)
    {
        mismatched_bindings.push("network/datagram target incarnation and generation");
    }
    if inputs
        .descendants
        .iter()
        .any(|d| d.parent_incarnation != execution.incarnation)
    {
        mismatched_bindings.push("descendant parent incarnation");
    }
    if inputs
        .deadline
        .as_ref()
        .is_some_and(|d| d.incarnation != execution.incarnation || d.process != execution.process)
    {
        mismatched_bindings.push("watchdog deadline pinned process");
    }
    if inputs.scheduler.reservation.scope != execution.scope
        || inputs.scheduler.reservation.generation != execution.generation
    {
        mismatched_bindings.push("scheduler/reservation execution scope");
    }
    for deployment in &inputs.compose.proposed {
        if deployment.desired.scope == execution.scope
            && deployment.source_artifact_provenance
                != inputs.start.intent.source_artifact_provenance
        {
            mismatched_bindings.push("Compose/runtime provenance for same service");
        }
    }
    // Plan: runtime-sibling-placement-decision, fastenv-native-containment-prototype
    // Status: review-only. A sibling labelled with this execution as parent is the decision's defeat
    //         case; it is reported, never counted as nesting.
    for relation in &inputs.nesting {
        if let NestingRelation::Sibling {
            parent_label: Some(label),
        } = relation
        {
            if label == execution.incarnation.as_str() {
                mismatched_bindings
                    .push("sibling labelled with this parent offered as native nesting");
            }
        }
    }
    let nesting = inputs.nesting.iter().map(native_nesting_standing).collect();
    // Plan: fastenv-defeat-run-i5, fastenv-native-containment-prototype, melt-scheduler-recovery-acceptance
    // Status: review-only. Each contract is a proposal, so every entry carries refusals; nothing passes.
    let acceptance = [
        I5_DEFEAT_RUN,
        NATIVE_CONTAINMENT_PROTOTYPE,
        RECOVERY_ACCEPTANCE,
    ]
    .iter()
    .map(|contract| (contract.feature, contract.review(&inputs.recorded_runs)))
    .collect();
    // Plan: fastenv-ext-vm-design
    // Status: review-only; the design is recorded in `ext-vm-design.md`, and an org VM placement lists the
    //         questions that stay open owner decisions (the VMM and KVM access).
    let org_vm_design_open = match &inputs.placement {
        PlacementIntent::OrgVm { .. } => require_org_vm_design(&org_vm_design_record())
            .err()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    // Plan: melt-runtime-delete-launcher
    // Status: review-only; removal always has at least one blocker here.
    let launcher_removal_blockers = removal_blockers(&inputs.consumer_cutover);
    RuntimeReview {
        inputs,
        obligations: lifecycle_obligations(),
        mismatched_bindings,
        acceptance,
        nesting,
        sibling_decision: SiblingPlacementDecision::Unrecorded.require_recorded(),
        org_vm_design_open,
        launcher_removal_blockers,
    }
}
