//! Letting an earlier result stand for a run (`flowd-reuse-receipt`). Built, and off.
//!
//! Plan: flowd-reuse-receipt (forge plan §4.6; chapter 7 of `docs/technical/agentic-development`).
//! Intent: a check that was not run again is still backed by a protected signature, and never by a guess.
//! Approach: three locks, each a named refusal.
//!
//! 1. **The record.** `mode: enforce` loads only when the `check_reuse` entry holds an `owner_approval`. It names the
//!    project, the steps, the date, who approved, where the decision is written down, and the sample: its first and
//!    last second and the comparisons of each step ([`check_approval`]).
//! 2. **The log.** flowd then reads its own shadow log. For every step the log must show exactly the comparisons
//!    the record names, at least [`MIN_SAMPLE_SECS`] apart from first to last, with no miss since the sample began
//!    ([`admit_enforcement`]). A miss the operator cleared is still a miss here. An unreadable record refuses. So does a
//!    predicted reuse with no recorded result, unless flowd's own attempt record shows that the step never started or
//!    exited with 0 ([`unresolved`]).
//! 3. **The request.** Each request checks every precondition of chapter 7 again for every required step. One
//!    unknown runs the whole gate. Only a protected install signs, and it signs a `flowd.reuse-receipt.v1` that
//!    names the source run and the fingerprint.
//!
//! No approval record exists, so nothing can turn this on today. The approval is the owner's own act. flowd cannot
//! tell who typed it, so the record is a statement by whoever may edit `policy.yaml`. Do not add an example of one.
//!
//! How chapter 7's preconditions are met: both commits have one identical tree, so no merge edit, no own commit and
//! no global input can differ. The fingerprint covers the tree, the manifest, the image digest, the execution
//! profile, flowd's own build and the kernel. A run with no recorded inputs, an unclean run and a degraded run are
//! refused as sources. An open or unseen flake audit runs the step. Repository-wide aggregate checks always run in
//! that chapter, so an operator must not list one, and a gate that holds one is never reused whole.
//!
//! Status: implemented, compile only, untested (Hero Pass mode). A reuse covers a whole request or nothing. Running
//! some steps and reusing others needs a receipt that states both, and none exists. Platform
//! takes this receipt only for a project whose configuration says where the owner decided it, and never to land
//! (`platform/src/ci_receipt.rs`). Any other verifier refuses it.

use crate::check_reuse::{newest_json, ReuseGrant, ReuseMode, ShadowRecord, ENFORCE_REFUSED};
use crate::execution::AttemptEngine;
use forge_flowd_protocol::forge_host::{
    ReuseAnswer, ReuseReceipt, ReuseReceiptPayload, ReuseRequest, REUSED, REUSE_RECEIPT_SCHEMA,
};
use forge_flowd_protocol::{
    AttemptRecord, ExecutionSpec, GateFlowPin, InstallProfile, OperationId, ProtocolError,
    RegisteredProject,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const DAY: u64 = 24 * 3600;

/// "At least two weeks" (`docs/engineering-strategy.md`, "Enforce stays off").
pub const MIN_SAMPLE_SECS: u64 = 14 * DAY;

/// The owner's approval of enforcement, as the operator's policy records it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerApproval {
    pub project_id: String,
    pub steps: Vec<String>,
    pub approved_by: String,
    /// `YYYY-MM-DD`, UTC.
    pub approved_on: String,
    /// Where the owner's decision is written down.
    pub decision: String,
    pub sample: ApprovedSample,
}

/// The shadow sample the owner read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedSample {
    /// Unix seconds.
    pub from: u64,
    pub to: u64,
    /// For each step, how often a predicted reuse was compared with a real result.
    pub comparisons: BTreeMap<String, u64>,
}

/// One project whose enforcement passed the record and the log. Only [`admit_enforcement`] makes one.
#[derive(Debug, Clone)]
pub struct EnforcedProject {
    project_id: String,
    sample_from: u64,
}

