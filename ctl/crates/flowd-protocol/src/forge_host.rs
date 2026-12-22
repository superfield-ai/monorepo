//! What a hosted forge asks of flowd's protocol. Hero Pass scaffold
//! (`docs/prototypes/forge-hero-pass/README.md`): two shapes and their named refusals.
//!
//! No flowd handler, client or verifier reads this module. It registers nothing, signs nothing and verifies
//! nothing. The rows are the fourth and seventh of the ctl table of
//! `docs/prototypes/forge-prototype-plan.md` section 5.

use serde::{Deserialize, Serialize};

use crate::{GateFlowPin, InstallProfile, ReceiptPayload};

/// Why the protocol cannot serve a hosted forge today.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForgeHostUnsupported {
    #[error("an operator pins a workflow's digest in flowd's policy file, out of band: no call registers one")]
    OperatorPinsOutOfBand,
    #[error("a workflow version is named by its digest, and {got:?} is not `sha256:` and 64 lowercase hex")]
    DigestMalformed { got: String },
    #[error("no receipt form proves a reused check: one receipt covers one whole attempt of one commit")]
    NoReuseReceiptForm,
    #[error("a reuse proof is refused: {0}")]
    ReuseRefused(&'static str),
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 ctl row 4 (workflow registration by an authorized call, as
//       an immutable version named by digest); decision 5; §4.2
// Intent: an agent registers a workflow through the hosted API, and flowd will run exactly that version.
// Approach: the registration carries the same `GateFlowPin` a pinned policy holds, plus who registered it.
//           flowd would admit it only from a caller its policy names, and never change a version in place.
// Status: proposed scaffold; not yet implemented. `register_workflow` checks the digest's shape and then
//         always refuses. flowd's policy file stays the only pin.
/// One workflow version a project registers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowRegistration {
    pub project_id: String,
    /// Name, path and digest, as a pinned policy holds them.
    pub flow: GateFlowPin,
    /// The authenticated caller, as the hosted service names it.
    pub registered_by: String,
}

/// Register one workflow version. Always refused.
pub fn register_workflow(
    registration: &WorkflowRegistration,
) -> Result<(), ForgeHostUnsupported> {
    let digest = &registration.flow.digest;
    let well_formed = digest.strip_prefix("sha256:").is_some_and(|h| {
        h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    if !well_formed {
        return Err(ForgeHostUnsupported::DigestMalformed {
            got: digest.clone(),
        });
    }
    Err(ForgeHostUnsupported::OperatorPinsOutOfBand)
}

// Plan: docs/prototypes/forge-prototype-plan.md §5 ctl row 7 (a receipt form that proves a reused check,
//       bound to the run it reuses); §4.6, "Gap: the receipt rules"
// Intent: a check that was not run again is still backed by protected proof: the receipt of the run it
//         reuses, and a signed statement of why that run's result still holds.
// Approach: a reuse proof names the source receipt by digest and attempt, the check, and the fingerprint of
//           the check's inputs on both sides. A protected flowd would sign it as its own receipt kind. The
//           hosted verifier's rule "one receipt, one green request" would need a dated change first.
// Status: proposed scaffold; not yet implemented. `AcceptedReuse` has no value, so no code can hold an
//         accepted reuse. `verify_reuse` returns the first structural reason to refuse, then
//         `NoReuseReceiptForm`. A branch cannot supply its own green.
/// A claim that one check need not run again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReusedCheckClaim {
    /// The check, as the workflow names its step.
    pub step_id: String,
    /// The digest of the receipt whose result is reused.
    pub source_receipt_digest: String,
    /// The fingerprint of the check's inputs at the source commit and at the new commit.
    pub source_fingerprint: String,
    pub fingerprint: String,
    /// The commit that wants the result.
    pub for_oid: String,
}

/// An accepted reuse. It has no value: nothing in this build can accept one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptedReuse {}

/// Check a reuse claim against the receipt it names. Always refused.
pub fn verify_reuse(
    claim: &ReusedCheckClaim,
    source: &ReceiptPayload,
) -> Result<AcceptedReuse, ForgeHostUnsupported> {
    if source.install_profile != InstallProfile::Protected {
        return Err(ForgeHostUnsupported::ReuseRefused(
            "the source receipt is not from a protected install",
        ));
    }
    if claim.fingerprint != claim.source_fingerprint {
        return Err(ForgeHostUnsupported::ReuseRefused(
            "the fingerprints differ, so the check must run",
        ));
    }
    if !source
        .required_step_results
        .iter()
        .any(|s| s.step_id == claim.step_id && s.exit_code == Some(0))
    {
        return Err(ForgeHostUnsupported::ReuseRefused(
            "the source receipt holds no passing result for this step",
        ));
    }
    if claim.for_oid == source.source_oid {
        return Err(ForgeHostUnsupported::ReuseRefused(
            "the claim is for the source's own commit, which is a replay and not a reuse",
        ));
    }
    Err(ForgeHostUnsupported::NoReuseReceiptForm)
}
