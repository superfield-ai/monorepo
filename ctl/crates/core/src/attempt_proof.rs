//! What one v2 attempt of flowd proves about one commit, as flowd itself told it (`ctl-serial-queue-for-hosted-plan`).

// Plan: ctl-serial-queue-for-hosted-plan and platform-forge-serial-queue (forge plan §4.5, §4.9 steps 7 and 8;
//       decisions 2 and 3)
// Intent: a candidate runs once. ctl admits it on the same protected attempt whose receipt the hosted service verifies.
// Approach: the caller names an attempt and nothing more. ctl reads the attempt from flowd over its own TLS connection,
//           asks flowd what the operator's landing workflow resolves to at this commit, and verifies the signed receipt
//           against keys the operator gave ctl (`executor_trust::verify`). The proof types have private fields, and
//           `prove` and `prove_red` are the only functions that make one, so no caller's word can stand in for it.
//           Only a `protected` install counts. An operator may name one key whose `protected-closed-account` install
//           counts too (`LandingKeys::with_closed_account`). The hosted service has the same setting for itself.
//           PROTOTYPE ONLY: an operator may also name one key whose `developer` install counts
//           (`LandingKeys::with_prototype_only_unprotected`, forge prototype plan, owner decisions 12 and 14).
// Status: implemented, compile only, untested. Off without `forgectl-hosted-plan --landing-workflow`. No protected flowd
//         is installed on any host, so no attempt passes in practice without the prototype setting.
use forge_flowd_protocol::forge_host::ResolvedWorkflow;
use forge_flowd_protocol::{
    ExecutionReceipt, ExecutionState, InstallProfile, OperationId, OperationStatus, ServerInfo,
    TrustedExecutor,
};

use crate::executor_trust::{verify_naming, TrustPolicy};

/// How long after its end an attempt may start a landing. The hosted service has the same window
/// (`platform/src/ci_receipt.rs`).
pub const FRESHNESS_SECS: u64 = 24 * 60 * 60;

/// The highest exit code that is a check's own verdict. Docker and the shell use the codes from 125 for a command they
/// could not run or that a signal ended, and that says nothing about the commit.
const LAST_VERDICT_CODE: i32 = 124;

/// Whether an exit code is a check's own no. Anything else leaves the commit unjudged.
pub fn is_red(exit_code: i32) -> bool {
    (1..=LAST_VERDICT_CODE).contains(&exit_code)
}

/// Parse `<key_id>:<64 hex>` entries, comma separated: the receipt keys an operator trusts.
pub fn parse_keys(text: &str) -> Result<Vec<TrustedExecutor>, String> {
    let mut keys: Vec<TrustedExecutor> = Vec::new();
    for entry in text.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let (id, key) = entry
            .split_once(':')
            .ok_or_else(|| format!("{entry:?} is not <key_id>:<hex public key>"))?;
        if id.is_empty() || key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("{entry:?} is not <key_id>:<64 hex characters>"));
        }
        if keys.iter().any(|k| k.key_id == id) {
            return Err(format!("the key {id} is named twice"));
        }
        keys.push(TrustedExecutor {
            key_id: id.to_string(),
            public_key: key.to_string(),
            allowed_profiles: Vec::new(),
        });
    }
    if keys.is_empty() {
        return Err("no receipt key is named".to_string());
    }
    Ok(keys)
}

/// The receipt keys an operator trusts for a landing, and what each one may sign.
#[derive(Debug, Clone)]
pub struct LandingKeys {
    executors: Vec<TrustedExecutor>,
    closed_account: Option<String>,
    /// PROTOTYPE ONLY: the one key whose `developer` install counts. See [`LandingKeys::with_prototype_only_unprotected`].
    prototype_unprotected: Option<String>,
}

impl LandingKeys {
    /// The keys of `text` ([`parse_keys`]). Each one counts for a `protected` install and for nothing else.
    pub fn parse(text: &str) -> Result<LandingKeys, String> {
        Ok(LandingKeys {
            executors: parse_keys(text)?,
            closed_account: None,
            prototype_unprotected: None,
        })
    }

