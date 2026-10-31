//! Credential/start composition proposal.

use crate::provider_migration::DeploymentIntent;
use serde::{Deserialize, Serialize};

// Plan: melt-runtime-credential-orchestration
// Intent: compose prepare/bind/activate without hiding independent store failure.
// Approach: explicit mode, compensation and reconcile-the-same-operation instructions.
// Status: the review artifact and the shared step list. `credential_orchestration` executes it; neither file bytes nor proxy authority are issued by this file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CredentialMode {
    None,
    ExplicitFile,
    CcsdProxy,
}
impl CredentialMode {
    /// Parse the spec spelling (`none`, `file`, `ccsd-proxy`). There is no default and no alias: an unknown word is
    /// an error, so a typo can never select a weaker mode.
    pub fn parse(word: &str) -> Result<Self, String> {
        match word {
            "none" => Ok(Self::None),
            "file" => Ok(Self::ExplicitFile),
            "ccsd-proxy" => Ok(Self::CcsdProxy),
            other => Err(format!(
                "credentials.mode `{other}` is not one of none, file, ccsd-proxy"
            )),
        }
    }
    /// The spec spelling.
    pub fn word(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ExplicitFile => "file",
            Self::CcsdProxy => "ccsd-proxy",
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
        Self {
            intent,
            credential_mode,
            steps: steps_for(credential_mode),
            compensation: vec![
                Compensation::DenySession,
                Compensation::StopExactIncarnation,
                Compensation::RetainReservationUntilClean,
                Compensation::QuerySameOperation,
            ],
        }
    }
}

/// The ordered steps of one start for a credential mode. `StartRecipe::describe` and the executable orchestrator
/// (`credential_orchestration`) share this one list, so the review artifact cannot drift from what runs.
pub fn steps_for(credential_mode: CredentialMode) -> Vec<StartStep> {
    {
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
        steps
    }
}
