//! Workflow versions an authorized call registers (`flowd-workflow-registration-by-call`).
//!
//! The operator's `policy.yaml` decides who may register, with one entry per project:
//!
//! ```yaml
//! workflow_registration:
//!   - project_id: acme
//!     sessions: [forge-platform]
//! ```
//!
//! A session registers only when two things hold. The operator enrolled it with the action `workflow.register`,
//! and this list names its session id. The operator picks that id at enrollment. A child session gets a random
//! one, so a delegated session never matches. With no entry nothing is registered, resolved or run by version,
//! and the pinned gate flow stays the only one.
//!
//! A version is named by the sha256 of its flow file. It is stored once and never changed. A run names it in
//! `ExecutionSpec::workflow_version`, and flowd takes the steps from the stored bytes, never from the commit.
//! Such a run is never gate eligible, and its receipt fails a project's own gate check, because the manifest's
//! flow digest is not the pinned one.

use crate::execution::AttemptEngine;
use crate::flow_pin::ResolvedGateFlow;
use forge_flowd_protocol::forge_host::{
    check_registration, RegisteredWorkflow, ResolvedWorkflow, WorkflowRegistration,
};
use forge_flowd_protocol::{
    BeginExecutionIntent, ExecutionSpec, GateFlowPin, ProtocolError, RegisteredProject,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Mutex;

/// The largest flow file a call may register.
pub const MAX_FLOW_BYTES: usize = 256 * 1024;
/// The most versions one project may hold. Nothing removes a version.
pub const MAX_VERSIONS: usize = 4096;
const FORMAT: u32 = 1;

/// One `workflow_registration:` entry of `policy.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistrationGrant {
    pub project_id: String,
    /// The enrolled session ids that may register. A child session is not its parent.
    pub sessions: Vec<String>,
}

