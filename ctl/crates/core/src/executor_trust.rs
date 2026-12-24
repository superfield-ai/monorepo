//! Which executors the merge gate trusts, and what the fleet has heard of it
//! (`executor-trust-receipts`).
//!
//! Pairing a node for plan sync gives it write access to the shared plan
//! store, which includes CI result files. Before this module a result from
//! any paired node counted exactly like one from a protected executor. Two
//! records in the plan repo change that, and both are optional:
//!
//! - `executor-trust/policy.yaml` ([`TrustPolicy`]): the project's merge
//!   policy naming the executor receipt keys (and the execution profiles each
//!   may attest) the gate trusts, plus revoked keys and a `generation` that
//!   rises by one on every change. With no policy file the gate behaves
//!   exactly as before, so single-node CI and old plan stores are untouched.
//!   With one, a green CI result must carry an execution receipt that
//!   [`verify`] accepts, bound to the feature's branch commit.
//! - `executor-trust/fleet/<node>.yaml` ([`FleetEntry`]): the administrative
//!   inventory of which receipt authorities a node enrolled and which policy
//!   generation it acknowledged. [`coverage`] folds it against the roster.
//!   A roster node with no entry is `unknown`: coverage is incomplete. It is
//!   never reported as revoked, because revocation is a fact about a key in
//!   the policy, not an inference from silence.
//!
//! Receipts travel inside `StepResultFile::receipt`, which git result sync
//! already carries byte-for-byte; verification happens here, where the gate
//! consumes them, never at the sync that moved them.

use std::path::Path;

use forge_flowd_protocol::{ExecutionReceipt, InstallProfile, RevokedKey, TrustedExecutor};
use serde::{Deserialize, Serialize};

use crate::job_evidence_gate::JobEvidencePolicy;
use crate::plan::yaml;

/// Merge-gate reason for job evidence that fails the policy; the text naming
/// the schema and the failing job is [`job_evidence_refusals`].
pub const JOB_EVIDENCE_REFUSED: &str = "executor-job-evidence-refused";

/// Directory inside the plan store holding the policy and the fleet inventory.
pub const TRUST_DIR: &str = "executor-trust";
const POLICY_FILE: &str = "policy.yaml";
const FLEET_DIR: &str = "fleet";

/// The project's merge-policy statement of trusted executors.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TrustPolicy {
    /// Project id every accepted receipt must be bound to.
    pub project_id: String,
    /// Starts at 1, raised by one on every change to the lists below.
    pub generation: u64,
    #[serde(default)]
    pub executors: Vec<TrustedExecutor>,
    #[serde(default)]
    pub revoked: Vec<RevokedKey>,
    /// The policy revision every accepted receipt must name. Empty means the
    /// project does not bind receipts to a revision.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub policy_version: String,
    /// The pinned manifest digest every accepted receipt must carry. Empty
    /// means no manifest is pinned (the optional accessor returns `None`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pinned_manifest_digest: String,
    /// A receipt whose `finished_at` is older than this many seconds is
    /// stale. Zero means no freshness window.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub freshness_window_secs: u64,
    /// Rules for job DAG evidence (`dag-evidence-policy`). Absent means none.
    #[serde(default, skip_serializing_if = "JobEvidencePolicy::is_default")]
    pub job_evidence: JobEvidencePolicy,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl TrustPolicy {
    /// The pinned manifest digest, when the policy pins one.
    pub fn pinned_manifest(&self) -> Option<&str> {
        Some(self.pinned_manifest_digest.as_str()).filter(|d| !d.is_empty())
    }
}

/// One node's row in the fleet inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetEntry {
    pub node: String,
    /// Receipt key ids this node enrolled as authorities.
    #[serde(default)]
    pub authorities: Vec<String>,
    /// The highest policy generation this node acknowledged.
    #[serde(default)]
    pub acknowledged_generation: u64,
}

fn policy_rel() -> String {
    format!("{TRUST_DIR}/{POLICY_FILE}")
}

fn fleet_rel(node: &str) -> String {
    format!("{TRUST_DIR}/{FLEET_DIR}/{node}.yaml")
}