    /// Take the closed-account profile from the one trusted key `key_id` as well.
    pub fn with_closed_account(mut self, key_id: &str) -> Result<LandingKeys, String> {
        if !self.executors.iter().any(|k| k.key_id == key_id) {
            return Err(format!("the key {key_id} is not one of the receipt keys"));
        }
        self.closed_account = Some(key_id.to_string());
        Ok(self)
    }

    // PROTOTYPE ONLY (forge prototype plan, owner decisions 12 and 14, and the owner's answer of 23 December 2026: "we
    // don't need protected install nor dedicated ci host"). Decision 2 and PRD P5 stay the product's rule, so this is
    // off unless an operator names the key, and no plan store's policy can ask for it.
    /// Take a `developer` install's receipt from the one trusted key `key_id` as well: a flowd that is not protected.
    /// Every other check of [`prove`] stays. A landing admitted this way is not a protected one.
    pub fn with_prototype_only_unprotected(mut self, key_id: &str) -> Result<LandingKeys, String> {
        if !self.executors.iter().any(|k| k.key_id == key_id) {
            return Err(format!("the key {key_id} is not one of the receipt keys"));
        }
        self.prototype_unprotected = Some(key_id.to_string());
        Ok(self)
    }

    /// The key whose `developer` install counts, when the prototype setting names one.
    pub fn prototype_only_unprotected(&self) -> Option<&str> {
        self.prototype_unprotected.as_deref()
    }

    /// Whether an installation of this profile can sign what one of these keys may sign.
    fn takes(&self, profile: InstallProfile) -> bool {
        match profile {
            InstallProfile::Protected => true,
            InstallProfile::ProtectedClosedAccount => self.closed_account.is_some(),
            // PROTOTYPE ONLY. The receipt's own key is checked in `verify_naming`.
            InstallProfile::Developer => self.prototype_unprotected.is_some(),
        }
    }
}

/// What flowd said about one attempt, in the answers to three calls of ctl's own.
pub struct AttemptSaid {
    pub server: ServerInfo,
    /// What the operator's landing workflow resolves to at the candidate.
    pub resolved: ResolvedWorkflow,
    pub state: ExecutionState,
}

/// What the attempt has to be about.
#[derive(Debug, Clone, Copy)]
pub struct AttemptPin<'a> {
    pub project: &'a str,
    /// The candidate.
    pub source_oid: &'a str,
    /// The trunk the candidate was composed on.
    pub base_oid: &'a str,
    pub execution_id: OperationId,
}

/// A commit that one whole protected attempt passed.
#[derive(Debug)]
pub struct AttemptProof {
    source_oid: String,
    execution_id: OperationId,
}

/// A commit that a protected attempt failed, by a check's own exit code.
#[derive(Debug)]
pub struct AttemptRed {
    source_oid: String,
    execution_id: OperationId,
    step: String,
    exit_code: i32,
}

impl AttemptProof {
    pub fn source_oid(&self) -> &str {
        &self.source_oid
    }

    pub fn execution_id(&self) -> OperationId {
        self.execution_id
    }
}

impl AttemptRed {
    pub fn source_oid(&self) -> &str {
        &self.source_oid
    }

    pub fn execution_id(&self) -> OperationId {
        self.execution_id
    }

    pub fn step(&self) -> &str {
        &self.step
    }

    pub fn exit_code(&self) -> i32 {
        self.exit_code
    }
}

/// The attempt is the one asked for, of this very commit under this very workflow, on an installation that counts.
fn bound(pin: &AttemptPin<'_>, said: &AttemptSaid, keys: &LandingKeys) -> Result<(), String> {
    let AttemptSaid {
        server,
        resolved,
        state,
    } = said;
    if !keys.takes(server.profile) {
        return Err(format!(
            "flowd {} is a {} install, not a protected one",
            server.installation,
            server.profile.as_str()
        ));
    }
    if state.execution_id != pin.execution_id {
        return Err("flowd answered for another attempt".to_string());
    }
    if state.source_oid != pin.source_oid {
        return Err(format!("attempt {} ran another commit", pin.execution_id));
    }
    // A manifest holds the project, the commit and the workflow, so an equal digest is a run of all three.
    if resolved.manifest_digest.is_empty()
        || state.resolved_manifest_digest != resolved.manifest_digest
    {
        return Err(format!(
            "attempt {} ran another workflow than the landing workflow",
            pin.execution_id
        ));
    }
    Ok(())
}

