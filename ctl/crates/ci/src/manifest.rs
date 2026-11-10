//! Building the gate manifest from the trunk-pinned policy
//! (`policy-pinned-manifest`, `flowd-gate-steps-from-pinned-flow-file`).
//!
//! The gate comes from the flow file `.forgectl.yaml`'s `ci.workflow` names,
//! **as committed on the expected trunk object** ([`pin_policy_from_trunk`]),
//! never from the candidate. The pinned policy holds that file's path and
//! digest and no step list. [`build_manifest`] then compares the candidate's
//! own copy of the file against the pinned digest: a candidate that edits the
//! gate file is refused ([`ManifestError::GateFlowAltered`]) instead of
//! quietly producing a manifest for steps it did not run.
//!
//! The manifest's `policy_revision` is the pinned policy's digest, so the
//! digest a receipt signs commits to which trunk object the gate was read
//! from. Receipt verification recomputes that comparison with
//! `PinnedPolicy::check_manifest` (see `forge_flowd_protocol::policy_pin`).

use std::collections::BTreeMap;

use forge_core::config::ProjectConfig;
use forge_flowd_protocol::policy_pin::{PinnedPolicy, PolicyPinError};
use forge_flowd_protocol::{ExecutionManifest, GateFlowPin, ManifestStep, SecretReference};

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
    #[error(
        "trunk policy at {0} names no gate flow file: set `ci.workflow` in .forgectl.yaml to the \
         path of the flow file whose run steps are the gate"
    )]
    NoGateFlow(String),
    #[error("gate flow file {path} is unreadable at {rev}: {reason}")]
    GateFlowUnreadable {
        path: String,
        rev: String,
        reason: String,
    },
    #[error("{0}")]
    GateFlowRefused(String),
    #[error("secret {0} has no approved version id in the pin spec")]
    SecretVersionUnpinned(String),
    #[error("candidate has no gate flow file {0}, so it removes every gate step")]
    GateFlowAbsent(String),
    #[error(
        "candidate alters the gate flow file {path}: trunk pins digest {expected}, candidate has \
         {got}"
    )]
    GateFlowAltered {
        path: String,
        expected: String,
        got: String,
    },
    #[error("{0}")]
    Policy(#[from] PolicyPinError),
    #[error("manifest canonicalization: {0}")]
    Canon(String),
}

/// Pure half of [`pin_policy_from_trunk`]: the policy a project file's text
/// defines when read at `trunk_oid`, given the bytes of the flow file its
/// `ci.workflow` names ([`gate_flow_path`] says which file that is).
///
/// The policy holds the file's name, path and sha256, and no step list. The
/// file must pass the same reader flowd uses, so a file flowd would refuse is
/// refused here, before an operator pins it.
pub fn pin_policy_from_text(
    trunk_ref: &str,
    trunk_oid: &str,
    project_yaml: &str,
    flow_text: &str,
    spec: &PinSpec,
) -> Result<PinnedPolicy, ManifestError> {
    let config = parse_project(trunk_ref, project_yaml)?;
    let path = config.ci.workflow.clone();
    if path.is_empty() {
        return Err(ManifestError::NoGateFlow(trunk_ref.to_string()));
    }
    forge_flow::gate::gate_steps_from_flow_text(flow_text, &path)
        .map_err(ManifestError::GateFlowRefused)?;
    let flow = forge_flow::parse_flow_yaml_named(flow_text, &path)
        .map_err(ManifestError::GateFlowRefused)?;
    let mut network_rules: Vec<String> = Vec::new();
    let mut secret_names: Vec<String> = Vec::new();
    for step in &flow.steps {
        network_rules.extend(step.capabilities.iter().map(|c| format!("{}:{c}", step.id)));
        secret_names.extend(step.secrets.iter().cloned());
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
        gate_flow: GateFlowPin {
            name: flow.name,
            path,
            digest: GateFlowPin::digest_of(flow_text.as_bytes()),
        },
        image: config.ci.image.clone(),
        execution_profile: spec.execution_profile.clone(),
        network_rules,
        secrets,
        policy_version: spec.policy_version.clone(),
    })
}

fn parse_project(trunk_ref: &str, project_yaml: &str) -> Result<ProjectConfig, ManifestError> {
    ProjectConfig::parse(project_yaml).map_err(|reason| ManifestError::PolicyUnreadable {
        trunk_ref: trunk_ref.to_string(),
        reason,
    })
}

