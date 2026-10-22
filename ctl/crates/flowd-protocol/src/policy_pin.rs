//! The approved merge policy a gate manifest must be resolved from
//! (`policy-pinned-manifest`).
//!
//! A [`PinnedPolicy`] is read from the *expected trunk* object, never from
//! the candidate. It names the gate steps, the image, the execution
//! profile, the network policy and the secret version ids a gate attempt is
//! allowed to use. Its [`PinnedPolicy::revision`] is the digest recorded in
//! [`crate::ExecutionManifest::policy_revision`], and therefore (through the
//! manifest digest a receipt signs) in every receipt.
//!
//! [`PinnedPolicy::check_manifest`] is the comparison receipt verification
//! runs against the *current* merge policy: any divergence, including a
//! missing or altered gate step, is a named refusal.
//!
//! Relation to path-scoped-ci: `forge_workflow::verify_recorded_selection`
//! pins *which CI commands run for a diff* to `.forgectl.yaml` at the trunk
//! ref. This module pins *what a gate attempt is allowed to be* to the same
//! trunk object, and carries that pin into the signed manifest. Both read
//! policy from trunk; neither trusts the candidate's copy.

use crate::{jcs, ExecutionManifest, ManifestStep, SecretReference};
use serde::{Deserialize, Serialize};

/// Approved, trunk-pinned policy for one project's gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedPolicy {
    /// The destination ref the policy was read from (e.g. `main`).
    pub trunk_ref: String,
    /// The trunk object id the policy was read at.
    pub trunk_oid: String,
    /// `"sha1"` or `"sha256"`.
    pub object_format: String,
    pub workflow: String,
    /// Every step here is required, in order.
    pub steps: Vec<ManifestStep>,
    pub image: String,
    pub execution_profile: String,
    pub network_rules: Vec<String>,
    /// Secret references with the version ids the policy approves.
    pub secrets: Vec<SecretReference>,
    pub policy_version: String,
}

/// Why a manifest does not match the pinned policy.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyPinError {
    #[error("policy canonicalization: {0}")]
    Canon(String),
    #[error("manifest policy revision {got:?} is not the pinned revision {expected}")]
    RevisionMismatch { expected: String, got: String },
    #[error("manifest is not gate eligible")]
    NotGateEligible,
    #[error("gate step {0} required by policy is missing from the manifest")]
    StepMissing(String),
    #[error("gate step {step_id} was altered: policy runs {expected:?}, manifest runs {got:?}")]
    StepAltered {
        step_id: String,
        expected: String,
        got: String,
    },
    #[error("manifest steps {got:?} are not exactly the pinned steps {expected:?}")]
    StepSequence {
        expected: Vec<String>,
        got: Vec<String>,
    },
    #[error("manifest {field} {got:?} differs from pinned policy {expected:?}")]
    FieldMismatch {
        field: &'static str,
        expected: String,
        got: String,
    },
    #[error("secret {0} carries no version id")]
    SecretVersionMissing(String),
}

impl PinnedPolicy {
    /// Canonical JCS text of the policy (restricted layer).
    pub fn canonical_json(&self) -> Result<String, PolicyPinError> {
        let value = serde_json::to_value(self).map_err(|e| PolicyPinError::Canon(e.to_string()))?;
        jcs::canonicalize_restricted(&value).map_err(|e| PolicyPinError::Canon(e.to_string()))
    }

    /// The policy revision: `sha256:` of the canonical policy bytes. It
    /// commits to the trunk object id, so moving trunk moves the revision.
    pub fn revision(&self) -> Result<String, PolicyPinError> {
        Ok(jcs::digest(&self.canonical_json()?))
    }

    /// Check a manifest against this policy. The manifest must carry this
    /// policy's revision and run exactly the pinned steps.
    pub fn check_manifest(&self, manifest: &ExecutionManifest) -> Result<(), PolicyPinError> {
        let expected = self.revision()?;
        if manifest.policy_revision != expected {
            return Err(PolicyPinError::RevisionMismatch {
                expected,
                got: manifest.policy_revision.clone(),
            });
        }
        if !manifest.gate_eligible {
            return Err(PolicyPinError::NotGateEligible);
        }
        for want in &self.steps {
            let Some(got) = manifest.steps.iter().find(|s| s.id == want.id) else {
                return Err(PolicyPinError::StepMissing(want.id.clone()));
            };
            if got.command != want.command || got.timeout_seconds != want.timeout_seconds {
                return Err(PolicyPinError::StepAltered {
                    step_id: want.id.clone(),
                    expected: want.command.clone(),
                    got: got.command.clone(),
                });
            }
        }
        let ids = |steps: &[ManifestStep]| steps.iter().map(|s| s.id.clone()).collect::<Vec<_>>();
        if ids(&self.steps) != ids(&manifest.steps)
            || ids(&self.steps) != manifest.required_step_ids
        {
            return Err(PolicyPinError::StepSequence {
                expected: ids(&self.steps),
                got: ids(&manifest.steps),
            });
        }
        let field = |field: &'static str, expected: &str, got: &str| {
            if expected == got {
                Ok(())
            } else {
                Err(PolicyPinError::FieldMismatch {
                    field,
                    expected: expected.to_string(),
                    got: got.to_string(),
                })
            }
        };
        field("image", &self.image, &manifest.image)?;
        field(
            "execution_profile",
            &self.execution_profile,
            &manifest.execution_profile,
        )?;
        field("workflow", &self.workflow, &manifest.workflow)?;
        field(
            "policy_version",
            &self.policy_version,
            &manifest.policy_version,
        )?;
        field(
            "object_format",
            &self.object_format,
            &manifest.object_format,
        )?;
        field(
            "network_rules",
            &format!("{:?}", self.network_rules),
            &format!("{:?}", manifest.network_rules),
        )?;
        for s in &manifest.environment {
            if s.version_id.is_none() {
                return Err(PolicyPinError::SecretVersionMissing(s.name.clone()));
            }
        }
        field(
            "environment",
            &format!("{:?}", self.secrets),
            &format!("{:?}", manifest.environment),
        )?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "policy_pin_tests.rs"]
mod tests;
