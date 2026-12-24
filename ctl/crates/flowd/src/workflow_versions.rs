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
//! Registering grants no secret. A version runs with none of its project's secrets, unless the operator names them
//! for that one version:
//!
//! ```yaml
//! workflow_secrets:
//!   - project_id: acme
//!     workflow_version: "sha256:..."
//!     secrets: [REGISTRY_TOKEN]
//! ```
//!
//! A step then gets only what it declares under `secrets:`. A step that declares a secret with no grant is refused
//! by name, and so is the whole run. The commit under test can read a secret its step holds, as it can in the
//! pinned gate. All steps of a version share one workspace, so the version, not the step, is what a grant trusts.
//! Its caches are its own, and flowd scrubs its secrets from the output of every step.
//!
//! A version is named by the sha256 of its flow file. It is stored once and never changed. A run names it in
//! `ExecutionSpec::workflow_version`, and flowd takes the steps from the stored bytes, never from the commit.
//! Such a run is never gate eligible, and its receipt fails a project's own gate check, because the manifest's
//! flow digest is not the pinned one.

use crate::execution::AttemptEngine;
use crate::flow_pin::ResolvedGateFlow;
use forge_flowd_protocol::forge_host::{
    check_registration, RegisteredWorkflow, RegisteredWorkflows, ResolvedWorkflow,
    WorkflowRegistration,
};
use forge_flowd_protocol::{
    BeginExecutionIntent, ExecutionSpec, GateFlowPin, ProtocolError, RegisteredProject,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;

/// The largest flow file a call may register.
pub const MAX_FLOW_BYTES: usize = 256 * 1024;
/// The most versions one project may hold. Nothing removes a version.
pub const MAX_VERSIONS: usize = 4096;
/// The most versions one list names.
pub const MAX_LISTED: usize = 200;
const FORMAT: u32 = 1;

/// One `workflow_registration:` entry of `policy.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistrationGrant {
    pub project_id: String,
    /// The enrolled session ids that may register. A child session is not its parent.
    pub sessions: Vec<String>,
}

/// One `workflow_secrets:` entry of `policy.yaml`: the secrets one registered version may be handed.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowSecretGrant {
    pub project_id: String,
    /// `sha256:` of the flow file, so a changed file has no grant.
    pub workflow_version: String,
    /// Names from the project's own `secrets:`.
    pub secrets: Vec<String>,
}

