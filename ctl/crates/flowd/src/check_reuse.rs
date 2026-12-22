//! A receipt for a request whose checks already passed on the same inputs (`flowd-reuse-receipt`).
//!
//! Off unless the operator's `policy.yaml` names the project, the steps and an age:
//!
//! ```yaml
//! check_reuse:
//!   - project_id: acme
//!     steps: [lint, test]
//!     max_age_hours: 24
//! ```
//!
//! Listing a step is the operator's statement that its result depends on the source tree and on nothing flowd
//! cannot see. A step that reads the clock, the commit's own id or its history must not be listed. flowd takes the
//! rest from what it holds, and an input it cannot state makes the request run.
//!
//! The caller asks for each request, and gets either a signed `flowd.reuse-receipt.v1` or the reasons to run. The
//! caller supplies no fingerprint, names no earlier run and carries no receipt in.

use crate::execution::AttemptEngine;
use forge_flowd_protocol::forge_host::{
    obstacles, ReuseAnswer, ReuseReceipt, ReuseReceiptPayload, ReuseRequest, ReusedRun, REUSED,
    REUSE_RECEIPT_SCHEMA,
};
use forge_flowd_protocol::{
    AttemptRecord, AttemptState, ExecutionManifest, ExecutionSpec, GateFlowPin, InstallProfile,
    OperationId, ProtocolError, RegisteredProject,
};
use serde::Deserialize;
use std::path::PathBuf;

/// The longest age an operator may allow.
pub const MAX_AGE_HOURS: u64 = 24 * 30;

/// One `check_reuse:` entry of `policy.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReuseGrant {
    pub project_id: String,
    pub steps: Vec<String>,
    pub max_age_hours: u64,
}

pub fn validate_grants(
    grants: &[ReuseGrant],
    projects: &[crate::config::RegisteredProjectYaml],
) -> Result<(), String> {
    for (i, grant) in grants.iter().enumerate() {
        let id = &grant.project_id;
        let refuse = |why: &str| Err(format!("check_reuse for project {id}: {why}"));
        let Some(project) = projects.iter().find(|p| &p.project_id == id) else {
            return refuse("no `projects:` entry registers this project");
        };
        if project.application.is_some() {
            return refuse("an application workflow holds no gate check to reuse");
        }
        if grants[..i].iter().any(|g| &g.project_id == id) {
            return refuse("the project has two entries");
        }
        if grant.steps.is_empty() {
            return refuse("`steps` names no step");
        }
        if !(1..=MAX_AGE_HOURS).contains(&grant.max_age_hours) {
            return refuse("`max_age_hours` must be from 1 to 720");
        }
    }
    Ok(())
}

/// The build stamp of this daemon, or why it names no exact build.
fn build_stamp(stamp: &str) -> Option<&str> {
    let exact = stamp.len() >= 7 && stamp.bytes().all(|b| b.is_ascii_hexdigit());
    exact.then_some(stamp)
}

impl AttemptEngine {
    fn reuse_grant(&self, project_id: &str) -> Option<&ReuseGrant> {
        self.reuse_grants
            .iter()
            .find(|g| g.project_id == project_id)
    }

    /// The fingerprint of everything a step of `manifest` can depend on, or the inputs flowd cannot state.
    fn reuse_fingerprint(
        &self,
        project: &RegisteredProject,
        manifest: &ExecutionManifest,
    ) -> Result<String, Vec<String>> {
        let mut unknown = Vec::new();
        let mut when = |yes: bool, why: &str| {
            if yes {
                unknown.push(format!("unknown input: {why}"));
            }
        };
        let digest_pinned = |image: &str| {
            image
                .rsplit_once('@')
                .is_some_and(|(_, d)| GateFlowPin::digest_is_sha256(d))
        };
        when(manifest.build.is_some(), "the image is built per run");
        when(
            !digest_pinned(&project.image),
            "the image is named by a tag, not by a digest",
        );
        when(
            manifest.network_rules.iter().any(|n| n != "none"),
            "the steps have a network",
        );
        when(!manifest.environment.is_empty(), "the steps hold secrets");
        when(
            !manifest.mounts.is_empty(),
            "the steps mount a cache that outlives a run",
        );
        when(project.allow_submodules, "the source may name submodules");
        let stamp = build_stamp(&self.build_stamp);
        when(stamp.is_none(), "flowd's own build has no exact commit");
        let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok();
        when(kernel.is_none(), "the kernel release cannot be read");
        let profile = serde_json::to_string(&self.profile_for(&manifest.execution_profile)).ok();
        when(profile.is_none(), "the execution profile cannot be stated");
        let tree = self.tree_of(project, &manifest.source_oid);
        when(tree.is_none(), "the commit's tree cannot be read");
        // The commit is the one field that differs between two commits of one tree.
        let same_for_both = ExecutionManifest {
            source_oid: String::new(),
            candidate: None,
            ..manifest.clone()
        };
        let policy = same_for_both.digest().ok();
        when(policy.is_none(), "the manifest cannot be stated");
        if !unknown.is_empty() {
            return Err(unknown);
        }
        let parts = serde_json::json!({
            "schema": "flowd.reuse-fingerprint.v1",
            "tree": tree,
            "manifest": policy,
            "image": project.image,
            "profile": profile,
            "flowd": stamp,
            "kernel": kernel,
            "arch": std::env::consts::ARCH,
        });
        forge_flowd_protocol::jcs::canonicalize_restricted(&parts)
            .map(|text| forge_flowd_protocol::jcs::digest(&text))
            .map_err(|e| vec![format!("unknown input: {e}")])
    }