/// The record alone. What the shadow log says is [`admit_enforcement`]'s work.
pub(crate) fn check_approval(grant: &ReuseGrant, now: u64) -> Result<(), String> {
    let refuse = |why: String| Err(format!("{ENFORCE_REFUSED}. {why}"));
    let Some(approval) = &grant.owner_approval else {
        return refuse("The entry holds no `owner_approval`".into());
    };
    if approval.project_id != grant.project_id {
        return refuse("The `owner_approval` names another project".into());
    }
    let sorted = |steps: &[String]| {
        let mut steps = steps.to_vec();
        steps.sort();
        steps
    };
    let steps = sorted(&grant.steps);
    if steps.windows(2).any(|w| w[0] == w[1]) || sorted(&approval.steps) != steps {
        return refuse(
            "The `owner_approval` must name exactly the entry's steps, each one once".into(),
        );
    }
    if approval.approved_by.trim().is_empty() || approval.decision.trim().is_empty() {
        return refuse("The `owner_approval` must say who approved and where it is written".into());
    }
    let day = Some(&approval.approved_on)
        .filter(|d| d.len() == 10 && d.is_ascii())
        .filter(|d| ("01"..="12").contains(&&d[5..7]) && ("01"..="31").contains(&&d[8..]))
        .and_then(|d| crate::policy::parse_rfc3339_to_unix(&format!("{d}T00:00:00Z")).ok());
    let Some(day) = day else {
        return refuse("`approved_on` is not a date (YYYY-MM-DD)".into());
    };
    let sample = &approval.sample;
    if day > now || sample.to > now {
        return refuse("The `owner_approval` is dated in the future".into());
    }
    if day + DAY <= sample.to {
        return refuse("The approval is older than the sample it names".into());
    }
    if sample.to.saturating_sub(sample.from) < MIN_SAMPLE_SECS {
        return refuse("The approved sample is shorter than 14 days".into());
    }
    let compared: Vec<String> = sample.comparisons.keys().cloned().collect();
    if compared != steps || sample.comparisons.values().any(|n| *n < 2) {
        return refuse("The approved sample must hold comparisons for every step".into());
    }
    Ok(())
}

/// Admit every `mode: enforce` entry, or refuse the start by name. `storage_dir` holds this flowd's shadow log, and
/// `attempt` reads its durable record of an attempt.
pub fn admit_enforcement(
    grants: &[ReuseGrant],
    storage_dir: &Path,
    attempt: &dyn Fn(OperationId) -> Option<AttemptRecord>,
    profile: InstallProfile,
    now: u64,
) -> Result<Vec<EnforcedProject>, String> {
    let mut admitted = Vec::new();
    for grant in grants.iter().filter(|g| g.mode == ReuseMode::Enforce) {
        let id = &grant.project_id;
        let refuse = |why: String| format!("check_reuse for project {id}: {why}");
        check_approval(grant, now).map_err(refuse)?;
        if profile != InstallProfile::Protected {
            return Err(refuse(format!(
                "{ENFORCE_REFUSED}. Only a protected install signs a reuse receipt, and this install is {profile}"
            )));
        }
        let Some(approval) = &grant.owner_approval else {
            return Err(refuse(ENFORCE_REFUSED.into()));
        };
        check_log(approval, storage_dir, attempt)
            .map_err(|why| refuse(format!("{ENFORCE_REFUSED}. {why}")))?;
        admitted.push(EnforcedProject {
            project_id: id.clone(),
            sample_from: approval.sample.from,
        });
    }
    Ok(admitted)
}

/// Whether the shadow log shows the approved sample, with no miss since it began.
fn check_log(
    approval: &OwnerApproval,
    storage_dir: &Path,
    attempt: &dyn Fn(OperationId) -> Option<AttemptRecord>,
) -> Result<(), String> {
    let project_id = &approval.project_id;
    let sample = &approval.sample;
    for step in &approval.steps {
        if let Some(miss) = miss_since(storage_dir, project_id, step, sample.from) {
            return Err(miss);
        }
    }
    let dir = storage_dir.join("reuse-shadow");
    let files = newest_json(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // For each step: how many comparisons, the first and the last.
    let mut seen: BTreeMap<&str, (u64, u64, u64)> = BTreeMap::new();
    for path in files {
        // A record nobody can read may hold a miss.
        let record: ShadowRecord = std::fs::read(&path)
            .map_err(|e| e.to_string())
            .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()))
            .map_err(|e| format!("The shadow record {} is unreadable: {e}", path.display()))?;
        if &record.project_id != project_id || record.decided_at < sample.from {
            continue;
        }
        if record.schema != crate::check_reuse::SHADOW_SCHEMA {
            return Err(format!(
                "The shadow record {} has another schema",
                path.display()
            ));
        }
        for step in &record.steps {
            let Some(name) = approval.steps.iter().find(|s| **s == step.step_id) else {
                continue;
            };
            if step.miss || step.would_reuse.is_some() && step.passed == Some(false) {
                return Err(format!(
                    "Step {name} has a miss in execution {}",
                    record.execution_id
                ));
            }
            if step.would_reuse.is_some() && step.passed.is_none() {
                let attempt = attempt(record.execution_id);
                // An attempt a restart cut off settles after this check, and a miss it then records stops the reuse.
                let open = attempt.as_ref().is_some_and(|a| !a.state().is_terminal());
                if record.decided_at > sample.to && open {
                    continue;
                }
                if let Some(why) = unresolved(attempt.as_ref(), name) {
                    return Err(format!(
                        "A reuse of step {name} was predicted for execution {}, and no result is recorded: {why}. \
                         It may have been a miss. With `mode: shadow` flowd starts",
                        record.execution_id
                    ));
                }
            }
            if record.decided_at > sample.to
                || step.would_reuse.is_none()
                || step.passed != Some(true)
            {
                continue;
            }
            let at = record.decided_at;
            let entry = seen.entry(name).or_insert((0, at, at));
            *entry = (entry.0 + 1, entry.1.min(at), entry.2.max(at));
        }
    }
    for (step, approved) in &sample.comparisons {
        let (count, first, last) = seen.get(step.as_str()).copied().unwrap_or_default();
        if count != *approved {
            return Err(format!(
                "The approval names {approved} comparisons of step {step}, and the shadow log shows {count}"
            ));
        }
        if last - first < MIN_SAMPLE_SECS {
            return Err(format!(
                "The comparisons of step {step} span {} days, and 14 are needed",
                (last - first) / DAY
            ));
        }
    }
    Ok(())
}

