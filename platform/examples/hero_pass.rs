//! Disposable synthesis connection, compiled but never run by the Hero Pass.
//! This program cannot execute a customer workload, mutate authority or deploy.
use melt_cred::hero_pass::{BindingIntent, MonitorSource};
use melt_flow::hero_pass::GraphIntent;
use melt_runtime::hero_pass::{self as runtime, native, ComposeReview, SchedulerIntent, StartRecipe, TriggerIntent};
use superfield_platform::hero_pass as product;
use std::convert::Infallible;

/// Proposed connections are input-dependent and are not canned successful outcomes.
pub struct Inputs {
    pub work: product::CustomerWorkIntent,
    pub start: StartRecipe,
    pub prepared: native::PreparedIdentity,
    pub sender: native::SenderObservation,
    pub binding: Option<BindingIntent>,
    pub monitor: Option<MonitorSource>,
    pub raw_log: native::StreamIntent<native::RawMonitorCursor>,
    pub public_log: native::StreamIntent<native::PublicLogCursor>,
    pub native_telemetry: native::TelemetryIntent,
    pub endpoints: Vec<native::EndpointIntent>,
    pub descendants: Vec<native::DescendantIntent>,
    pub placement: native::PlacementIntent,
    pub scheduler: SchedulerIntent,
    pub event_sources: Vec<TriggerIntent>,
    pub compose: ComposeReview,
    pub graph: GraphIntent,
    pub owner_actions: Vec<product::OwnerProofIntent>,
    pub rights: product::RightsIntent,
    pub dataset: product::DatasetIntent,
    pub telemetry: product::TelemetryQueryIntent,
    pub surface: product::SurfaceIntent,
    pub audit: product::AuditIntent,
    pub engine: product::EnginePromotionIntent,
}
#[derive(Debug)]
pub struct Disconnected { pub owner_feature: &'static str, pub reason: &'static str }
/// A review retains the full typed inputs so no component disappears into a string catalog.
pub struct Review {
    pub inputs: Inputs,
    pub runtime_obligations: Vec<native::Obligation>,
    pub product_obligations: Vec<product::Boundary>,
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
    if inputs.sender.execution.incarnation != inputs.prepared.execution.incarnation {
        mismatched_bindings.push("sender/prepared incarnation");
    }
    if inputs.work.scope.tenant != inputs.rights.tenant
        || inputs.work.source.content_manifest != inputs.rights.source_manifest {
        mismatched_bindings.push("source/effective-rights lineage");
    }
    if inputs.start.credential_mode == runtime::CredentialMode::CcsdProxy {
        match (&inputs.binding, &inputs.monitor) {
            (Some(binding), Some(monitor)) => {
                if binding.activation_nonce != inputs.prepared.activation_nonce
                    || binding.incarnation != monitor.incarnation {
                    mismatched_bindings.push("activation nonce/monitor incarnation");
                }
            }
            _ => mismatched_bindings.push("proxy mode requires direct binding and monitor proposals"),
        }
    }
    Review {
        inputs,
        runtime_obligations: native::lifecycle_obligations(),
        product_obligations: product::customer_obligations(),
        mismatched_bindings,
        disconnected: vec![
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