    fn tree_of(&self, project: &RegisteredProject, oid: &str) -> Option<String> {
        let clone = self.clone_path(&project.project_id);
        let tree = format!("{oid}^{{tree}}");
        let args = ["-C", clone.to_str()?, "rev-parse", "--verify", &tree];
        let out = forge_git::run_in("git", &args, None);
        out.exit_ok.then(|| out.stdout.trim().to_string())
    }

    fn fingerprint_path(&self, id: OperationId) -> PathBuf {
        let dir = self.durable.storage_dir().join("reuse-fingerprints");
        dir.join(id.to_string())
    }

    /// Record the fingerprint of an attempt before its first step. An attempt with no record is never reused.
    pub(crate) fn record_fingerprint(&self, project: &RegisteredProject, record: &AttemptRecord) {
        if self.reuse_grant(&project.project_id).is_none()
            || !record.manifest.authority_owned_workspace()
        {
            return;
        }
        if let Ok(fingerprint) = self.reuse_fingerprint(project, &record.manifest) {
            let path = self.fingerprint_path(record.execution_id);
            let _ =
                forge_flowd_proto_grpc::durable::types::write_atomic(&path, fingerprint.as_bytes());
        }
    }

    /// Decide one reuse, and sign it when every reason to run is ruled out.
    pub(crate) fn decide_reuse(
        &self,
        request: &ReuseRequest,
    ) -> Result<ReuseAnswer, ProtocolError> {
        let project = self.project(&request.project_id)?;
        let Some(grant) = self.reuse_grant(&request.project_id) else {
            return Err(ProtocolError::PolicyDenied(format!(
                "no check of project {} is reused: flowd's policy.yaml has no `check_reuse` entry for it",
                request.project_id
            )));
        };
        // defeat-anchor: reuse-protected-only
        if self.install_profile() != InstallProfile::Protected {
            return Err(ProtocolError::PolicyDenied(
                "only a protected install signs a reuse receipt, and this one is a developer install".into(),
            ));
        }
        // The project's one slot keeps an attempt's fetches and this one apart.
        self.reserve_slot(&project.project_id, request.execution_id)?;
        let answer = self.decide_reuse_in_slot(project, grant, request);
        self.release_slot(&project.project_id, request.execution_id);
        answer
    }

    fn decide_reuse_in_slot(
        &self,
        project: &RegisteredProject,
        grant: &ReuseGrant,
        request: &ReuseRequest,
    ) -> Result<ReuseAnswer, ProtocolError> {
        let format = self.resolve_source(project, &request.source_oid)?;
        let spec = ExecutionSpec {
            project_id: request.project_id.clone(),
            source_oid: request.source_oid.clone(),
            workflow_version: request.workflow_version.clone(),
            ..ExecutionSpec::default()
        };
        let eligible = project.application.is_none() && spec.workflow_version.is_empty();
        let manifest = self.resolve_manifest(
            project,
            &spec,
            eligible,
            None,
            None,
            &spec.source_oid,
            &format,
        )?;
        let manifest_digest = manifest
            .digest()
            .map_err(|e| ProtocolError::InvalidRequest(e.to_string()))?;
        let rerun = |rerun_because| {
            Ok(ReuseAnswer {
                receipt: None,
                manifest_digest: manifest_digest.clone(),
                rerun_because,
            })
        };
        if project.image.starts_with(forge_sandbox::DOCKERFILE_PREFIX) {
            return rerun(vec!["unknown input: the image is built per run".into()]);
        }
        let steps = &manifest.required_step_ids;
        let unlisted: Vec<String> = steps
            .iter()
            .filter(|s| !grant.steps.contains(s))
            .map(|s| format!("the operator does not list step {s} as reusable"))
            .collect();
        if !unlisted.is_empty() {
            return rerun(unlisted);
        }
        let fingerprint = match self.reuse_fingerprint(project, &manifest) {
            Ok(f) => f,
            Err(unknown) => return rerun(unknown),
        };
        let now = (self.clock)();
        let run = match self.reusable_run(project, grant, steps, &fingerprint, now)? {
            Ok(run) => run,
            Err(why) => return rerun(vec![why]),
        };
        let Some(key) = &self.receipt_key else {
            return rerun(vec!["flowd holds no receipt key".into()]);
        };
        let payload = ReuseReceiptPayload {
            schema: REUSE_RECEIPT_SCHEMA.to_string(),
            algorithm: forge_flowd_protocol::RECEIPT_ALGORITHM.to_string(),
            canon_version: forge_flowd_protocol::jcs::JCS_VERSION,
            issuer: key.issuer().to_string(),
            key_id: key.key_id().to_string(),
            project_id: request.project_id.clone(),
            execution_id: request.execution_id,
            attempt_id: request.execution_id,
            source_oid: manifest.source_oid.clone(),
            object_format: manifest.object_format.clone(),
            manifest_digest: manifest_digest.clone(),
            policy_version: manifest.policy_version.clone(),
            install_profile: self.install_profile(),
            required_step_ids: steps.clone(),
            fingerprint,
            reused: run,
            outcome: REUSED.to_string(),
            created_at: now,
        };
        let message = payload
            .signed_message()
            .map_err(|e| ProtocolError::ExecutionFailed(e.to_string()))?;
        Ok(ReuseAnswer {
            receipt: Some(ReuseReceipt {
                signature: key.sign_bytes(&message),
                payload,
            }),
            manifest_digest,
            rerun_because: Vec::new(),
        })
    }

