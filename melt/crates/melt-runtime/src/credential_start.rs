//! Credential/start composition proposal.

use crate::provider_migration::DeploymentIntent;

// Plan: melt-runtime-credential-orchestration
// Intent: compose prepare/bind/activate without hiding independent store failure.
// Approach: explicit mode, compensation and reconcile-the-same-operation instructions.
// Status: proposal only; neither file bytes nor proxy authority are issued here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialMode {
    None,
    ExplicitFile,
    CcsdProxy,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartStep {
    Preflight,
    Reserve,
    PrepareSession,
    BindResources,
    PrepareProcess,
    ObservePrepared,
    BindSession,
    ConsumeActivation,
    ReleaseBarrier,
    AwaitReadiness,
    RecordDesiredObserved,
}
#[derive(Debug, Clone, Copy)]
pub enum Compensation {
    DenySession,
    StopExactIncarnation,
    RetainReservationUntilClean,
    QuerySameOperation,
}
#[derive(Debug, Clone)]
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
        if credential_mode == CredentialMode::CcsdProxy {
            steps.push(StartStep::PrepareSession);
        }
        if credential_mode != CredentialMode::None {
            steps.push(StartStep::BindResources);
        }
        steps.push(StartStep::PrepareProcess);
        if credential_mode == CredentialMode::CcsdProxy {
            steps.extend([
                StartStep::ObservePrepared,
                StartStep::BindSession,
                StartStep::ConsumeActivation,
            ]);
        }
        steps.extend([
            StartStep::ReleaseBarrier,
            StartStep::AwaitReadiness,
            StartStep::RecordDesiredObserved,
        ]);
        Self {
            intent,
            credential_mode,
            steps,
            compensation: vec![
                Compensation::DenySession,
                Compensation::StopExactIncarnation,
                Compensation::RetainReservationUntilClean,
                Compensation::QuerySameOperation,
            ],
        }
    }
}
