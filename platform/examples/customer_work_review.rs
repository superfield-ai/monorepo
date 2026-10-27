//! Disposable synthesis connection, compiled but never run by the Hero Pass.
//! This program cannot execute a customer workload, mutate authority or deploy.
//! Plan: see the per-feature breadcrumbs below and docs/prototypes/hero-pass/coverage.md.
use fastenv::containment::DescendantIntent;
use fastenv::lifecycle::{ExecutionIdentity, PreparedIdentity};
use fastenv::log_pipeline::{PublicLogCursor, RawMonitorCursor, StreamIntent, TelemetryIntent};
use fastenv::network::NetworkIntent;
use fastenv::placement::{lifecycle_obligations, Obligation, PlacementIntent};
use fastenv::sender_binding::SenderObservation;
use melt_cred::binding::BindingIntent;
use melt_cred::log_monitor::MonitorSource;
use melt_flow::graph::{ActionIntent, GraphIntent};
use melt_runtime::compose_plan::ComposeReview;
use melt_runtime::credential_start::{CredentialMode, StartRecipe};
use melt_runtime::scheduler::{SchedulerIntent, TriggerIntent};
use std::convert::Infallible;
use superfield_platform::blueprint_audit::{self, AuditIntent, EnginePromotionIntent};
use superfield_platform::customer_work::{self as product, CustomerWorkIntent};
use superfield_platform::data_rights::{DatasetIntent, RightsIntent};
use superfield_platform::owner_recovery::OwnerProofIntent;
use superfield_platform::telemetry_catalog::{SurfaceIntent, TelemetryQueryIntent};

/// Proposed connections are input-dependent and are not canned successful outcomes.
pub struct Inputs {
    pub work: CustomerWorkIntent,
    pub start: StartRecipe,
    pub prepared: PreparedIdentity,
    pub sender: SenderObservation,
    pub binding: Option<BindingIntent>,
    pub monitor: Option<MonitorSource>,
    pub raw_log: StreamIntent<RawMonitorCursor>,
    pub public_log: StreamIntent<PublicLogCursor>,
    pub native_telemetry: TelemetryIntent,
    pub network: NetworkIntent,
    pub descendants: Vec<DescendantIntent>,
    pub placement: PlacementIntent,
    pub scheduler: SchedulerIntent,
    pub event_sources: Vec<TriggerIntent>,
    pub compose: ComposeReview,
    pub graph: GraphIntent,
    pub owner_actions: Vec<OwnerProofIntent>,
    pub rights: RightsIntent,
    pub dataset: DatasetIntent,
    pub telemetry: TelemetryQueryIntent,
    pub surface: SurfaceIntent,
    pub audit: AuditIntent,
    pub engine: EnginePromotionIntent,
}
#[derive(Debug)]
pub struct Disconnected { pub owner_feature: &'static str, pub reason: &'static str }
/// A review retains the full typed inputs so no component disappears into a string catalog.
pub struct ConnectionDraft {
    pub request: uuid::Uuid,
    pub executor_operation: uuid::Uuid,
    pub source_manifest: [u8; 32],
    pub execution: ExecutionIdentity,
    pub cancellation_id: String,
}
pub struct Review {
    pub connections: ConnectionDraft,
    pub inputs: Inputs,
    pub runtime_obligations: Vec<Obligation>,
    pub product_obligations: Vec<blueprint_audit::Boundary>,
    pub disconnected: Vec<Disconnected>,
    pub mismatched_bindings: Vec<&'static str>,
}