/// The policy in `store`: `Ok(None)` only when the file is missing (the
/// project has not opted in). A file that exists but cannot be read or parsed
/// is an error naming the file, so the gate fails closed instead of treating
/// damage as "no policy".
pub fn read_policy(store: &Path) -> Result<Option<TrustPolicy>, String> {
    let path = store.join(policy_rel());
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("could not read {}: {e}", path.display())),
    };
    yaml::parse(&text)
        .map(Some)
        .map_err(|e| format!("could not parse {}: {e}", path.display()))
}

pub(crate) fn write_file<T: Serialize + serde::de::DeserializeOwned + PartialEq>(
    store: &Path,
    rel: &str,
    value: &T,
    signer: &crate::node::Signer,
    subject: &str,
) -> Result<(), String> {
    let _guard = crate::roster::hold_write_lock(store)?;
    write_file_locked(store, rel, value, signer, subject)
}

/// [`write_file`] for a caller that already holds the plan write lock.
pub(crate) fn write_file_locked<T: Serialize + serde::de::DeserializeOwned + PartialEq>(
    store: &Path,
    rel: &str,
    value: &T,
    signer: &crate::node::Signer,
    subject: &str,
) -> Result<(), String> {
    crate::roster::ensure_live_checkout(store)?;
    let abs = store.join(rel);
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    std::fs::write(&abs, yaml::emit(value)?)
        .map_err(|e| format!("could not write {}: {e}", abs.display()))?;
    crate::roster::commit(store, rel, signer, subject)
}

pub(crate) fn update_policy(
    store: &Path,
    project_id: &str,
    signer: &crate::node::Signer,
    subject: &str,
    change: impl FnOnce(&mut TrustPolicy) -> Result<(), String>,
) -> Result<TrustPolicy, String> {
    let mut policy = read_policy(store)?.unwrap_or(TrustPolicy {
        project_id: project_id.to_string(),
        generation: 0,
        ..TrustPolicy::default()
    });
    change(&mut policy)?;
    policy.generation += 1;
    write_file(store, &policy_rel(), &policy, signer, subject)?;
    Ok(policy)
}

/// Trust `key` (adding or replacing the entry for its key id). Raises the
/// generation. A key that was revoked must be re-keyed, never re-trusted.
pub fn trust_executor(
    store: &Path,
    project_id: &str,
    key: TrustedExecutor,
    signer: &crate::node::Signer,
) -> Result<TrustPolicy, String> {
    if key.key_id.trim().is_empty() {
        return Err("executor key id is empty".to_string());
    }
    let pk = hex_decode(&key.public_key)?;
    if pk.len() != 32 {
        return Err(format!(
            "public key must be 32 bytes of hex, got {}",
            pk.len()
        ));
    }
    let subject = format!("executor-trust: trust {}", key.key_id);
    update_policy(store, project_id, signer, &subject, |p| {
        if p.revoked.iter().any(|r| r.key_id == key.key_id) {
            return Err(format!(
                "key {} is revoked; enroll a new key instead",
                key.key_id
            ));
        }
        p.executors.retain(|e| e.key_id != key.key_id);
        p.executors.push(key);
        Ok(())
    })
}

/// Set the optional receipt bindings the gate enforces: the policy revision,
/// the pinned manifest digest (empty clears it) and the freshness window in
/// seconds (zero clears it). Raises the generation.
pub fn set_bindings(
    store: &Path,
    policy_version: &str,
    pinned_manifest_digest: &str,
    freshness_window_secs: u64,
    signer: &crate::node::Signer,
) -> Result<TrustPolicy, String> {
    if read_policy(store)?.is_none() {
        return Err("no executor trust policy is configured".to_string());
    }
    update_policy(
        store,
        "",
        signer,
        "executor-trust: set receipt bindings",
        |p| {
            p.policy_version = policy_version.to_string();
            p.pinned_manifest_digest = pinned_manifest_digest.to_string();
            p.freshness_window_secs = freshness_window_secs;
            Ok(())
        },
    )
}

/// Revoke `key_id`: it leaves the trusted list and stays listed as revoked.
pub fn revoke_executor(
    store: &Path,
    key_id: &str,
    reason: &str,
    now: u64,
    signer: &crate::node::Signer,
) -> Result<TrustPolicy, String> {
    if read_policy(store)?.is_none() {
        return Err("no executor trust policy is configured".to_string());
    }
    let subject = format!("executor-trust: revoke {key_id}");
    update_policy(store, "", signer, &subject, |p| {
        p.executors.retain(|e| e.key_id != key_id);
        if !p.revoked.iter().any(|r| r.key_id == key_id) {
            p.revoked.push(RevokedKey {
                key_id: key_id.to_string(),
                revoked_at: now,
                reason: reason.to_string(),
            });
        }
        Ok(())
    })
}