/// The gate flow file a project file's `ci.workflow` names. Refused when it
/// names none.
pub fn gate_flow_path(trunk_ref: &str, project_yaml: &str) -> Result<String, ManifestError> {
    let config = parse_project(trunk_ref, project_yaml)?;
    if config.ci.workflow.is_empty() {
        return Err(ManifestError::NoGateFlow(trunk_ref.to_string()));
    }
    Ok(config.ci.workflow)
}

/// The bytes of `path` at `rev`, exactly as git stores them, as text.
fn git_show(repo: &str, rev: &str, path: &str) -> Result<String, String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["show", &format!("{rev}:{path}")])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    String::from_utf8(out.stdout).map_err(|_| "not UTF-8 text".to_string())
}

/// Read the approved policy from `.forgectl.yaml` and the flow file it names
/// at `trunk_ref` in `repo`, pinned to the object id that ref resolves to
/// now. No fallback to the working tree: an unreadable trunk policy is a
/// refusal, not a default.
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
    let path = gate_flow_path(trunk_ref, &text)?;
    let flow = git_show(repo, &oid, &path).map_err(|reason| ManifestError::GateFlowUnreadable {
        path: path.clone(),
        rev: oid.clone(),
        reason,
    })?;
    pin_policy_from_text(trunk_ref, &oid, &text, &flow, spec)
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
    /// The candidate's own copy of the gate flow file, at the pinned path;
    /// `None` when the candidate has no such file (which deletes every gate
    /// step).
    pub flow_text: Option<String>,
}

/// A manifest built for a candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltManifest {
    pub manifest: ExecutionManifest,
}

/// Build the manifest for `candidate` from `policy`. The candidate's copy of
/// the gate flow file must have the pinned digest, which makes it the bytes
/// trunk pinned: the steps are read from them with the reader flowd uses, so
/// the manifest names the steps flowd would resolve for the same commit.
pub fn build_manifest(
    policy: &PinnedPolicy,
    candidate: &CandidateInputs,
) -> Result<BuiltManifest, ManifestError> {
    let pin = &policy.gate_flow;
    let Some(text) = &candidate.flow_text else {
        return Err(ManifestError::GateFlowAbsent(pin.path.clone()));
    };
    let got = GateFlowPin::digest_of(text.as_bytes());
    if got != pin.digest {
        return Err(ManifestError::GateFlowAltered {
            path: pin.path.clone(),
            expected: pin.digest.clone(),
            got,
        });
    }
    let steps: Vec<ManifestStep> = forge_flow::gate::gate_steps_from_flow_text(text, &pin.path)
        .map_err(ManifestError::GateFlowRefused)?
        .into_iter()
        .map(|s| ManifestStep {
            id: s.id,
            command: s.command,
            timeout_seconds: s.timeout_seconds,
        })
        .collect();
    let manifest = ExecutionManifest {
        project_id: candidate.project_id.clone(),
        repository: candidate.repository.clone(),
        source_oid: candidate.source_oid.clone(),
        object_format: policy.object_format.clone(),
        workflow: pin.name.clone(),
        required_step_ids: steps.iter().map(|s| s.id.clone()).collect(),
        steps,
        environment: policy.secrets.clone(),
        network_rules: policy.network_rules.clone(),
        execution_profile: policy.execution_profile.clone(),
        policy_version: policy.policy_version.clone(),
        policy_revision: policy.revision()?,
        image: policy.image.clone(),
        flow_path: pin.path.clone(),
        flow_digest: pin.digest.clone(),
        ..ExecutionManifest::default()
    };
    // The builder's own output must satisfy the check receipt verification
    // will run; a builder that disagrees with the checker is a bug.
    policy.check_manifest(&manifest)?;
    manifest
        .digest()
        .map_err(|e| ManifestError::Canon(e.to_string()))?;
    Ok(BuiltManifest { manifest })
}

/// [`build_manifest`] reading the candidate's copy of the gate flow file from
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
            flow_text: git_show(repo, candidate_sha, &policy.gate_flow.path).ok(),
        },
    )
}

#[cfg(test)]
#[path = "manifest_tests.rs"]
mod tests;
