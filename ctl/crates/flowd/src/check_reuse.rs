//! What a reuse of an earlier check would have done, in shadow (`flowd-reuse-receipt`).
//!
//! Off unless the operator's `policy.yaml` names the project, the mode, the steps and an age:
//!
//! ```yaml
//! check_reuse:
//!   - project_id: acme
//!     mode: shadow
//!     steps: [lint, test]
//!     max_age_hours: 24
//!     cleared_misses: []
//! ```
//!
//! In shadow every step runs. Before the first one, flowd records for each step whether an earlier
//! result would have stood for it, and why not. When the step ends, its real result is written beside that. A step
//! that failed where a reuse was predicted is a miss. A miss stops predictions for that step until the operator
//! lists its execution id under `cleared_misses`. No receipt is issued from any of this.
//!
//! `ReadReusePredictions` reads the newest records back. The files are the sample an owner decides on:
//! `reuse-shadow/<execution>.json` holds one record per run, and `reuse-misses/` holds every miss.
//!
//! The operator's list is needed and is not enough. Listing a step says that its result depends on the source tree
//! and on nothing flowd cannot see. The shadow sample is what tests that statement. Only steps of the pinned gate
//! are covered, because a registered workflow could give any step a listed name.
//!
//! `mode: enforce` lets an earlier result stand. It is built and off: see [`crate::reuse_enforce`]. An attempt that
//! begins runs every step in that mode too, and is still compared.
//!
//! `flake_audits` may name a file that says which steps have an open flake audit. Without it flowd cannot tell.
//!
//! `registered_workflows: true` also predicts for runs of a registered workflow version, step by step, from the
//! `inputs:` each step declares in its flow file ([`crate::check_reuse_inputs`]). `steps` may then be empty. Such a
//! prediction is a log only: `mode: enforce` never reads it. `hosted_projects.check_reuse` does the same for every
//! project the hosted rule admits ([`crate::hosted_projects`]).

use crate::execution::AttemptEngine;
use crate::reuse_enforce::{flake_audit, FlakeAudit};
use forge_flowd_proto_grpc::durable::types::write_atomic;
use forge_flowd_protocol::forge_host::{
    obstacles, PredictedCheck, PredictedRun, ReusePredictions, ReusedRun, REUSE_PREDICTIONS_SCHEMA,
};
use forge_flowd_protocol::{
    AttemptRecord, AttemptState, ExecutionManifest, GateFlowPin, OperationId, ProtocolError,
    RegisteredProject,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The refusal of every request to let a reuse stand for a run, unless enforcement was admitted at load.
pub const ENFORCE_REFUSED: &str = "reuse_enforcement_not_approved: a reuse stays in shadow and proves nothing. Turning \
     it on needs an owner decision after a same-candidate shadow sample of at least two weeks with zero misses \
     (docs/engineering-strategy.md, \"Enforce stays off\")";

pub(crate) const FLAKE_AUDIT_OPEN: &str = "this step has an open flake audit";

/// The schema of [`ShadowRecord`].
pub(crate) const SHADOW_SCHEMA: &str = "flowd.reuse-shadow.v1";

/// The most runs one read of the predictions names.
pub const MAX_READ: usize = 100;

/// The longest age an operator may allow.
pub const MAX_AGE_HOURS: u64 = 24 * 30;

/// One `check_reuse:` entry of `policy.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReuseGrant {
    pub project_id: String,
    pub mode: ReuseMode,
    pub steps: Vec<String>,
    pub max_age_hours: u64,
    /// The misses the operator has cleared, by the execution id each one names.
    #[serde(default)]
    pub cleared_misses: Vec<String>,
    /// A file that names the open flake audits of this project ([`crate::reuse_enforce`]).
    #[serde(default)]
    pub flake_audits: Option<PathBuf>,
    /// The owner's approval of `mode: enforce`. None exists.
    #[serde(default)]
    pub owner_approval: Option<crate::reuse_enforce::OwnerApproval>,
    /// Also predict, in shadow, for each step of a run of a registered workflow version, from the inputs the step
    /// declares ([`crate::check_reuse_inputs`]). Off by default. No approval covers such a prediction.
    #[serde(default)]
    pub registered_workflows: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReuseMode {
    Shadow,
    /// Refused at load without the owner's approval and a clean log ([`crate::reuse_enforce`]).
    Enforce,
}

/// What flowd predicted for one attempt, and what then happened. A log, never evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowRecord {
    pub schema: String,
    pub mode: String,
    pub execution_id: OperationId,
    pub project_id: String,
    pub source_oid: String,
    /// `None` when some input is unknown.
    pub fingerprint: Option<String>,
    pub decided_at: u64,
    pub steps: Vec<ShadowStep>,
    /// The registered workflow version of the run. Empty for the pinned gate.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workflow_version: String,
    /// The digest of everything of the run that two commits share ([`crate::check_reuse_inputs`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// Inputs of the run that are named and not pinned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_pinned: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowStep {
    pub step_id: String,
    /// Always `run`.
    pub decision: String,
    /// Why it runs. An unseen flake audit is always one reason.
    pub because: Vec<String>,
    /// The run whose result would have stood, when the unseen flake audit is the only reason against it. This is
    /// what the real result is compared with.
    pub would_reuse: Option<ReusedRun>,
    /// The real result. `None` while the step has reached no verdict.
    pub passed: Option<bool>,
    /// A reuse was predicted and the step failed.
    pub miss: bool,
    /// The prediction from the step's declared inputs, for a run of a registered workflow version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<forge_flowd_protocol::forge_host::InputPrediction>,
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
        if grant.mode == ReuseMode::Enforce {
            crate::reuse_enforce::check_approval(grant, crate::config::unix_now())
                .or_else(|why| refuse(&why))?;
        }
        if grant.steps.is_empty() && !grant.registered_workflows {
            return refuse("`steps` names no step");
        }
        if !(1..=MAX_AGE_HOURS).contains(&grant.max_age_hours) {
            return refuse("`max_age_hours` must be from 1 to 720");
        }
    }
    Ok(())
}