// Plan: platform-service-request-dispatch, platform-task-request-executor,
//       melt-runtime-fastenv-provider, melt-runtime-credential-orchestration,
//       ccsd-bind-session-to-container, fastenv-credential-activation
// Intent: expose the exact source -> request -> provider -> prepared identity -> binding chain.
// Approach: compose typed proposals, report inconsistent references and retain all missing adapters.
// Status: review-only wiring; matching fields are not authority, signature or runtime evidence.
pub fn connect(inputs: Inputs) -> Review {
    let mut mismatched_bindings = Vec::new();
    if inputs.work.scope.request != inputs.work.operation.request {
        mismatched_bindings.push("request/outbox operation identity");
    }
    if inputs.start.intent.workload.scope != inputs.prepared.execution.scope
        || inputs.start.intent.workload.generation != inputs.prepared.execution.generation {
        mismatched_bindings.push("desired/prepared scope and generation");
    }
    if inputs.sender.execution != inputs.prepared.execution {
        mismatched_bindings.push("sender/prepared full execution identity");
    }
    if inputs.work.scope.tenant != inputs.rights.tenant
        || inputs.work.source.content_manifest != inputs.rights.source_manifest {
        mismatched_bindings.push("source/effective-rights lineage");
    }
    if inputs.start.credential_mode == CredentialMode::CcsdProxy {
        match (&inputs.binding, &inputs.monitor) {
            (Some(binding), Some(monitor)) => {
                if binding.activation_nonce != inputs.prepared.activation_nonce
                    || binding.incarnation != monitor.incarnation
                    || binding.incarnation != inputs.prepared.execution.incarnation.as_str()
                    || binding.generation.get() != inputs.prepared.execution.generation.get()
                    || binding.deployment != inputs.prepared.execution.scope.deployment_id.as_str()
                    || binding.service != inputs.prepared.execution.scope.service_id.as_str() {
                    mismatched_bindings.push("activation nonce/monitor incarnation");
                }
            }
            _ => mismatched_bindings.push("proxy mode requires direct binding and monitor proposals"),
        }
    }
    // Review-only cross-component lineage, never a verifier or an admission decision.
    let execution = &inputs.prepared.execution;
    let raw_mismatch = inputs.raw_log.resume_from.as_ref().is_some_and(|c| c.incarnation != execution.incarnation);
    let public_mismatch = inputs.public_log.resume_from.as_ref().is_some_and(|c| c.incarnation != execution.incarnation);
    if raw_mismatch
        || public_mismatch
        || inputs.native_telemetry.incarnation != execution.incarnation
        || inputs.native_telemetry.scope != execution.scope
        || inputs.telemetry.incarnation != execution.incarnation.as_str() {
        mismatched_bindings.push("runtime/monitor/public/product telemetry incarnation");
    }
    if let (Some(monitor), Some(cursor)) = (&inputs.monitor, &inputs.raw_log.resume_from) {
        if monitor.policy_epoch != cursor.policy_epoch
            || monitor.incarnation != cursor.incarnation.as_str() {
            mismatched_bindings.push("monitor/raw log source identity and epoch");
        }
        if cursor.position.segment != monitor.segment || cursor.position.offset != monitor.offset {
            mismatched_bindings.push("monitor/raw cursor position");
        }
    }
    if inputs.network.incarnation != execution.incarnation
        || inputs.network.generation != execution.generation {
        mismatched_bindings.push("network endpoint target incarnation/generation");
    }
    if inputs.descendants.iter().any(|d| d.parent_incarnation != execution.incarnation) {
        mismatched_bindings.push("descendant parent incarnation");
    }
    if inputs.scheduler.reservation.scope != execution.scope
        || inputs.scheduler.reservation.generation != execution.generation {
        mismatched_bindings.push("scheduler/reservation execution scope");
    }
    if inputs.telemetry.scope.tenant != inputs.work.scope.tenant
        || inputs.telemetry.scope.project != inputs.work.scope.project
        || inputs.surface.catalog.tenant != inputs.work.scope.tenant
        || inputs.surface.catalog.audience != inputs.work.admission.caller
        || inputs.surface.catalog.policy_digest != inputs.work.admission.policy_digest {
        mismatched_bindings.push("telemetry/catalog tenant, audience and policy");
    }
    if inputs.owner_actions.iter().any(|a| a.tenant != inputs.work.scope.tenant) {
        mismatched_bindings.push("owner recovery/enrollment tenant");
    }
    if inputs.dataset.rights.tenant != inputs.rights.tenant
        || inputs.dataset.rights.source_manifest != inputs.rights.source_manifest
        || inputs.audit.rights.tenant != inputs.work.scope.tenant
        || inputs.audit.work.source.content_manifest != inputs.audit.rights.source_manifest {
        mismatched_bindings.push("audit/dataset rights lineage");
    }
    let expected_service = match &inputs.work.executor {
        product::ExecutorIntent::Task { .. } => product::ServiceKind::Task,
        product::ExecutorIntent::Ci { .. } => product::ServiceKind::Ci,
        product::ExecutorIntent::Deployment { build_provenance, .. } => {
            if *build_provenance != inputs.start.intent.source_artifact_provenance {
                mismatched_bindings.push("deployment/runtime source artifact provenance");
            }
            product::ServiceKind::Deployment
        }
        product::ExecutorIntent::Audit { .. } => product::ServiceKind::Audit,
    };
    if inputs.work.admission.service != expected_service {
        mismatched_bindings.push("billable service/executor kind");
    }
    for node in &inputs.graph.nodes {
        if node.needs.iter().any(|id| !inputs.graph.nodes.iter().any(|n| &n.id == id)) {
            mismatched_bindings.push("graph edge references missing node");
        }
        if let ActionIntent::Workload { deployment, .. } = &node.action {
            if deployment != execution.scope.deployment_id.as_str() {
                mismatched_bindings.push("graph workload/deployment scope");
            }
        }
    }
    for deployment in &inputs.compose.proposed {
        if deployment.workload.scope == execution.scope
            && deployment.source_artifact_provenance != inputs.start.intent.source_artifact_provenance {
            mismatched_bindings.push("Compose/runtime provenance for same service");
        }
    }
    let connections = ConnectionDraft {
        request: inputs.work.scope.request,
        executor_operation: inputs.work.operation.executor_operation,
        source_manifest: inputs.work.source.content_manifest,
        execution: execution.clone(),
        cancellation_id: inputs.graph.cancellation_id.clone(),
    };
    Review {
        inputs,
        connections,
        runtime_obligations: lifecycle_obligations(),
        product_obligations: blueprint_audit::customer_obligations(),
        mismatched_bindings,
        disconnected: vec![
            Disconnected { owner_feature: "melt-scheduler-event-sources", reason: "trigger source authentication, durable cursors and deduplication have no runnable adapter" },
            Disconnected { owner_feature: "platform-expert-model", reason: "engine/dataset evaluation and threshold evidence cannot be derived from proposal digests" },
            Disconnected { owner_feature: "platform-surface-publication", reason: "catalog consistency is not current server authorization or executed accessibility/journey evidence" },
            Disconnected { owner_feature: "platform-owner-agent-enrollment", reason: "tenant match does not establish possession, freshness or single-use consumption of owner proof" },
            Disconnected { owner_feature: "melt-agent-flow-runtime", reason: "graph references are related, but effect ids, cycles, approvals and cancellation are not executed or verified" },
            Disconnected { owner_feature: "platform-ci-request-executor", reason: "installed protected flowd transport/receipt verification remains external; ctl implementation is never linked into this application" },
            Disconnected { owner_feature: "blueprint-tooling-to-bun-typescript", reason: "TypeScript parity port is an external process boundary; no interpreter or legacy CLI is invoked" },
            Disconnected { owner_feature: "fastenv-seam-services", reason: "review inputs do not create a running authenticated native service or passed profile" },
            Disconnected { owner_feature: "ccsd-bind-session-to-container", reason: "no enrolled watcher observation, issued activation receipt or durable receipt consumption" },
            Disconnected { owner_feature: "ccsd-container-log-adapter", reason: "raw/public cursor types do not implement protected capture, scanning or local denial" },
            Disconnected { owner_feature: "platform-blueprint-engine-baseline", reason: "no trained/served/evaluated engine or preserved client behavior evidence" },
        ],
    }
}

#[derive(Debug)]
pub struct NotExecutable;
impl Review {
    /// Even a structurally matching review can never become runtime authorization.
    pub fn execute(self) -> Result<Infallible, NotExecutable> { Err(NotExecutable) }
}
fn main() {
    eprintln!("unsupported: Hero Pass is a compile-only synthesis candidate, not an executable service");
    std::process::exit(2);
}