/// The commit in the plan store's history that wrote policy `generation`, or
/// `None` when no commit did. This is the proof a node must present to
/// acknowledge that generation: only a node that fetched the signed policy
/// commit can name it.
pub fn policy_commit_for_generation(
    store: &Path,
    generation: u64,
) -> Result<Option<String>, String> {
    let rel = policy_rel();
    let log = crate::plan::git::output(store, &["log", "--format=%H", "--", &rel])?;
    for commit in log.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let spec = format!("{commit}:{rel}");
        let Ok(text) = crate::plan::git::output(store, &["show", &spec]) else {
            continue;
        };
        if let Ok(p) = yaml::parse::<TrustPolicy>(&text) {
            if p.generation == generation {
                return Ok(Some(commit.to_string()));
            }
        }
    }
    Ok(None)
}

/// Record that `node` enrolled `authorities` and acknowledged policy
/// `generation`. Acknowledging a generation the policy has not reached is
/// refused: the inventory records what a node saw, not what it hopes for.
/// A non-zero generation also needs `proof`: the id of the policy commit that
/// wrote it ([`policy_commit_for_generation`]), so a node cannot claim a
/// generation it never saw. An unproven claim is refused with the reason
/// named.
pub fn record_node(
    store: &Path,
    node: &str,
    authorities: Vec<String>,
    generation: u64,
    proof: &str,
    signer: &crate::node::Signer,
) -> Result<FleetEntry, String> {
    if node.trim().is_empty() {
        return Err("node id is empty".to_string());
    }
    let current = read_policy(store)?.map(|p| p.generation).unwrap_or(0);
    // A re-enrolled node cannot resurrect a revoked authority: a key named by
    // the policy's revoked list or by a revoke-everywhere record is refused.
    let policy_revoked = read_policy(store)?.map(|p| p.revoked).unwrap_or_default();
    for a in &authorities {
        if policy_revoked.iter().any(|r| &r.key_id == a)
            || crate::revocation::is_revoked(store, crate::revocation::KIND_EXECUTOR_KEY, a)?
        {
            return Err(format!(
                "authority {a} is revoked; enroll a new key instead"
            ));
        }
    }
    if generation > current {
        return Err(format!(
            "generation {generation} is ahead of the policy (generation {current})"
        ));
    }
    if generation > 0 {
        let expected = policy_commit_for_generation(store, generation)?
            .ok_or_else(|| format!("no policy commit wrote generation {generation}"))?;
        let given = proof.trim();
        if given.is_empty() {
            return Err(format!(
                "generation {generation} is unproven: give the id of the policy commit that wrote it"
            ));
        }
        if !given.eq_ignore_ascii_case(&expected) {
            return Err(format!(
                "generation {generation} is unproven: {given} is not the policy commit that wrote it"
            ));
        }
    }
    let mut entry = read_node(store, node).unwrap_or(FleetEntry {
        node: node.to_string(),
        authorities: Vec::new(),
        acknowledged_generation: 0,
    });
    for a in authorities {
        if !entry.authorities.contains(&a) {
            entry.authorities.push(a);
        }
    }
    entry.acknowledged_generation = entry.acknowledged_generation.max(generation);
    let subject = format!("executor-trust: record node {node}");
    write_file(store, &fleet_rel(node), &entry, signer, &subject)?;
    Ok(entry)
}

/// One node's inventory row, if it has one.
pub fn read_node(store: &Path, node: &str) -> Option<FleetEntry> {
    let text = std::fs::read_to_string(store.join(fleet_rel(node))).ok()?;
    yaml::parse(&text).ok()
}

/// How one node stands against the current policy generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeStanding {
    /// Acknowledged the current generation.
    Current,
    /// Acknowledged an older generation.
    Behind,
    /// On the roster, nothing recorded. Not revoked: simply not heard from.
    Unknown,
}

/// The inventory folded against the roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coverage {
    pub generation: u64,
    pub nodes: Vec<(String, NodeStanding, Option<FleetEntry>)>,
}

impl Coverage {
    /// True only when every known node acknowledged the current generation.
    pub fn complete(&self) -> bool {
        self.nodes
            .iter()
            .all(|(_, s, _)| *s == NodeStanding::Current)
    }
}

