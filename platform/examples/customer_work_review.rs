//! Disposable synthesis connection, compiled but never run by the Hero Pass.
//! This program cannot execute a customer workload, mutate authority or deploy.
//! Plan: see the per-feature breadcrumbs below and docs/prototypes/hero-pass/coverage.md.
//!
//! Platform may depend only on Melt and Wham (`scripts/product-deps.toml`), so the FastEnv-level checks
//! run in `melt_runtime::runtime_review` and this example consumes that review through Melt.
use melt_cred::binding::BindingIntent;
use melt_cred::log_monitor::MonitorSource;
use melt_flow::graph::{ActionIntent, GraphIntent};
use melt_runtime::credential_start::CredentialMode;
use melt_runtime::runtime_review::RuntimeReview;
use std::convert::Infallible;
use superfield_platform::acceptance::{AcceptanceRefusal, RecordedRun, PRODUCT_ACCEPTANCE};
use superfield_platform::customer_work::CustomerWorkIntent;
use superfield_platform::data_rights::ReviewedDatasetIntent;
use superfield_platform::defeat_hooks::{shipped_build_violations, DefeatHook};
use superfield_platform::engine_evaluation::EnginePromotionIntent;
use superfield_platform::executors::ExecutorIntent;
use superfield_platform::owner_recovery::{AgentEnrollmentIntent, KeyLossRecoveryIntent};
use superfield_platform::telemetry_catalog::{SurfaceIntent, TelemetryQueryIntent};