/// Why a predicted step with no result in the shadow log may have failed. `None` when flowd's own record of the attempt
/// shows that the step never started, or that it exited with 0.
fn unresolved(attempt: Option<&AttemptRecord>, step: &str) -> Option<String> {
    let Some(attempt) = attempt else {
        return Some("flowd holds no record of the attempt".into());
    };
    if !attempt.state().is_terminal() {
        return Some(format!("the attempt is {}", attempt.state()));
    }
    let Some(ran) = attempt.steps.iter().find(|s| s.step_id == step) else {
        return Some("the attempt names no such step".into());
    };
    if ran.started_at.is_none() || ran.exit_code == Some(0) {
        return None;
    }
    Some(match ran.exit_code {
        Some(code) => format!("the step exited with {code}"),
        None => "the step started, and its outcome is lost".into(),
    })
}

/// The folder of one step's misses. Neither id is a safe path component, so a digest names it.
pub(crate) fn misses_dir(storage_dir: &Path, project_id: &str, step: &str) -> PathBuf {
    let digest = GateFlowPin::digest_of(format!("{project_id}\0{step}").as_bytes());
    let dir = storage_dir.join("reuse-misses");
    dir.join(digest.trim_start_matches("sha256:"))
}

/// A miss of `step` at or after `since`, cleared or not. One with no readable time counts.
fn miss_since(storage_dir: &Path, project_id: &str, step: &str, since: u64) -> Option<String> {
    let unread = |e: std::io::Error| Some(format!("The misses of step {step} are unreadable: {e}"));
    let entries = match std::fs::read_dir(misses_dir(storage_dir, project_id, step)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return unread(e),
    };
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(e) => return unread(e),
        };
        let at = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|miss| miss["missed_at"].as_u64());
        if at.is_none_or(|at| at >= since) {
            return Some(format!(
                "Step {step} has a miss since the approved sample began: {}",
                path.display()
            ));
        }
    }
    None
}

/// What the operator's flake audit file says of one step.
pub(crate) enum FlakeAudit {
    NoneOpen,
    Open,
    /// Why flowd cannot tell. The step runs.
    Unknown(String),
}

/// The oldest an audit file may be. An audit opened since then is not seen. (Deduced: canon names no age.)
const MAX_AUDIT_AGE_SECS: u64 = 3600;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FlakeAudits {
    schema: String,
    project_id: String,
    as_of: u64,
    /// True for an open audit. A step that is not named is unknown.
    steps: BTreeMap<String, bool>,
}

/// Read `grant.flake_audits`. Open audits live in the plan store, which flowd does not read, and nothing writes this
/// file today (`ci-flake-audit-and-recheck-log`). So every answer is unknown until an operator supplies one.
pub(crate) fn flake_audit(grant: &ReuseGrant, step: &str, now: u64) -> FlakeAudit {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let unknown = |why: String| {
        FlakeAudit::Unknown(format!(
            "unknown: flowd cannot see whether this step has an open flake audit ({why})"
        ))
    };
    let Some(path) = &grant.flake_audits else {
        return unknown("policy.yaml names no `flake_audits` file".into());
    };
    let read = || -> Result<FlakeAudits, String> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        let own = crate::secret_delivery::authority_identity().uid;
        if !meta.is_file() || meta.mode() & 0o022 != 0 || ![0, own].contains(&meta.uid()) {
            return Err("the file is not a plain file only root or flowd can write".into());
        }
        serde_json::from_reader(std::io::BufReader::new(file)).map_err(|e| e.to_string())
    };
    let audits = match read() {
        Ok(audits) => audits,
        Err(e) => return unknown(format!("{}: {e}", path.display())),
    };
    if audits.schema != "flowd.flake-audits.v1" || audits.project_id != grant.project_id {
        return unknown("the file has another schema or names another project".into());
    }
    if audits.as_of > now || now - audits.as_of > MAX_AUDIT_AGE_SECS {
        return unknown("the file is too old, or is dated in the future".into());
    }
    match audits.steps.get(step) {
        Some(true) => FlakeAudit::Open,
        Some(false) => FlakeAudit::NoneOpen,
        None => unknown("the file does not name this step".into()),
    }
}