/// Every roster node plus every inventory-only node, with its standing.
pub fn coverage(store: &Path) -> Result<Coverage, String> {
    let generation = read_policy(store)?.map(|p| p.generation).unwrap_or(0);
    let mut ids: Vec<String> = crate::roster::list(store)
        .into_iter()
        .map(|e| e.id)
        .collect();
    if let Ok(dir) = std::fs::read_dir(store.join(TRUST_DIR).join(FLEET_DIR)) {
        for e in dir.flatten() {
            if let Some(stem) = e.path().file_stem().and_then(|s| s.to_str()) {
                ids.push(stem.to_string());
            }
        }
    }
    ids.sort();
    ids.dedup();
    let nodes = ids
        .into_iter()
        .map(|id| {
            let entry = read_node(store, &id);
            let standing = match &entry {
                None => NodeStanding::Unknown,
                Some(e) if e.acknowledged_generation >= generation => NodeStanding::Current,
                Some(_) => NodeStanding::Behind,
            };
            (id, standing, entry)
        })
        .collect();
    Ok(Coverage { generation, nodes })
}

/// Why a receipt does not satisfy the gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The result carries no receipt at all.
    Missing,
    /// A receipt is present and fails the policy; the text says how.
    Untrusted(String),
}

/// Verify `receipt` against `policy` for the candidate commit `source_oid`.
///
/// Order matters and matches flowd's verifier: versions, then revoked, then
/// allowlisted, then the signature, then every semantic binding. Nothing past
/// the signature is believed until the bytes are known to be the key's.
///
/// `step` is the gated step the receipt must name and `now` is the clock the
/// freshness window is read against.
pub fn verify(
    policy: &TrustPolicy,
    receipt: &ExecutionReceipt,
    source_oid: &str,
    step: &str,
    now: u64,
) -> Result<(), String> {
    verify_from(policy, receipt, source_oid, step, now, None)
}

/// [`verify`], which also takes a receipt of the closed-account profile from the one key `closed_account_key` names.
/// `None` is [`verify`] itself: only a `protected` install counts. A plan store's policy cannot ask for this. Only
/// `attempt_proof` does, on an operator's own flag.
pub fn verify_from(
    policy: &TrustPolicy,
    receipt: &ExecutionReceipt,
    source_oid: &str,
    step: &str,
    now: u64,
    closed_account_key: Option<&str>,
) -> Result<(), String> {
    verify_naming(
        policy,
        receipt,
        source_oid,
        step,
        now,
        closed_account_key,
        None,
    )
}

