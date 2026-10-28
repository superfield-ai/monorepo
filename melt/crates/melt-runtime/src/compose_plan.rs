//! Compose mapping proposal.

use crate::provider_migration::DeploymentIntent;

// Plan: melt-deploy-compose-ramp
// Intent: represent semantic loss before publishing any runnable conversion.
// Approach: each unsupported field remains a field-specific refusal; normal admission follows.
// Status: mapping contract only; no Compose parser/exporter or runnable result is supplied.
#[derive(Debug, Clone)]
pub struct ConversionIssue {
    pub field: String,
    pub reason: String,
}
#[derive(Debug, Clone)]
pub struct ComposeReview {
    pub proposed: Vec<DeploymentIntent>,
    pub refusals: Vec<ConversionIssue>,
}