/// Prove that the attempt passed `pin.source_oid`. `fresh_at` is the clock a new landing is held to. `None` accepts an
/// attempt of any age, and it is only for a landing that is already on ctl's trunk.
pub fn prove(
    pin: &AttemptPin<'_>,
    said: &AttemptSaid,
    keys: &LandingKeys,
    fresh_at: Option<u64>,
) -> Result<AttemptProof, String> {
    bound(pin, said, keys)?;
    let AttemptSaid {
        resolved, state, ..
    } = said;
    if state.status != "succeeded" {
        return Err(format!(
            "attempt {} is {}, not succeeded",
            pin.execution_id, state.status
        ));
    }
    if state.receipt_json.is_empty() {
        return Err(format!("flowd signed no receipt for {}", pin.execution_id));
    }
    let receipt: ExecutionReceipt = serde_json::from_str(&state.receipt_json)
        .map_err(|e| format!("the receipt of {} is unreadable: {e}", pin.execution_id))?;
    let p = &receipt.payload;
    if p.execution_id != pin.execution_id {
        return Err("the receipt is another attempt's".to_string());
    }
    if p.policy_version != resolved.policy_version {
        return Err(format!(
            "the receipt names policy {}, and flowd's is {} now",
            p.policy_version, resolved.policy_version
        ));
    }
    if !p.expected_trunk_oid.is_empty() && p.expected_trunk_oid != pin.base_oid {
        return Err("the attempt was verified against another trunk".to_string());
    }
    if resolved.required_step_ids.is_empty() {
        return Err("the landing workflow requires no step".to_string());
    }
    let policy = TrustPolicy {
        project_id: pin.project.to_string(),
        executors: keys.executors.clone(),
        policy_version: resolved.policy_version.clone(),
        pinned_manifest_digest: resolved.manifest_digest.clone(),
        freshness_window_secs: if fresh_at.is_some() {
            FRESHNESS_SECS
        } else {
            0
        },
        ..TrustPolicy::default()
    };
    for step in &resolved.required_step_ids {
        verify_naming(
            &policy,
            &receipt,
            pin.source_oid,
            step,
            fresh_at.unwrap_or(p.finished_at),
            keys.closed_account.as_deref(),
            keys.prototype_unprotected.as_deref(),
        )?;
    }
    Ok(AttemptProof {
        source_oid: pin.source_oid.to_string(),
        execution_id: pin.execution_id,
    })
}

/// Prove that the attempt failed `pin.source_oid` by one of its own checks. An attempt that expired, was cancelled or
/// lost its runtime proves nothing, and neither does a command that never ran. flowd signs no receipt for a failure, so
/// this stands on the TLS session with the installation the operator named. It can only keep a commit off trunk.
pub fn prove_red(
    pin: &AttemptPin<'_>,
    said: &AttemptSaid,
    keys: &LandingKeys,
) -> Result<AttemptRed, String> {
    bound(pin, said, keys)?;
    let AttemptSaid {
        resolved, state, ..
    } = said;
    if state.status != "failed" {
        return Err(format!(
            "attempt {} is {}, not failed",
            pin.execution_id, state.status
        ));
    }
    let red = state.steps.iter().find_map(|step| {
        let code = step.exit_code.filter(|c| is_red(*c))?;
        (step.status == OperationStatus::Failed
            && resolved.required_step_ids.contains(&step.step_id))
        .then(|| (step.step_id.clone(), code))
    });
    let Some((step, exit_code)) = red else {
        return Err(format!(
            "attempt {} failed with no check's own verdict: {}",
            pin.execution_id, state.failure_reason
        ));
    };
    Ok(AttemptRed {
        source_oid: pin.source_oid.to_string(),
        execution_id: pin.execution_id,
        step,
        exit_code,
    })
}