// PROTOTYPE ONLY (forge prototype plan, owner decisions 12 and 14, and the owner's answer of 23 December 2026: "we
// don't need protected install nor dedicated ci host"). Not a product rule: a `developer` install is advisory
// everywhere else in ctl, and `verify` and `verify_from` still refuse it.
/// [`verify_from`], which also takes a receipt of a `developer` install from the one key
/// `prototype_unprotected_key` names. `None` is [`verify_from`] itself. Every other check is the same: the key must be
/// trusted and not revoked, and the signature, the project, the commit, the outcome, the manifest, the policy, the step
/// and the age are checked. Only `attempt_proof` asks for this, on an operator's own flag that is off by default
/// (`forgectl-hosted-plan --prototype-only-landing-unprotected-key`).
pub fn verify_naming(
    policy: &TrustPolicy,
    receipt: &ExecutionReceipt,
    source_oid: &str,
    step: &str,
    now: u64,
    closed_account_key: Option<&str>,
    prototype_unprotected_key: Option<&str>,
) -> Result<(), String> {
    let p = &receipt.payload;
    forge_flowd_protocol::receipt_canon::check_versions(p).map_err(|e| e.to_string())?;
    if let Some(r) = policy.revoked.iter().find(|r| r.key_id == p.key_id) {
        return Err(format!(
            "executor key {} is revoked: {}",
            r.key_id, r.reason
        ));
    }
    let trusted = policy
        .executors
        .iter()
        .find(|t| t.key_id == p.key_id)
        .ok_or_else(|| {
            format!(
                "executor key {} is not trusted by the merge policy",
                p.key_id
            )
        })?;
    let pk = hex_decode(&trusted.public_key).map_err(|e| format!("bad public key: {e}"))?;
    let sig = hex_decode(&receipt.signature).map_err(|e| format!("bad signature hex: {e}"))?;
    let msg = receipt.signed_message().map_err(|e| e.to_string())?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &pk)
        .verify(&msg, &sig)
        .map_err(|_| "invalid executor signature".to_string())?;
    if !trusted.allowed_profiles.is_empty()
        && !trusted.allowed_profiles.contains(&p.execution_profile)
    {
        return Err(format!(
            "execution profile {} is not allowed for key {}",
            p.execution_profile, p.key_id
        ));
    }
    if p.project_id != policy.project_id {
        return Err(format!(
            "receipt is for project {}, not {}",
            p.project_id, policy.project_id
        ));
    }
    if p.source_oid != source_oid {
        return Err("receipt is bound to a different commit".to_string());
    }
    let accepted = match p.install_profile {
        InstallProfile::Protected => true,
        InstallProfile::ProtectedClosedAccount => closed_account_key == Some(p.key_id.as_str()),
        // PROTOTYPE ONLY: see `verify_naming`.
        InstallProfile::Developer => prototype_unprotected_key == Some(p.key_id.as_str()),
    };
    if !accepted {
        return Err(format!(
            "receipt came from a {} install, not a protected one",
            p.install_profile.as_str()
        ));
    }
    if p.outcome != "succeeded" || !p.cleanup_confirmed {
        return Err("receipt does not record a clean successful attempt".to_string());
    }
    if let Some(m) = &receipt.manifest {
        let digest = m.digest().map_err(|e| e.to_string())?;
        if digest != p.manifest_digest {
            return Err("manifest does not match the signed digest".to_string());
        }
    }
    if !policy.policy_version.is_empty() && p.policy_version != policy.policy_version {
        return Err(format!(
            "receipt policy version {} is not the policy's {}",
            p.policy_version, policy.policy_version
        ));
    }
    let names_step = p.required_step_results.iter().any(|r| {
        r.step_id == step && r.status == forge_flowd_protocol::AttemptStepStatus::Succeeded
    });
    if !names_step {
        return Err(format!(
            "receipt step results do not name a succeeded step {step}"
        ));
    }
    if let Some(pinned) = policy.pinned_manifest() {
        if p.manifest_digest != pinned {
            return Err("receipt manifest digest is not the pinned manifest".to_string());
        }
    }
    if policy.freshness_window_secs > 0
        && p.finished_at.saturating_add(policy.freshness_window_secs) < now
    {
        return Err(format!(
            "receipt is stale: finished at {}, window {}s, now {now}",
            p.finished_at, policy.freshness_window_secs
        ));
    }
    Ok(())
}

/// The gate's question for one CI result: does it carry an acceptable
/// receipt? `Ok` also when the project has no policy (not opted in).
pub fn gate_result(
    policy: Option<&TrustPolicy>,
    receipt: Option<&ExecutionReceipt>,
    source_oid: &str,
    step: &str,
    now: u64,
) -> Result<(), Refusal> {
    let Some(policy) = policy else {
        return Ok(());
    };
    let receipt = receipt.ok_or(Refusal::Missing)?;
    verify(policy, receipt, source_oid, step, now).map_err(Refusal::Untrusted)
}

/// Merge-gate reasons for a feature whose branch is at `sha`: one per kind of
/// failure across `steps` (or `executor-policy-unreadable` alone when the
/// policy file exists but cannot be read, which fails closed), each looked up at the project's current result
/// key. Empty when the project has no policy, so the pre-existing gate is
/// untouched. A step with no recorded result counts as a missing receipt.
pub fn merge_blockers(
    store: &Path,
    key: &crate::plan::results::ResultKey,
    steps: &[String],
) -> Vec<&'static str> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    merge_blockers_at(store, key, steps, now)
}