/// Proposed connections are input-dependent and are not canned successful outcomes.
pub struct Inputs {
    pub work: CustomerWorkIntent,
    pub runtime: RuntimeReview,
    pub binding: Option<BindingIntent>,
    pub monitor: Option<MonitorSource>,
    pub graph: GraphIntent,
    pub enrollment: Option<AgentEnrollmentIntent>,
    pub key_loss: Option<KeyLossRecoveryIntent>,
    pub dataset: ReviewedDatasetIntent,
    pub telemetry: TelemetryQueryIntent,
    pub surface: SurfaceIntent,
    pub engine: EnginePromotionIntent,
    /// Recorded product acceptance runs, unverified copies. None is needed to build a review.
    pub acceptance_runs: Vec<RecordedRun>,
}
#[derive(Debug)]
pub struct Disconnected { pub owner_feature: &'static str, pub reason: &'static str }
/// A review retains the full typed inputs so no component disappears into a string catalog.
pub struct ConnectionDraft {
    pub request: uuid::Uuid,
    pub executor_operation: uuid::Uuid,
    pub manifest_digest: String,
    pub incarnation: String,
    pub cancellation_id: String,
}
pub struct Review {
    pub connections: ConnectionDraft,
    pub inputs: Inputs,
    pub disconnected: Vec<Disconnected>,
    pub mismatched_bindings: Vec<&'static str>,
    /// Per product acceptance contract, every reason it is not accepted. Never empty while proposals.
    pub product_acceptance: Vec<(&'static str, Vec<AcceptanceRefusal>)>,
    /// Request hooks that break the shipped-build rule today (all of them).
    pub defeat_hooks_live: Vec<&'static DefeatHook>,
}

// Plan: platform-service-request-dispatch, platform-task-request-executor,
//       melt-runtime-credential-orchestration, ccsd-bind-session-to-container
// Intent: expose the admitted request -> dispatch operation -> runtime review -> credential binding chain.
// Approach: compose typed proposals, report inconsistent references and retain all missing adapters. The
//           admitted request and retained source are copies of rows main's `requests.rs` already writes.
// Status: review-only wiring; matching fields are not authority, signature or runtime evidence.
pub fn connect(inputs: Inputs) -> Review {
    let mut mismatched_bindings: Vec<&'static str> = inputs.runtime.mismatched_bindings.clone();
    let admitted = &inputs.work.admitted;
    if admitted.scope.request != inputs.work.operation.request {
        mismatched_bindings.push("request/outbox operation identity");
    }
    if admitted.kind != inputs.work.executor.request_kind() {
        mismatched_bindings.push("persisted request kind/executor kind");
    }
    let runtime = &inputs.runtime.inputs;
    let execution = inputs.runtime.execution();
    let incarnation = execution.incarnation.as_str();
    if runtime.start.credential_mode == CredentialMode::CcsdProxy {
        match (&inputs.binding, &inputs.monitor) {
            (Some(binding), Some(monitor)) => {
                if binding.activation_nonce != runtime.prepared.activation_nonce
                    || binding.incarnation != monitor.incarnation
                    || binding.incarnation != incarnation
                    || binding.generation.get() != execution.generation.get()
                    || binding.deployment != execution.scope.deployment_id.as_str()
                    || binding.service != execution.scope.service_id.as_str() {
                    mismatched_bindings.push("activation nonce/monitor incarnation");
                }
            }
            _ => mismatched_bindings.push("proxy mode requires direct binding and monitor proposals"),
        }
    }
    if let (Some(monitor), Some(cursor)) = (&inputs.monitor, &runtime.raw_log.resume_from) {
        if monitor.policy_epoch != cursor.policy_epoch || monitor.incarnation != cursor.incarnation.as_str() {
            mismatched_bindings.push("monitor/raw log source identity and epoch");
        }
        if cursor.position.segment != monitor.segment || cursor.position.offset != monitor.offset {
            mismatched_bindings.push("monitor/raw cursor position");
        }
    }
    let tenant = admitted.scope.tenant;
    if inputs.telemetry.incarnation != incarnation {
        mismatched_bindings.push("product telemetry/runtime incarnation");
    }
    if inputs.telemetry.scope.tenant != tenant
        || inputs.telemetry.scope.project != admitted.scope.project
        || inputs.surface.catalog.tenant != tenant {
        mismatched_bindings.push("telemetry/catalog tenant and project");
    }
    if inputs.enrollment.as_ref().is_some_and(|e| e.tenant != tenant)
        || inputs.key_loss.as_ref().is_some_and(|k| k.tenant != tenant) {
        mismatched_bindings.push("owner enrollment/recovery tenant");
    }
    for item in &inputs.dataset.items {
        if item.request_id == admitted.scope.request
            && (item.source_manifest_digest != admitted.manifest_digest || item.rights.tenant != tenant) {
            mismatched_bindings.push("dataset item source and rights lineage");
        }
    }
    match &inputs.work.executor {
        ExecutorIntent::Deployment(deploy) => {
            if deploy.build_provenance != runtime.start.intent.source_artifact_provenance {
                mismatched_bindings.push("deployment/runtime source artifact provenance");
            }
        }
        ExecutorIntent::Audit(audit) => {
            if audit.rights.tenant != tenant {
                mismatched_bindings.push("audit rights provenance tenant");
            }
        }
        ExecutorIntent::Task(_) | ExecutorIntent::Ci(_) => {}
    }
    if inputs.engine.rollback_engine != inputs.engine.current_engine {
        mismatched_bindings.push("engine promotion rollback target");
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
    let connections = ConnectionDraft {
        request: admitted.scope.request,
        executor_operation: inputs.work.operation.executor_operation,
        manifest_digest: admitted.manifest_digest.clone(),
        incarnation: incarnation.to_string(),
        cancellation_id: inputs.graph.cancellation_id.clone(),
    };
    // Plan: platform-hosting-ui-product-acceptance, platform-org-vm-acceptance,
    //       platform-runtime-vision-acceptance, platform-tasks-ci-acceptance, platform-defeat-hooks-test-only
    // Status: review-only. Every contract is a proposal and refuses; every defeat hook is reported live.
    let product_acceptance = PRODUCT_ACCEPTANCE
        .iter()
        .map(|contract| (contract.feature, contract.review(&inputs.acceptance_runs)))
        .collect();
    let defeat_hooks_live = shipped_build_violations();
    Review {
        inputs,
        connections,
        mismatched_bindings,
        product_acceptance,
        defeat_hooks_live,
        disconnected: vec![
            Disconnected { owner_feature: "platform-service-request-dispatch", reason: "the library cannot read `service_requests`; requests.rs is binary-only, so the admitted row is a hand-copied reference" },
            Disconnected { owner_feature: "platform-request-cancel-reconcile", reason: "main's cancel_op still marks running rows canceled at once; no reconciler exists" },
            Disconnected { owner_feature: "melt-scheduler-event-sources", reason: "trigger source authentication, durable cursors and deduplication have no runnable adapter" },
            Disconnected { owner_feature: "platform-expert-model", reason: "engine/dataset evaluation and threshold evidence cannot be derived from proposal records" },
            Disconnected { owner_feature: "platform-surface-publication", reason: "catalog consistency is not current server authorization or executed accessibility/journey evidence" },
            Disconnected { owner_feature: "platform-owner-agent-enrollment", reason: "tenant match does not establish possession, freshness or single-use consumption of owner proof" },
            Disconnected { owner_feature: "platform-key-loss-recovery", reason: "no recovery-key action bound to a replacement key exists in claims.rs" },
            Disconnected { owner_feature: "melt-agent-flow-runtime", reason: "graph references are related, but effect ids, cycles, approvals and cancellation are not executed or verified" },
            Disconnected { owner_feature: "platform-ci-request-executor", reason: "installed protected flowd transport/receipt verification remains external; ctl implementation is never linked into this application" },
            Disconnected { owner_feature: "blueprint-tooling-to-bun-typescript", reason: "TypeScript parity port is an external process boundary; no interpreter or legacy CLI is invoked" },
            Disconnected { owner_feature: "fastenv-seam-services", reason: "review inputs do not create a running authenticated native service or passed profile" },
            Disconnected { owner_feature: "fastenv-registry-live-source", reason: "LiveRegistrySource refuses every request with authority-unavailable" },
            Disconnected { owner_feature: "ccsd-bind-session-to-container", reason: "no enrolled watcher observation, issued activation receipt or durable receipt consumption" },
            Disconnected { owner_feature: "ccsd-container-log-adapter", reason: "raw/public cursor types do not implement protected capture, scanning or local denial" },
            Disconnected { owner_feature: "platform-blueprint-engine-baseline", reason: "no trained/served/evaluated engine or preserved client behavior evidence" },
            Disconnected { owner_feature: "ctl-ci-fastenv-backend", reason: "ctl CI proposals connect only through forge_ci::selection::CiReviewPlan; Platform never links ctl" },
            Disconnected { owner_feature: "platform-defeat-hooks-test-only", reason: "ten x-defeat-* hooks are listed but stay live and ungated in requests.rs, projects.rs and eula.rs; one is not located" },
            Disconnected { owner_feature: "platform-hosting-ui-product-acceptance", reason: "contract only; no deployed Stage 5 journey, browser or collector run exists" },
            Disconnected { owner_feature: "platform-org-vm-acceptance", reason: "contract only; no org VM exists and its design questions are unrecorded" },
            Disconnected { owner_feature: "platform-runtime-vision-acceptance", reason: "contract only; git_roundtrip.sh and the native queue/credential cases did not run" },
            Disconnected { owner_feature: "platform-tasks-ci-acceptance", reason: "contract only; no protected flowd receipt, verifier or native task profile exists" },
            Disconnected { owner_feature: "fastenv-defeat-run-i5", reason: "contract only (reached through runtime_review); no grant-host run exists" },
            Disconnected { owner_feature: "fastenv-native-containment-prototype", reason: "contract only (reached through runtime_review); no nested scope is created" },
            Disconnected { owner_feature: "melt-scheduler-recovery-acceptance", reason: "contract only (reached through runtime_review); no scheduler, API or Worker loop runs" },
            Disconnected { owner_feature: "runtime-sibling-placement-decision", reason: "the owner decision is unrecorded; runtime_review reports it as DecisionUnrecorded" },
            Disconnected { owner_feature: "fastenv-ext-vm-design", reason: "every org VM design question is unrecorded" },
            Disconnected { owner_feature: "melt-runtime-delete-launcher", reason: "the launcher stays; removal always has a blocker in runtime_review" },
            Disconnected { owner_feature: "fastenv-ci-regression-coverage", reason: "a ctl CI requirement; connects only through forge_ci::selection::CiReviewPlan" },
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