    /// The newest run of this project with `fingerprint`, when its receipt still stands. The inner error is the
    /// reason to run.
    fn reusable_run(
        &self,
        project: &RegisteredProject,
        grant: &ReuseGrant,
        steps: &[String],
        fingerprint: &str,
        now: u64,
    ) -> Result<Result<ReusedRun, String>, ProtocolError> {
        // A run with no record may be a failure on these very inputs, so it stands in the way of an older pass.
        let recorded =
            |r: &AttemptRecord| std::fs::read_to_string(self.fingerprint_path(r.execution_id)).ok();
        let newest = self
            .durable
            .list_attempts()
            .map_err(|e| ProtocolError::Unavailable(format!("durable store: {e}")))?
            .into_iter()
            // A cancelled run says nothing about the inputs. A failed or a lost one does.
            .filter(|r| r.project_id == project.project_id && r.state() != AttemptState::Cancelled)
            .filter(|r| r.manifest.authority_owned_workspace())
            .map(|r| (recorded(&r), r))
            .filter(|(inputs, _)| inputs.as_deref().is_none_or(|f| f == fingerprint))
            .max_by_key(|(inputs, r)| {
                let passed = r.state() == AttemptState::Succeeded;
                (r.created_at, inputs.is_none(), !passed)
            });
        let Some((inputs, newest)) = newest else {
            return Ok(Err("no run of these inputs is recorded".into()));
        };
        let no = |why: &str| Ok(Err(why.to_string()));
        if inputs.is_none() {
            return no("a later run recorded no inputs, so it may have failed on these");
        }
        if newest.state() != AttemptState::Succeeded {
            return no("the newest run of these inputs did not pass");
        }
        let (Some(receipt), Some(key)) = (&newest.receipt, &self.receipt_key) else {
            return no("the earlier run has no receipt");
        };
        let p = &receipt.payload;
        let signed = receipt.payload.signed_message().is_ok_and(|message| {
            crate::receipt::hex_decode(&receipt.signature).is_ok_and(|signature| {
                crate::receipt::verify_strict(key.public_key_bytes(), &message, &signature).is_ok()
            })
        });
        if p.key_id != key.key_id() || !signed || p.execution_id != newest.execution_id {
            return no("the earlier receipt is not signed by this flowd's key");
        }
        if project.revoked_keys.iter().any(|k| k.key_id == p.key_id) {
            return no("the key of the earlier receipt is revoked");
        }
        if let Some(why) = obstacles(p, &project.project_id, steps).first() {
            return no(why);
        }
        // The fingerprint again, from what the receipt signed and not from the record beside it.
        let manifest = receipt
            .manifest
            .as_ref()
            .filter(|m| m.source_oid == p.source_oid)
            .filter(|m| m.digest().is_ok_and(|d| d == p.manifest_digest));
        if manifest.map(|m| self.reuse_fingerprint(project, m)) != Some(Ok(fingerprint.to_string()))
        {
            return no("the earlier receipt covers other inputs");
        }
        let max_age = grant.max_age_hours * 3600;
        if p.finished_at > now || now - p.finished_at > max_age {
            return no("the earlier run is too old, or is dated in the future");
        }
        let Ok(receipt_digest) = p.digest() else {
            return no("the earlier receipt has no digest");
        };
        Ok(Ok(ReusedRun {
            receipt_digest,
            key_id: p.key_id.clone(),
            execution_id: p.execution_id,
            attempt_id: p.attempt_id,
            source_oid: p.source_oid.clone(),
            manifest_digest: p.manifest_digest.clone(),
            finished_at: p.finished_at,
        }))
    }
}