/// [`merge_blockers`] against an explicit clock.
pub fn merge_blockers_at(
    store: &Path,
    key: &crate::plan::results::ResultKey,
    steps: &[String],
    now: u64,
) -> Vec<&'static str> {
    let mut out = Vec::new();
    let policy = match read_policy(store) {
        Ok(None) => return out,
        Ok(p) => p,
        Err(_) => return vec!["executor-policy-unreadable"],
    };
    for step in steps {
        let result = crate::plan::results::read_step_result(store, key, step);
        // A job-workflow result with explicit evidence is judged by the job
        // evidence rules instead of the single whole-attempt receipt.
        if let (Some(p), Some(ev)) = (
            policy.as_ref(),
            result.as_ref().and_then(|r| r.job_evidence.as_ref()),
        ) {
            if crate::job_evidence_gate::verify_job_evidence(p, ev, &key.sha, now).is_err()
                && !out.contains(&JOB_EVIDENCE_REFUSED)
            {
                out.push(JOB_EVIDENCE_REFUSED);
            }
            continue;
        }
        let receipt = result.as_ref().and_then(|r| r.receipt.as_ref());
        let reason = match gate_result(policy.as_ref(), receipt, &key.sha, step, now) {
            Ok(()) => continue,
            Err(Refusal::Missing) => "executor-receipt-missing",
            Err(Refusal::Untrusted(_)) => "executor-receipt-untrusted",
        };
        if !out.contains(&reason) {
            out.push(reason);
        }
    }
    out
}

/// The refusal text, naming schema and failing job, for each step of `steps`
/// whose result carries job evidence that fails the policy.
pub fn job_evidence_refusals(
    store: &Path,
    key: &crate::plan::results::ResultKey,
    steps: &[String],
    now: u64,
) -> Vec<String> {
    let Ok(Some(policy)) = read_policy(store) else {
        return Vec::new();
    };
    steps
        .iter()
        .filter_map(|step| {
            let r = crate::plan::results::read_step_result(store, key, step)?;
            let ev = r.job_evidence.as_ref()?;
            crate::job_evidence_gate::verify_job_evidence(&policy, ev, &key.sha, now)
                .err()
                .map(|why| format!("{step}: {why}"))
        })
        .collect()
}

/// [`merge_blockers`] for one feature under `config`: the implicit `ci` step,
/// or every `required_checks` name. Nothing for a missing or finished feature
/// (the base gate already answers those) or one with no branch commit.
pub fn feature_blockers(
    config: &crate::config::Config,
    feature: Option<&crate::types::Feature>,
) -> Vec<&'static str> {
    match feature_target(config, feature) {
        Some((store, key, steps)) => merge_blockers(&store, &key, &steps),
        None => Vec::new(),
    }
}

/// [`job_evidence_refusals`] for one feature under `config`.
pub fn feature_job_evidence_refusals(
    config: &crate::config::Config,
    feature: Option<&crate::types::Feature>,
) -> Vec<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    match feature_target(config, feature) {
        Some((store, key, steps)) => job_evidence_refusals(&store, &key, &steps, now),
        None => Vec::new(),
    }
}

/// [`merge_blockers`] for a commit that is no feature's branch tip, such as a
/// batch tip (`forgectl-batch-ci-through-flowd`): the receipts a run on `sha`
/// recorded, checked as [`feature_blockers`] checks a branch. Nothing when the
/// project has no store.
pub fn sha_blockers(config: &crate::config::Config, sha: &str) -> Vec<&'static str> {
    match sha_target(config, sha.to_string()) {
        Some((store, key, steps)) => merge_blockers(&store, &key, &steps),
        None => Vec::new(),
    }
}

fn feature_target(
    config: &crate::config::Config,
    feature: Option<&crate::types::Feature>,
) -> Option<(
    std::path::PathBuf,
    crate::plan::results::ResultKey,
    Vec<String>,
)> {
    let f = feature?;
    let sha = f.branch_sha.clone().filter(|_| !f.status.is_done())?;
    sha_target(config, sha)
}

fn sha_target(
    config: &crate::config::Config,
    sha: String,
) -> Option<(
    std::path::PathBuf,
    crate::plan::results::ResultKey,
    Vec<String>,
)> {
    let store = config.store_path.as_ref()?;
    let key = crate::plan::results::ResultKey {
        sha,
        workflow: crate::plan::results::WORKFLOW_NAME.to_string(),
        workflow_hash: config.ci_cost_workflow_hash(),
        image: config.effective_ci_image().to_string(),
    };
    let required = &config.required_checks.value;
    let steps = if required.is_empty() {
        vec!["ci".to_string()]
    } else {
        required.clone()
    };
    Some((store.clone(), key, steps))
}

fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return Err("hex string must be an even number of ASCII characters".to_string());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

#[cfg(test)]
#[path = "executor_trust_tests.rs"]
mod executor_trust_tests;
