//! Review-only runtime composition; never registered with Runtime or melt deploy.
//! Existing LocalProvider and all defaults remain untouched.
pub use fastenv::hero_pass as native;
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
pub struct DeploymentIntent {
    pub workload: native::WorkloadIntent,
    pub provider: ProviderIntent,
    pub previous_incarnation: Observed<String>,
    pub source_artifact_provenance: [u8; 32],
    pub retained_volume_fence: Option<NonZeroU64>,
}

// Plan: melt-runtime-credential-orchestration
// Intent: compose prepare/bind/activate without hiding independent store failure.
// Approach: explicit mode, compensation and reconcile-the-same-operation instructions.
// Status: proposal only; neither file bytes nor proxy authority are issued here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialMode { None, ExplicitFile, CcsdProxy }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartStep {
    Preflight, Reserve, PrepareSession, BindResources, PrepareProcess,
    ObservePrepared, BindSession, ConsumeActivation, ReleaseBarrier,
    AwaitReadiness, RecordDesiredObserved,
}
#[derive(Debug, Clone, Copy)]
pub enum Compensation { DenySession, StopExactIncarnation, RetainReservationUntilClean, QuerySameOperation }
pub struct StartRecipe {
    pub intent: DeploymentIntent,
    pub credential_mode: CredentialMode,
    pub steps: Vec<StartStep>,
    pub compensation: Vec<Compensation>,
}
impl StartRecipe {
    /// Build a review artifact, not an executable or an admission decision.
    pub fn describe(intent: DeploymentIntent, credential_mode: CredentialMode) -> Self {
        let mut steps = vec![StartStep::Preflight, StartStep::Reserve];
        if credential_mode == CredentialMode::CcsdProxy { steps.push(StartStep::PrepareSession); }
        if credential_mode != CredentialMode::None { steps.push(StartStep::BindResources); }
        steps.push(StartStep::PrepareProcess);
        if credential_mode == CredentialMode::CcsdProxy {
            steps.extend([StartStep::ObservePrepared, StartStep::BindSession, StartStep::ConsumeActivation]);
        }
        steps.extend([StartStep::ReleaseBarrier, StartStep::AwaitReadiness, StartStep::RecordDesiredObserved]);
        Self { intent, credential_mode, steps, compensation: vec![Compensation::DenySession,
            Compensation::StopExactIncarnation, Compensation::RetainReservationUntilClean,
            Compensation::QuerySameOperation] }
    }
}

// Plan: melt-scheduler, melt-scheduler-event-sources
// Intent: scale against FastEnv capacity and authenticated worker activity, and deduplicate inputs.
// Approach: separate queue hints, claimed effects and controller authority; stale is never idle.
// Status: contract only; no scheduler, timer, webhook or database listener starts.
pub struct SchedulerIntent {
    pub reservation: native::ReservationIntent,
    pub min_replicas: u64,
    pub idle_after_ms: NonZeroU64,
    pub drain_grace_ms: NonZeroU64,
    pub restart_budget: NonZeroU64,
    pub activity: Observed<WorkerActivity>,
}
pub struct WorkerActivity { pub incarnation: String, pub sequence: NonZeroU64, pub active_claims: Vec<String> }
pub enum TriggerIntent {
    Schedule { timezone: String, missed_runs: MissedRuns, source_id: String },
    Webhook { source_id: String, authenticated_sender: String, max_burst: NonZeroU64 },
    DatabaseEvent { source_id: String, durable_cursor: String },
}
pub enum MissedRuns { Skip, CatchUp { max: NonZeroU64 } }
pub trait SchedulerAuthority {
    type DrainAcknowledgment;
    type Error;
    fn drain(&self, incarnation: &str, controller_epoch: NonZeroU64)
        -> Result<Self::DrainAcknowledgment, Self::Error>;
    fn stop_after_drain(&self, acknowledgment: Self::DrainAcknowledgment)
        -> Result<(), Self::Error>;
}

// Plan: melt-deploy-compose-ramp
// Intent: represent semantic loss before publishing any runnable conversion.
// Approach: each unsupported field remains a field-specific refusal; normal admission follows.
// Status: mapping contract only; no Compose parser/exporter or runnable result is supplied.
pub struct ConversionIssue { pub field: String, pub reason: String }
pub struct ComposeReview { pub proposed: Vec<DeploymentIntent>, pub refusals: Vec<ConversionIssue> }
