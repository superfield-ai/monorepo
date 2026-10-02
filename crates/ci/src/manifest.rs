//! Building the gate manifest from the trunk-pinned policy
//! (`policy-pinned-manifest`).
//!
//! The required gate comes from `.forgectl.yaml` **as committed on the
//! expected trunk object** ([`pin_policy_from_trunk`]), never from the
//! candidate. [`build_manifest`] then compares the candidate's own CI
//! definition against that policy: a candidate that deletes or edits a gate
//! step is refused ([`ManifestError::GateStepRemoved`],
//! [`ManifestError::GateStepAltered`]) instead of quietly producing a manifest
//! without it. Steps the candidate adds are reported, not run: they are not
//! part of the approved policy.
//!
//! The manifest's `policy_revision` is the pinned policy's digest, so the
//! digest a receipt signs commits to which trunk object the gate was read
//! from. Receipt verification recomputes that comparison with
//! `PinnedPolicy::check_manifest` (see `forge_flowd_protocol::policy_pin`).

use std::collections::BTreeMap;

use forge_core::config::{CiSection, ProjectConfig};
use forge_flowd_protocol::policy_pin::{PinnedPolicy, PolicyPinError};
use forge_flowd_protocol::{ExecutionManifest, ManifestStep, SecretReference};

/// The one step name a plain `ci.command` project runs
/// (`forge_core::plan::results::WORKFLOW_NAME`).
const SINGLE_STEP: &str = "ci";

/// What the operator supplies that the committed file cannot: the profile,
/// object format and policy version, and the approved version id of every
/// secret a step may ask for.
#[derive(Debug, Clone)]
pub struct PinSpec {
    pub object_format: String,
    pub execution_profile: String,
    pub policy_version: String,
    pub secret_versions: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    #[error("cannot read policy at {trunk_ref}: {reason}")]
    PolicyUnreadable { trunk_ref: String, reason: String },
    #[error("trunk policy at {0} defines no gate step")]
    NoGateSteps(String),
    #[error("secret {0} has no approved version id in the pin spec")]
    SecretVersionUnpinned(String),
    #[error("candidate removes the gate step {0}")]
    GateStepRemoved(String),
    #[error(
        "candidate alters the gate step {step_id}: trunk runs {expected:?}, candidate runs {got:?}"
    )]
    GateStepAltered {
        step_id: String,
        expected: String,
        got: String,
    },
    #[error("candidate asks for secret {0} on a gate step the policy does not approve it for")]
    CandidateSecretUnapproved(String),
    #[error("{0}")]
    Policy(#[from] PolicyPinError),
    #[error("manifest canonicalization: {0}")]
    Canon(String),
}

/// The effective gate steps of a project file: `ci.workflow`, or the single
/// `ci.command` step when no workflow is declared.
fn effective_steps(ci: &CiSection) -> Vec<(String, String, Vec<String>, Vec<String>)> {
    if ci.workflow.is_empty() {
        if ci.command.trim().is_empty() {
            return Vec::new();
        }
        return vec![(
            SINGLE_STEP.to_string(),
            ci.command.clone(),
            ci.capabilities.clone(),
            Vec::new(),
        )];
    }
    ci.workflow
        .iter()
        .map(|s| {
            (
                s.name.clone(),
                s.run.clone(),
                s.capabilities.clone(),
                s.secrets.clone(),
            )
        })
        .collect()
}

/// Pure half of [`pin_policy_from_trunk`]: the policy a project file's text
/// defines when read at `trunk_oid`.
pub fn pin_policy_from_text(
    trunk_ref: &str,
    trunk_oid: &str,
    project_yaml: &str,
    spec: &PinSpec,
) -> Result<PinnedPolicy, ManifestError> {
    let config =
        ProjectConfig::parse(project_yaml).map_err(|reason| ManifestError::PolicyUnreadable {
            trunk_ref: trunk_ref.to_string(),
            reason,
        })?;
    let steps = effective_steps(&config.ci);
    if steps.is_empty() {
        return Err(ManifestError::NoGateSteps(trunk_ref.to_string()));
    }
    let mut network_rules: Vec<String> = Vec::new();
    let mut secret_names: Vec<String> = Vec::new();
    for (name, _, caps, secrets) in &steps {
        network_rules.extend(caps.iter().map(|c| format!("{name}:{c}")));
        secret_names.extend(secrets.iter().cloned());
    }
    secret_names.sort();
    secret_names.dedup();
    let secrets = secret_names
        .into_iter()
        .map(|name| {
            let version = spec
                .secret_versions
                .get(&name)
                .ok_or_else(|| ManifestError::SecretVersionUnpinned(name.clone()))?;
            Ok(SecretReference {
                name,
                version_id: Some(version.clone()),
            })
        })
        .collect::<Result<Vec<_>, ManifestError>>()?;
    Ok(PinnedPolicy {
        trunk_ref: trunk_ref.to_string(),
        trunk_oid: trunk_oid.to_string(),
        object_format: spec.object_format.clone(),
        workflow: "gate".to_string(),
        steps: steps
            .into_iter()
            .map(|(id, command, _, _)| ManifestStep {
                id,
                command,
                timeout_seconds: None,
            })
            .collect(),
        image: config.ci.image.clone(),
        execution_profile: spec.execution_profile.clone(),
        network_rules,
        secrets,
        policy_version: spec.policy_version.clone(),
    })
}

fn git_show(repo: &str, rev: &str, path: &str) -> Result<String, String> {
    let out = forge_git::run_in("git", &["show", &format!("{rev}:{path}")], Some(repo));
    if out.exit_ok {
        Ok(out.stdout)
    } else {
        Err(out.stderr.trim().to_string())
    }
}