/// Refuse a grant that names no known project or no session, and a project whose runs a caller could not pin
/// ahead of time or should not steer.
pub fn validate_grants(
    grants: &[RegistrationGrant],
    projects: &[crate::config::RegisteredProjectYaml],
) -> Result<(), String> {
    for (i, grant) in grants.iter().enumerate() {
        let id = &grant.project_id;
        let refuse = |why: &str| Err(format!("workflow_registration for project {id}: {why}"));
        let Some(project) = projects.iter().find(|p| &p.project_id == id) else {
            return refuse("no `projects:` entry registers this project");
        };
        if grants[..i].iter().any(|g| &g.project_id == id) {
            return refuse("the project has two entries");
        }
        if grant.sessions.is_empty() || grant.sessions.iter().any(|s| s.trim().is_empty()) {
            return refuse("`sessions` must name each enrolled session that may register");
        }
        if project.application.is_some() {
            return refuse("an application workflow has its own registration");
        }
        if !project.secrets.is_empty() {
            return refuse(
                "the project has secrets, and a registered workflow would run with them",
            );
        }
        if project.image.starts_with(forge_sandbox::DOCKERFILE_PREFIX) {
            return refuse(
                "the image is built per run, so no manifest digest is known before a run",
            );
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredVersion {
    format: u32,
    project_id: String,
    flow: GateFlowPin,
    /// The flow file, byte for byte.
    text: String,
    registered_by: String,
    registered_at: u64,
}

/// The versions on disk, in flowd's durable root.
pub(crate) struct VersionStore {
    root: PathBuf,
    write: Mutex<()>,
}

impl VersionStore {
    pub(crate) fn new(root: PathBuf) -> Self {
        VersionStore {
            root,
            write: Mutex::new(()),
        }
    }

    /// A project id is not a safe path component, so its digest names the folder.
    fn dir(&self, project_id: &str) -> PathBuf {
        let digest = GateFlowPin::digest_of(project_id.as_bytes());
        self.root.join(digest.trim_start_matches("sha256:"))
    }

    fn load(
        &self,
        project_id: &str,
        version: &str,
    ) -> Result<Option<StoredVersion>, ProtocolError> {
        if !GateFlowPin::digest_is_sha256(version) {
            return Err(ProtocolError::InvalidRequest(format!(
                "workflow version {version:?} is not `sha256:` and 64 lowercase hex"
            )));
        }
        let name = format!("{}.json", version.trim_start_matches("sha256:"));
        let path = self.dir(project_id).join(name);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(ProtocolError::Unavailable(format!(
                    "{}: {e}",
                    path.display()
                )))
            }
        };
        // The name is a claim about the bytes, so it is checked on every read.
        serde_json::from_slice::<StoredVersion>(&bytes)
            .ok()
            .filter(|v| {
                v.format == FORMAT
                    && v.project_id == project_id
                    && v.flow.digest == version
                    && GateFlowPin::digest_of(v.text.as_bytes()) == version
            })
            .map(Some)
            .ok_or_else(|| {
                ProtocolError::ExecutionFailed(format!(
                    "workflow version {version} is damaged in flowd's store, so it does not run"
                ))
            })
    }

    /// Store `version` unless it is there. The answer says whether this call stored it.
    fn insert(&self, version: StoredVersion) -> Result<(StoredVersion, bool), ProtocolError> {
        let _one_writer = self.write.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(held) = self.load(&version.project_id, &version.flow.digest)? {
            if held.flow != version.flow {
                return Err(ProtocolError::PolicyDenied(format!(
                    "workflow version {} is registered as {} at {}: a version never changes",
                    held.flow.digest, held.flow.name, held.flow.path
                )));
            }
            return Ok((held, false));
        }
        let dir = self.dir(&version.project_id);
        let held = std::fs::read_dir(&dir).map_or(0, |d| d.count());
        if held >= MAX_VERSIONS {
            return Err(ProtocolError::ResourceExhausted(format!(
                "project {} already holds {held} workflow versions",
                version.project_id
            )));
        }
        let hex = version.flow.digest.trim_start_matches("sha256:");
        let unwritten = |e: String| ProtocolError::Unavailable(format!("workflow version: {e}"));
        let bytes = serde_json::to_vec_pretty(&version).map_err(|e| unwritten(e.to_string()))?;
        forge_flowd_proto_grpc::durable::types::write_atomic(
            &dir.join(format!("{hex}.json")),
            &bytes,
        )
        .map_err(|e| unwritten(e.to_string()))?;
        Ok((version, true))
    }
}

fn steps_of(text: &str, flow: &GateFlowPin) -> Result<ResolvedGateFlow, ProtocolError> {
    Ok(ResolvedGateFlow {
        steps: crate::flow_pin::steps_from_text(text, &flow.path)?,
        digest: flow.digest.clone(),
    })
}

impl AttemptEngine {
    /// The operator's grant for `project_id`, or the refusal every call gets without one.
    fn registration_grant(&self, project_id: &str) -> Result<&RegistrationGrant, ProtocolError> {
        self.registration_grants
            .iter()
            .find(|g| g.project_id == project_id)
            .ok_or_else(|| {
                ProtocolError::PolicyDenied(format!(
                    "an operator pins the workflow of project {project_id}: flowd's policy.yaml has no \
                     `workflow_registration` entry for it"
                ))
            })
    }

    pub(crate) fn register_version(
        &self,
        registration: &WorkflowRegistration,
        file: &[u8],
    ) -> Result<RegisteredWorkflow, ProtocolError> {
        self.project(&registration.project_id)?;
        let grant = self.registration_grant(&registration.project_id)?;
        if !grant.sessions.contains(&registration.registered_by) {
            return Err(ProtocolError::PolicyDenied(format!(
                "session {} may not register a workflow for project {}: the operator's \
                 `workflow_registration` entry does not name it",
                registration.registered_by, registration.project_id
            )));
        }
        if file.len() > MAX_FLOW_BYTES {
            return Err(ProtocolError::InvalidRequest(format!(
                "the flow file has {} bytes, over the limit of {MAX_FLOW_BYTES}",
                file.len()
            )));
        }
        check_registration(registration, file)
            .map_err(|e| ProtocolError::InvalidRequest(e.to_string()))?;
        let text = std::str::from_utf8(file)
            .map_err(|_| ProtocolError::InvalidRequest("the flow file is not UTF-8".into()))?;
        let steps = steps_of(text, &registration.flow)?.steps;
        let (held, created) = self.versions.insert(StoredVersion {
            format: FORMAT,
            project_id: registration.project_id.clone(),
            flow: registration.flow.clone(),
            text: text.to_string(),
            registered_by: registration.registered_by.clone(),
            registered_at: (self.clock)(),
        })?;
        Ok(RegisteredWorkflow {
            flow: held.flow,
            registered_by: held.registered_by,
            registered_at: held.registered_at,
            created,
            step_ids: steps.into_iter().map(|s| s.id).collect(),
        })
    }

    /// The pin and steps of one registered version. The grant is asked again, so removing it stops the runs too.
    pub(crate) fn registered_flow(
        &self,
        project_id: &str,
        version: &str,
    ) -> Result<(GateFlowPin, ResolvedGateFlow), ProtocolError> {
        self.registration_grant(project_id)?;
        let held = self.versions.load(project_id, version)?.ok_or_else(|| {
            ProtocolError::PolicyDenied(format!(
                "project {project_id} has no registered workflow version {version}"
            ))
        })?;
        let flow = steps_of(&held.text, &held.flow)?;
        Ok((held.flow, flow))
    }

    /// Refuse, before anything is reserved, a run by version that no manifest digest could name ahead of time.
    pub(crate) fn admit_registered_begin(
        &self,
        intent: &BeginExecutionIntent,
    ) -> Result<(), ProtocolError> {
        if intent.workspace.is_some()
            || intent.destination_ref.is_some()
            || intent.staging_ref.is_some()
            || intent.candidate_oid.is_some()
        {
            return Err(ProtocolError::PolicyDenied(
                "a registered workflow version runs on a committed object only: it takes no workspace and no \
                 merge candidate"
                    .to_string(),
            ));
        }
        let spec = &intent.spec;
        self.registered_flow(&spec.project_id, &spec.workflow_version)
            .map(|_| ())
    }

    /// The manifest digest a run of `version` at `source_oid` will have. It reads no repository, so it does not
    /// say that the commit exists. Beginning the run does.
    pub(crate) fn resolve_version(
        &self,
        project_id: &str,
        version: &str,
        source_oid: &str,
    ) -> Result<ResolvedWorkflow, ProtocolError> {
        let project: &RegisteredProject = self.project(project_id)?;
        let hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
        let object_format = match source_oid.len() {
            40 if source_oid.bytes().all(hex) => "sha1",
            64 if source_oid.bytes().all(hex) => "sha256",
            _ => {
                return Err(ProtocolError::InvalidRequest(format!(
                    "{source_oid:?} is not a full, lowercase git object id"
                )))
            }
        };
        let spec = ExecutionSpec {
            project_id: project_id.to_string(),
            workflow_version: version.to_string(),
            source_oid: source_oid.to_string(),
            ..ExecutionSpec::default()
        };
        if version.is_empty() {
            return Err(ProtocolError::InvalidRequest(
                "no workflow version is named".into(),
            ));
        }
        let manifest =
            self.resolve_manifest(project, &spec, false, None, None, source_oid, object_format)?;
        Ok(ResolvedWorkflow {
            manifest_digest: manifest
                .digest()
                .map_err(|e| ProtocolError::InvalidRequest(e.to_string()))?,
            required_step_ids: manifest.required_step_ids,
            policy_version: manifest.policy_version,
        })
    }
}