impl AttemptEngine {
    /// Take what [`admit_enforcement`] admitted. Without it every request is refused.
    pub fn with_reuse_enforcement(mut self, admitted: Vec<EnforcedProject>) -> Self {
        self.reuse_enforced = admitted;
        self
    }

    /// Decide one reuse, and sign it only when no required step has a reason to run.
    pub(crate) fn decide_reuse(
        &self,
        request: &ReuseRequest,
    ) -> Result<ReuseAnswer, ProtocolError> {
        let project = self.project(&request.project_id)?;
        let denied = |why: &str| Err(ProtocolError::PolicyDenied(why.to_string()));
        let grant = self
            .reuse_grant(&request.project_id)
            .filter(|g| g.mode == ReuseMode::Enforce);
        let admitted = self
            .reuse_enforced
            .iter()
            .find(|e| e.project_id == request.project_id);
        let (Some(grant), Some(admitted)) = (grant, admitted) else {
            return denied(ENFORCE_REFUSED);
        };
        // defeat-anchor: reuse-protected-only
        if self.install_profile != InstallProfile::Protected {
            return denied("only a protected install signs a reuse receipt");
        }
        // The project's one slot keeps an attempt's fetches and this one apart.
        self.reserve_slot(&project.project_id, request.execution_id)?;
        let answer = self.decide_reuse_in_slot(project, &grant, admitted, request);
        self.release_slot(&project.project_id, request.execution_id);
        answer
    }

    fn decide_reuse_in_slot(
        &self,
        project: &RegisteredProject,
        grant: &ReuseGrant,
        admitted: &EnforcedProject,
        request: &ReuseRequest,
    ) -> Result<ReuseAnswer, ProtocolError> {
        let format = self.resolve_source(project, &request.source_oid)?;
        let spec = ExecutionSpec {
            project_id: request.project_id.clone(),
            source_oid: request.source_oid.clone(),
            workflow_version: request.workflow_version.clone(),
            ..ExecutionSpec::default()
        };
        let pinned_gate = project.application.is_none() && spec.workflow_version.is_empty();
        let oid = &spec.source_oid;
        let manifest =
            self.resolve_manifest(project, &spec, pinned_gate, None, None, oid, &format)?;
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
        if !pinned_gate {
            return rerun(vec!["only the project's pinned gate is reused".into()]);
        }
        // No image is built here, so the fingerprint alone would not see this.
        if project.image.starts_with(forge_sandbox::DOCKERFILE_PREFIX) {
            return rerun(vec!["unknown input: the image is built per run".into()]);
        }
        let steps = &manifest.required_step_ids;
        let fingerprint = match self.reuse_fingerprint(project, &manifest) {
            Ok(fingerprint) => fingerprint,
            Err(unknown) => return rerun(unknown),
        };
        let now = (self.clock)();
        let own = request.execution_id;
        let run = match self.reusable_run(project, grant, own, steps, &fingerprint, now)? {
            Ok(run) => run,
            Err(why) => return rerun(vec![why]),
        };
        let store = self.durable.storage_dir();
        let mut because = Vec::new();
        for step in steps {
            let mut reasons = self.step_obstacles(grant, step);
            reasons.extend(miss_since(
                store,
                &project.project_id,
                step,
                admitted.sample_from,
            ));
            match flake_audit(grant, step, now) {
                FlakeAudit::NoneOpen => {}
                FlakeAudit::Open => reasons.push(crate::check_reuse::FLAKE_AUDIT_OPEN.into()),
                FlakeAudit::Unknown(why) => reasons.push(why),
            }
            because.extend(reasons.into_iter().map(|why| format!("{step}: {why}")));
        }
        if steps.is_empty() {
            because.push("the gate names no step".into());
        }
        if !because.is_empty() {
            return rerun(because);
        }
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
            execution_id: own,
            attempt_id: own,
            source_oid: manifest.source_oid.clone(),
            object_format: manifest.object_format.clone(),
            manifest_digest: manifest_digest.clone(),
            policy_version: manifest.policy_version.clone(),
            install_profile: self.install_profile,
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
}