/// Read the approved policy from `.forgectl.yaml` at `trunk_ref` in `repo`,
/// pinned to the object id that ref resolves to now. No fallback to the
/// working tree: an unreadable trunk policy is a refusal, not a default.
pub fn pin_policy_from_trunk(
    repo: &str,
    trunk_ref: &str,
    spec: &PinSpec,
) -> Result<PinnedPolicy, ManifestError> {
    let unreadable = |reason: String| ManifestError::PolicyUnreadable {
        trunk_ref: trunk_ref.to_string(),
        reason,
    };
    let oid = forge_git::run_in("git", &["rev-parse", "--verify", trunk_ref], Some(repo));
    if !oid.exit_ok {
        return Err(unreadable(oid.stderr.trim().to_string()));
    }
    let oid = oid.stdout.trim().to_string();
    let text = git_show(repo, &oid, ".forgectl.yaml").map_err(unreadable)?;
    pin_policy_from_text(trunk_ref, &oid, &text, spec)
}

/// The `pinned_policy:` YAML block a flowd project entry takes, rendered
/// from `policy`. It parses back through flowd's `RegisteredProjectYaml`.
pub fn render_pinned_policy_yaml(policy: &PinnedPolicy) -> Result<String, String> {
    let mut map = serde_yaml::Mapping::new();
    map.insert(
        serde_yaml::Value::String("pinned_policy".to_string()),
        serde_yaml::to_value(policy).map_err(|e| e.to_string())?,
    );
    serde_yaml::to_string(&map).map_err(|e| e.to_string())
}

/// The identity of the candidate a manifest is built for.
#[derive(Debug, Clone)]
pub struct CandidateInputs {
    pub project_id: String,
    pub repository: String,
    pub source_oid: String,
    /// The candidate's own `.forgectl.yaml` text; `None` when the candidate
    /// has no such file (which deletes every gate step).
    pub project_yaml: Option<String>,
}

/// A manifest and the candidate steps that were not made part of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltManifest {
    pub manifest: ExecutionManifest,
    /// Step ids the candidate declares that the policy does not: reported,
    /// never run as part of the gate.
    pub ignored_candidate_steps: Vec<String>,
}

/// Build the manifest for `candidate` from `policy`. The manifest always
/// carries the policy's steps; the candidate's own definition is only
/// checked against them.
pub fn build_manifest(
    policy: &PinnedPolicy,
    candidate: &CandidateInputs,
) -> Result<BuiltManifest, ManifestError> {
    let cand_steps = match &candidate.project_yaml {
        Some(text) => ProjectConfig::parse(text)
            .map(|c| effective_steps(&c.ci))
            .map_err(|reason| ManifestError::PolicyUnreadable {
                trunk_ref: format!("candidate {}", candidate.source_oid),
                reason,
            })?,
        None => Vec::new(),
    };
    for want in &policy.steps {
        let Some((_, run, _, secrets)) = cand_steps.iter().find(|(id, ..)| *id == want.id) else {
            return Err(ManifestError::GateStepRemoved(want.id.clone()));
        };
        if *run != want.command {
            return Err(ManifestError::GateStepAltered {
                step_id: want.id.clone(),
                expected: want.command.clone(),
                got: run.clone(),
            });
        }
        if let Some(extra) = secrets
            .iter()
            .find(|s| !policy.secrets.iter().any(|p| &p.name == *s))
        {
            return Err(ManifestError::CandidateSecretUnapproved(extra.clone()));
        }
    }
    let ignored_candidate_steps = cand_steps
        .iter()
        .filter(|(id, ..)| !policy.steps.iter().any(|s| s.id == *id))
        .map(|(id, ..)| id.clone())
        .collect();
    let manifest = ExecutionManifest {
        project_id: candidate.project_id.clone(),
        repository: candidate.repository.clone(),
        source_oid: candidate.source_oid.clone(),
        object_format: policy.object_format.clone(),
        workflow: policy.workflow.clone(),
        required_step_ids: policy.steps.iter().map(|s| s.id.clone()).collect(),
        steps: policy.steps.clone(),
        environment: policy.secrets.clone(),
        network_rules: policy.network_rules.clone(),
        execution_profile: policy.execution_profile.clone(),
        policy_version: policy.policy_version.clone(),
        policy_revision: policy.revision()?,
        image: policy.image.clone(),
        ..ExecutionManifest::default()
    };
    // The builder's own output must satisfy the check receipt verification
    // will run; a builder that disagrees with the checker is a bug.
    policy.check_manifest(&manifest)?;
    manifest
        .digest()
        .map_err(|e| ManifestError::Canon(e.to_string()))?;
    Ok(BuiltManifest {
        manifest,
        ignored_candidate_steps,
    })
}

/// [`build_manifest`] reading the candidate's `.forgectl.yaml` from
/// `candidate_sha` in `repo`.
pub fn build_manifest_for_commit(
    repo: &str,
    policy: &PinnedPolicy,
    project_id: &str,
    repository: &str,
    candidate_sha: &str,
) -> Result<BuiltManifest, ManifestError> {
    build_manifest(
        policy,
        &CandidateInputs {
            project_id: project_id.to_string(),
            repository: repository.to_string(),
            source_oid: candidate_sha.to_string(),
            project_yaml: git_show(repo, candidate_sha, ".forgectl.yaml").ok(),
        },
    )
}

#[cfg(test)]
#[path = "manifest_tests.rs"]
mod tests;