pub fn validate_secret_grants(
    grants: &[WorkflowSecretGrant],
    projects: &[crate::config::RegisteredProjectYaml],
) -> Result<(), String> {
    for (i, grant) in grants.iter().enumerate() {
        let id = &grant.project_id;
        let refuse = |why: String| Err(format!("workflow_secrets for project {id}: {why}"));
        let Some(project) = projects.iter().find(|p| &p.project_id == id) else {
            return refuse("no `projects:` entry registers this project".into());
        };
        if !GateFlowPin::digest_is_sha256(&grant.workflow_version) {
            return refuse("`workflow_version` is not `sha256:` and 64 lowercase hex".into());
        }
        let same = |g: &WorkflowSecretGrant| {
            &g.project_id == id && g.workflow_version == grant.workflow_version
        };
        if grants[..i].iter().any(same) {
            return refuse("the version has two entries".into());
        }
        if grant.secrets.is_empty() {
            return refuse("`secrets` names no secret".into());
        }
        let known = |s: &String| project.secrets.iter().any(|p| &p.name == s);
        if let Some(name) = grant.secrets.iter().find(|s| !known(s)) {
            return refuse(format!("the project registers no secret {name}"));
        }
    }
    Ok(())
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

    /// The newest [`MAX_LISTED`] versions of `project_id`, and whether there are more. A version is written once, so
    /// its file's time is when it was registered. A damaged one fails the whole list: a list without it would lie.
    fn newest(&self, project_id: &str) -> Result<(Vec<StoredVersion>, bool), ProtocolError> {
        let dir = self.dir(project_id);
        let files = crate::check_reuse::newest_json(&dir)
            .map_err(|e| ProtocolError::Unavailable(format!("{}: {e}", dir.display())))?;
        let more = files.len() > MAX_LISTED;
        let mut held = Vec::new();
        for path in files.into_iter().take(MAX_LISTED) {
            let hex = path.file_stem().unwrap_or_default().to_string_lossy();
            held.extend(self.load(project_id, &format!("sha256:{hex}"))?);
        }
        Ok((held, more))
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

/// A registered version, ready to run: every secret its steps declare is granted.
pub(crate) struct RegisteredFlow {
    pub pin: GateFlowPin,
    pub flow: ResolvedGateFlow,
    pub step_secrets: BTreeMap<String, Vec<String>>,
}

/// The cache partition of a run. A version that holds a secret shares no cache with any other workflow: its steps
/// could leave the secret there.
pub(crate) fn cache_partition(record: &forge_flowd_protocol::AttemptRecord) -> String {
    let profile = &record.execution_profile;
    let version = &record.manifest.workflow_version;
    if version.is_empty() || record.manifest.environment.is_empty() {
        return profile.clone();
    }
    format!(
        "{profile}-workflow-{}",
        version.trim_start_matches("sha256:")
    )
}

fn steps_of(text: &str, flow: &GateFlowPin) -> Result<ResolvedGateFlow, ProtocolError> {
    Ok(ResolvedGateFlow {
        steps: crate::flow_pin::steps_from_text(text, &flow.path)?,
        digest: flow.digest.clone(),
    })
}

/// The secrets each step declares, by step id. A declaration grants nothing.
fn declared_secrets(
    text: &str,
    path: &str,
) -> Result<BTreeMap<String, Vec<String>>, ProtocolError> {
    let flow = forge_flow::parse::parse_flow_yaml_named(text, path)
        .map_err(|why| ProtocolError::PolicyDenied(format!("flow file refused: {why}")))?;
    let named = flow.steps.iter().filter(|s| !s.secrets.is_empty());
    Ok(named
        .map(|s| {
            let once: BTreeSet<&String> = s.secrets.iter().collect();
            (s.id.clone(), once.into_iter().cloned().collect())
        })
        .collect())
}

/// One step's secrets as (name, value).
type SecretValues = Vec<(String, String)>;

impl AttemptEngine {
    /// Refuse, by step and name, a declared secret the operator did not grant to this version.
    fn check_secret_grant(
        &self,
        project_id: &str,
        version: &str,
        step: &str,
        names: &[String],
    ) -> Result<(), String> {
        let grant = self
            .workflow_secret_grants
            .iter()
            .find(|g| g.project_id == project_id && g.workflow_version == version);
        let granted = |name: &String| grant.is_some_and(|g| g.secrets.contains(name));
        match names.iter().find(|n| !granted(n)) {
            None => Ok(()),
            Some(name) => Err(format!(
                "step {step} declares the secret {name}, and flowd's policy.yaml has no `workflow_secrets` entry \
                 that grants it to workflow version {version} of project {project_id}"
            )),
        }
    }

    /// What `step` is handed, and every value to scrub from its output. A step of the pinned gate gets the
    /// project's secrets, as before. A step of a registered version gets what it declared, once the grant is
    /// asked again: an attempt can outlive the policy it began under.
    pub(crate) fn step_secrets(
        &self,
        project: &RegisteredProject,
        record: &forge_flowd_protocol::AttemptRecord,
        step: &str,
    ) -> Result<(SecretValues, Vec<String>), String> {
        let manifest = &record.manifest;
        let version = &manifest.workflow_version;
        for (declaring, names) in &manifest.step_secrets {
            self.check_secret_grant(&project.project_id, version, declaring, names)?;
        }
        let all = self.secret_env(project, manifest)?;
        let scrub = all.iter().map(|(_, value)| value.clone()).collect();
        if version.is_empty() {
            return Ok((all, scrub));
        }
        let names = manifest.step_secrets.get(step);
        let own = |name: &String| names.is_some_and(|n| n.contains(name));
        let handed: SecretValues = all.into_iter().filter(|(name, _)| own(name)).collect();
        // An earlier step's files stay when its container was not seen to end. The next step would read them.
        if !handed.is_empty()
            && crate::secret_delivery::secret_dir(&self.run_root, record.execution_id).exists()
        {
            return Err(format!(
                "step {step} not started: an earlier step's secret files are still delivered"
            ));
        }
        Ok((handed, scrub))
    }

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

    /// Refuse a session the operator's `workflow_registration` entry for `project_id` does not name.
    fn check_registrar(&self, project_id: &str, session: &str) -> Result<(), ProtocolError> {
        self.project(project_id)?;
        // Plan: forge prototype plan, owner decision 21 (23 December 2026): hosted projects (`crate::hosted_projects`).
        // Intent: a hosted project has no `workflow_registration` entry. Its registrars are the sessions bound to it.
        // Approach: the hosted rule decides alone for a hosted project, so no static list can widen it.
        // Status: implemented, compile only, untested.
        if self.is_hosted_project(project_id) {
            if self.hosted_session_allowed(project_id, session) {
                return Ok(());
            }
            return Err(ProtocolError::PolicyDenied(format!(
                "session {session} may not register a workflow for project {project_id}: it is not a session that \
                 a parent named in `hosted_projects.parent_sessions` bound to this project"
            )));
        }
        let grant = self.registration_grant(project_id)?;
        if grant.sessions.iter().any(|s| s == session) {
            return Ok(());
        }
        Err(ProtocolError::PolicyDenied(format!(
            "session {session} may not register a workflow for project {project_id}: the operator's \
             `workflow_registration` entry does not name it"
        )))
    }

    /// The versions of `project_id`, for a session that may register one.
    pub(crate) fn list_versions(
        &self,
        project_id: &str,
        session: &str,
    ) -> Result<RegisteredWorkflows, ProtocolError> {
        self.check_registrar(project_id, session)?;
        let (held, more) = self.versions.newest(project_id)?;
        let workflows = held.into_iter().map(|version| {
            let steps = steps_of(&version.text, &version.flow)?.steps;
            Ok(RegisteredWorkflow {
                flow: version.flow,
                registered_by: version.registered_by,
                registered_at: version.registered_at,
                created: false,
                step_ids: steps.into_iter().map(|s| s.id).collect(),
            })
        });
        Ok(RegisteredWorkflows {
            workflows: workflows.collect::<Result<_, ProtocolError>>()?,
            more,
        })
    }

    pub(crate) fn register_version(
        &self,
        registration: &WorkflowRegistration,
        file: &[u8],
    ) -> Result<RegisteredWorkflow, ProtocolError> {
        self.check_registrar(&registration.project_id, &registration.registered_by)?;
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
        // What the step runtime never gives a step is refused here too, by its stable name: with the prototype step
        // runtime a secret, a Docker API and a network (`forge_sandbox::fastenv_exec::refuse_asks`). Docker
        // refuses nothing here: the operator's grants decide at run time, as before.
        let parsed = forge_flow::parse::parse_flow_yaml_named(text, &registration.flow.path)
            .map_err(|why| ProtocolError::InvalidRequest(format!("flow file refused: {why}")))?;
        for step in &parsed.steps {
            if let Some(why) =
                self.step_runner
                    .refuse_asks(&step.id, &step.secrets, &step.capabilities)
            {
                return Err(ProtocolError::InvalidRequest(why));
            }
        }
        // A declaration CI memory cannot read is refused here, where its author still looks at the file.
        forge_flow::gate::declared_inputs_from_flow_text(text, &registration.flow.path)
            .map_err(|why| ProtocolError::InvalidRequest(format!("flow file refused: {why}")))?;
        // A `select:` word nobody knows is refused here too (`crate::sharp_selection`).
        forge_flow::gate::selectable_steps_from_flow_text(text, &registration.flow.path)
            .map_err(|why| ProtocolError::InvalidRequest(format!("flow file refused: {why}")))?;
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
    ) -> Result<RegisteredFlow, ProtocolError> {
        // Hosted projects (`crate::hosted_projects`, owner decision 21): the rule stands in for the entry. Removing
        // the rule or the admission stops the runs, as removing the entry does. Compile only, untested.
        if !self.is_hosted_project(project_id) {
            self.registration_grant(project_id)?;
        }
        let held = self.versions.load(project_id, version)?.ok_or_else(|| {
            ProtocolError::PolicyDenied(format!(
                "project {project_id} has no registered workflow version {version}"
            ))
        })?;
        let flow = steps_of(&held.text, &held.flow)?;
        let step_secrets = declared_secrets(&held.text, &held.flow.path)?;
        for (step, names) in &step_secrets {
            self.check_secret_grant(project_id, version, step, names)
                .map_err(ProtocolError::PolicyDenied)?;
        }
        Ok(RegisteredFlow {
            pin: held.flow,
            flow,
            step_secrets,
        })
    }

    /// The `inputs:` each step of one registered version declares, by step id
    /// (`forge_flow::gate::declared_inputs_from_flow_text`). A version that is gone or unreadable declares none.
    pub(crate) fn declared_inputs(
        &self,
        project_id: &str,
        version: &str,
    ) -> Option<BTreeMap<String, Vec<String>>> {
        let held = self.versions.load(project_id, version).ok()??;
        forge_flow::gate::declared_inputs_from_flow_text(&held.text, &held.flow.path).ok()
    }

    /// The `select:` word of each step of one registered version, by step id
    /// (`forge_flow::gate::selectable_steps_from_flow_text`). A version that is gone or unreadable has none, so
    /// every step of it runs whole.
    pub(crate) fn selectable_steps(
        &self,
        project_id: &str,
        version: &str,
    ) -> BTreeMap<String, String> {
        self.versions
            .load(project_id, version)
            .ok()
            .flatten()
            .and_then(|held| {
                forge_flow::gate::selectable_steps_from_flow_text(&held.text, &held.flow.path).ok()
            })
            .unwrap_or_default()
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