/// The `.json` files of `dir`, newest first. No folder is no file. An unfinished write has another ending.
pub(crate) fn newest_json(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "json") {
            files.push((entry.metadata()?.modified()?, path));
        }
    }
    files.sort_by(|a, b| b.cmp(a));
    Ok(files.into_iter().map(|(_, path)| path).collect())
}

/// The build stamp of this daemon, or why it names no exact build.
fn build_stamp(stamp: &str) -> Option<&str> {
    let exact = stamp.len() >= 7 && stamp.bytes().all(|b| b.is_ascii_hexdigit());
    exact.then_some(stamp)
}

impl AttemptEngine {
    /// The operator's entry for `project_id`, or the one `hosted_projects.check_reuse` stands for.
    pub(crate) fn reuse_grant(&self, project_id: &str) -> Option<ReuseGrant> {
        let named = self
            .reuse_grants
            .iter()
            .find(|g| g.project_id == project_id);
        named
            .cloned()
            .or_else(|| self.hosted_reuse_grant(project_id))
    }

    /// The fingerprint of everything a step of `manifest` can depend on, or the inputs flowd cannot state.
    pub(crate) fn reuse_fingerprint(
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

    fn shadow_path(&self, id: OperationId) -> PathBuf {
        let dir = self.durable.storage_dir().join("reuse-shadow");
        dir.join(format!("{id}.json"))
    }

    fn misses_dir(&self, project_id: &str, step: &str) -> PathBuf {
        crate::reuse_enforce::misses_dir(self.durable.storage_dir(), project_id, step)
    }

    /// What this step's own entry and misses say against a reuse.
    pub(crate) fn step_obstacles(&self, grant: &ReuseGrant, step: &str) -> Vec<String> {
        let unlisted = !grant.steps.iter().any(|s| s == step);
        let unlisted =
            unlisted.then(|| "the operator does not list this step as reusable".to_string());
        unlisted
            .into_iter()
            .chain(self.open_miss(grant, step))
            .collect()
    }

    /// The first miss of `step` the operator has not cleared. An unreadable folder counts as one.
    fn open_miss(&self, grant: &ReuseGrant, step: &str) -> Option<String> {
        let entries = match std::fs::read_dir(self.misses_dir(&grant.project_id, step)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => return Some(format!("the misses of this step cannot be read: {e}")),
        };
        for entry in entries {
            let name = match entry {
                Ok(entry) => entry.file_name().to_string_lossy().into_owned(),
                Err(e) => return Some(format!("the misses of this step cannot be read: {e}")),
            };
            // An unfinished write is no miss of its own, and its attempt still names itself here.
            let id = name.trim_end_matches(".json");
            if !grant.cleared_misses.iter().any(|c| c == id) {
                return Some(format!(
                    "disabled by the miss of execution {id}, until the operator clears it"
                ));
            }
        }
        None
    }

    /// Record an attempt's inputs and predictions before its first step. Every step still runs, and a failure
    /// here changes no run. An attempt with no recorded inputs is never the source of a reuse.
    pub(crate) fn shadow_begin(&self, project: &RegisteredProject, record: &AttemptRecord) {
        let Some(grant) = self.reuse_grant(&project.project_id) else {
            return;
        };
        let grant = &grant;
        if !record.manifest.gate_eligible {
            // A run of a registered version is predicted step by step, from declared inputs, when the entry says so.
            if grant.registered_workflows && !record.manifest.workflow_version.is_empty() {
                self.shadow_begin_registered(project, grant, record);
            }
            return;
        }
        let now = (self.clock)();
        let required = &record.manifest.required_step_ids;
        let inputs = self.reuse_fingerprint(project, &record.manifest);
        let run = match &inputs {
            Err(unknown) => Err(unknown.clone()),
            Ok(fingerprint) => {
                let path = self.fingerprint_path(record.execution_id);
                if let Err(e) = write_atomic(&path, fingerprint.as_bytes()) {
                    eprintln!("flowd: warning: reuse shadow: {}: {e}", path.display());
                }
                let own = record.execution_id;
                self.reusable_run(project, grant, own, required, fingerprint, now)
                    .unwrap_or_else(|e| Err(e.to_string()))
                    .map_err(|why| vec![why])
            }
        };
        let steps = required
            .iter()
            .map(|step| {
                let mut because = run.as_ref().err().cloned().unwrap_or_default();
                because.extend(self.step_obstacles(grant, step));
                let audit = flake_audit(grant, step, now);
                if matches!(audit, FlakeAudit::Open) {
                    because.push(FLAKE_AUDIT_OPEN.to_string());
                }
                let would_reuse = because.is_empty().then(|| run.clone().ok()).flatten();
                if let FlakeAudit::Unknown(why) = audit {
                    because.push(why);
                }
                ShadowStep {
                    step_id: step.clone(),
                    decision: "run".to_string(),
                    because,
                    would_reuse,
                    passed: None,
                    miss: false,
                    inputs: None,
                }
            })
            .collect();
        self.save_shadow(&ShadowRecord {
            schema: SHADOW_SCHEMA.to_string(),
            mode: "shadow".to_string(),
            execution_id: record.execution_id,
            project_id: project.project_id.clone(),
            source_oid: record.manifest.source_oid.clone(),
            fingerprint: inputs.ok(),
            decided_at: now,
            steps,
            workflow_version: String::new(),
            environment: None,
            not_pinned: Vec::new(),
        });
    }

    pub(crate) fn save_shadow(&self, shadow: &ShadowRecord) {
        let path = self.shadow_path(shadow.execution_id);
        let written = serde_json::to_vec_pretty(shadow)
            .map_err(|e| e.to_string())
            .and_then(|bytes| write_atomic(&path, &bytes).map_err(|e| e.to_string()));
        if let Err(e) = written {
            eprintln!("flowd: warning: reuse shadow: {}: {e}", path.display());
        }
    }

    /// Write a step's real result beside what was predicted for it. A miss is on disk before the record says so.
    pub(crate) fn shadow_end(&self, execution_id: OperationId, step: &str, passed: bool) {
        let Ok(bytes) = std::fs::read(self.shadow_path(execution_id)) else {
            return;
        };
        let Ok(mut shadow) = serde_json::from_slice::<ShadowRecord>(&bytes) else {
            eprintln!("flowd: warning: reuse shadow: the record of {execution_id} is unreadable");
            return;
        };
        let Some(at) = shadow.steps.iter().position(|s| s.step_id == step) else {
            return;
        };
        // A step of a registered version: what it read, how long it ran, and whether its prediction held.
        let mut by_inputs = shadow.steps[at].inputs.take();
        let input_miss = by_inputs
            .as_mut()
            .is_some_and(|inputs| self.shadow_end_registered(&shadow, step, passed, inputs));
        let entry = &mut shadow.steps[at];
        entry.inputs = by_inputs;
        entry.passed = Some(passed);
        entry.miss = !passed && (entry.would_reuse.is_some() || input_miss);
        if entry.miss {
            let dir = self.misses_dir(&shadow.project_id, step);
            let miss = serde_json::json!({
                "project_id": shadow.project_id,
                "step_id": step,
                "execution_id": execution_id,
                "missed_at": (self.clock)(),
                "would_reuse": entry.would_reuse,
                "fingerprint": shadow.fingerprint,
                "by_declared_inputs": entry.inputs,
            });
            let path = dir.join(format!("{execution_id}.json"));
            if let Err(e) = write_atomic(&path, miss.to_string().as_bytes()) {
                eprintln!("flowd: warning: reuse shadow: {}: {e}", path.display());
            }
            eprintln!(
                "flowd: reuse shadow: miss: step {step} failed in execution {execution_id}, where a reuse was \
                 predicted"
            );
        }
        self.save_shadow(&shadow);
    }

    /// The newest [`MAX_READ`] runs with a prediction. A project with no `check_reuse` entry has none, and is
    /// refused rather than answered with an empty list.
    pub(crate) fn shadow_predictions(
        &self,
        project_id: &str,
    ) -> Result<ReusePredictions, ProtocolError> {
        self.project(project_id)?;
        let Some(grant) = self.reuse_grant(project_id) else {
            return Err(ProtocolError::PolicyDenied(format!(
                "no reuse is predicted for project {project_id}: flowd's policy.yaml has no `check_reuse` entry for it"
            )));
        };
        let grant = &grant;
        let shadow = grant.mode == ReuseMode::Shadow;
        let dir = self.durable.storage_dir().join("reuse-shadow");
        let files = newest_json(&dir)
            .map_err(|e| ProtocolError::Unavailable(format!("{}: {e}", dir.display())))?;
        let mut runs = Vec::new();
        let (mut more, mut unreadable) = (false, 0);
        for path in files {
            let read = std::fs::read(&path).ok();
            let Some(record) =
                read.and_then(|bytes| serde_json::from_slice::<ShadowRecord>(&bytes).ok())
            else {
                unreadable += 1;
                continue;
            };
            if record.project_id != project_id {
                continue;
            }
            if runs.len() == MAX_READ {
                more = true;
                break;
            }
            let checks = record.steps.into_iter().map(|step| PredictedCheck {
                step_id: step.step_id,
                decision: step.decision,
                because: step.because,
                would_reuse: step.would_reuse,
                passed: step.passed,
                miss: step.miss,
                inputs: step.inputs,
            });
            runs.push(PredictedRun {
                execution_id: record.execution_id,
                source_oid: record.source_oid,
                fingerprint: record.fingerprint,
                decided_at: record.decided_at,
                checks: checks.collect(),
                workflow_version: record.workflow_version,
                not_pinned: record.not_pinned,
            });
        }
        Ok(ReusePredictions {
            schema: REUSE_PREDICTIONS_SCHEMA.to_string(),
            project_id: project_id.to_string(),
            mode: if shadow { "shadow" } else { "enforce" }.to_string(),
            every_check_still_runs: shadow,
            runs,
            more,
            unreadable,
            approval: Some(self.approval_state(grant, !shadow)),
        })
    }

    /// The newest run of this project with `fingerprint`, when its receipt still stands. The inner error is the
    /// reason to run.
    pub(crate) fn reusable_run(
        &self,
        project: &RegisteredProject,
        grant: &ReuseGrant,
        own: OperationId,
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
            .filter(|r| r.execution_id != own)
            // A cancelled run says nothing about the inputs. A failed or a lost one does.
            .filter(|r| r.project_id == project.project_id && r.state() != AttemptState::Cancelled)
            .filter(|r| r.manifest.gate_eligible)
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
        if newest.degraded {
            return no("the newest run of these inputs had an uncertain runtime");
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
