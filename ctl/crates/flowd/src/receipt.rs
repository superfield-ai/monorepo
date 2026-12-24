//! Dedicated Ed25519 execution receipt signing and gate verification
//! (`docs/flowd-transports.md` §7.2, §7.3; `signed-receipts`).
//!
//! Provides:
//! - The dedicated receipt key ([`ReceiptKey`]): generated on first use under
//!   the install profile's key custody path ([`default_key_path`]), mode
//!   `0600`, never shared with TLS, the node identity key
//!   (`forge_core::node`) or push credentials ([`check_key_distinctness`]).
//! - Signing of the domain-separated canonical payload
//!   (`forge_flowd_protocol::receipt_canon`) — only for an attempt whose
//!   state machine reached `Succeeded` with cleanup confirmed
//!   ([`ReceiptKey::sign_attempt`]).
//! - Verification ([`verify_receipt`]) against a project's trusted key set:
//!   an unknown or revoked key id is refused before any signature math, and
//!   the verdict says whether the receipt can satisfy a protected gate (a
//!   `developer`-profile receipt verifies but cannot).
//!
//! ## Ed25519 implementation choice
//!
//! The spec names `ed25519-dalek` with `verify_strict`. This workspace
//! already links `ring` 0.17 (the lockfile has no `ed25519-dalek`), so the
//! receipt code uses `ring::signature::ED25519` instead of adding a second
//! Ed25519 implementation. [`verify_strict`] is the one verification entry
//! point: it checks lengths up front and relies on `ring`'s verifier, which
//! rejects non-canonical `S` scalars and malformed point encodings. `ring`
//! does not additionally reject small-order public keys the way
//! `ed25519-dalek::verify_strict` does; here every public key comes from
//! the operator's trusted key set, not from the receipt, so a small-order
//! key can only be verified against if an operator lists one. Neither
//! library has been independently qualified by this repository.

use forge_flowd_protocol::{
    AttemptStepStatus, ExecutionReceipt, InstallProfile, ReceiptVerificationError,
    RegisteredProject,
};
use ring::signature::{UnparsedPublicKey, ED25519};
use std::path::Path;

pub use forge_core::receipt_key::{
    default_key_path, derive_key_id, hex_decode, hex_encode, node_receipt_key, sign_ci_manifest,
    sign_ci_step, CiStepClaim, ReceiptKey, NODE_RECEIPT_KEY_ENV, RECEIPT_KEY_FILE,
};

/// Validate that the receipt key is distinct from TLS credentials, the
/// trunk-push key, and the node identity key (§7.2).
pub fn check_key_distinctness(
    receipt_key_path: Option<&Path>,
    tls_cert_path: Option<&Path>,
    tls_key_path: Option<&Path>,
    ssh_key_path: Option<&Path>,
    node_key_path: Option<&Path>,
) -> Result<(), String> {
    let Some(rk) = receipt_key_path else {
        return Ok(());
    };
    let rk_canonical = rk.canonicalize().unwrap_or_else(|_| rk.to_path_buf());
    let mut others = Vec::new();
    if let Some(p) = tls_cert_path {
        others.push(("TLS certificate", p));
    }
    if let Some(p) = tls_key_path {
        others.push(("TLS private key", p));
    }
    if let Some(p) = ssh_key_path {
        others.push(("Trunk push SSH key", p));
    }
    if let Some(p) = node_key_path {
        others.push(("Node identity key", p));
    }
    for (desc, other) in others {
        let other_canonical = other.canonicalize().unwrap_or_else(|_| other.to_path_buf());
        if rk_canonical == other_canonical {
            return Err(format!(
                "receipt signing key at {} cannot reuse {} at {}: dedicated Ed25519 signing key required",
                rk.display(),
                desc,
                other.display()
            ));
        }
        if let (Ok(rk_bytes), Ok(other_bytes)) = (std::fs::read(rk), std::fs::read(other)) {
            if !rk_bytes.is_empty() && rk_bytes == other_bytes {
                return Err(format!(
                    "receipt signing key at {} shares raw key material with {} at {}: distinct key required",
                    rk.display(),
                    desc,
                    other.display()
                ));
            }
        }
    }
    Ok(())
}

/// Strict Ed25519 verification of `signature` over `message` under the raw
/// 32-byte `public_key`. See the module doc for what "strict" covers here.
pub fn verify_strict(public_key: &[u8], message: &[u8], signature: &[u8]) -> Result<(), String> {
    if public_key.len() != 32 {
        return Err(format!(
            "public key must be 32 bytes, got {}",
            public_key.len()
        ));
    }
    if signature.len() != 64 {
        return Err(format!(
            "signature must be 64 bytes, got {}",
            signature.len()
        ));
    }
    UnparsedPublicKey::new(&ED25519, public_key)
        .verify(message, signature)
        .map_err(|_| "Ed25519 signature verification failed".to_string())
}

/// What a verified receipt establishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptVerdict {
    pub key_id: String,
    pub install_profile: InstallProfile,
    /// `true` only for a receipt issued by a protected install profile; a
    /// `developer` receipt verifies but cannot satisfy a protected gate.
    pub satisfies_protected: bool,
    /// `sha256:` digest of the canonical payload.
    pub digest: String,
}

/// Verify an execution receipt against a registered project's trusted key
/// set and gate policy (§7.2, §7.3).
///
/// `expected_trunk_oid`, when given, must equal the receipt's bound trunk
/// tip unless the receipt bound none (empty).
pub fn verify_receipt(
    receipt: &ExecutionReceipt,
    project: &RegisteredProject,
    expected_source_oid: &str,
    expected_object_format: &str,
    expected_trunk_oid: Option<&str>,
    now: u64,
    trust: &crate::config::TrustConfig,
) -> Result<ReceiptVerdict, ReceiptVerificationError> {
    use forge_flowd_protocol::receipt_canon::ReceiptCanonError;
    let p = &receipt.payload;

    // 1. Versions: schema, algorithm, canonicalizer.
    forge_flowd_protocol::receipt_canon::check_versions(p).map_err(|e| match e {
        ReceiptCanonError::UnsupportedSchema(s) => ReceiptVerificationError::UnsupportedSchema(s),
        ReceiptCanonError::UnsupportedAlgorithm(a) => {
            ReceiptVerificationError::UnsupportedAlgorithm(a)
        }
        ReceiptCanonError::UnsupportedCanonVersion(v) => {
            ReceiptVerificationError::UnsupportedCanonVersion(v)
        }
        other => ReceiptVerificationError::Canonicalization(other.to_string()),
    })?;

    // 2. Trusted key set: revoked first, then allowlisted; an unknown key id
    //    is refused before any signature is examined.
    if let Some(revoked) = project.revoked_keys.iter().find(|r| r.key_id == p.key_id) {
        return Err(ReceiptVerificationError::KeyRevoked {
            key_id: revoked.key_id.clone(),
            revoked_at: revoked.revoked_at,
            reason: revoked.reason.clone(),
        });
    }
    // A retired key (`trust.retired_receipt_keys`) verifies only under the
    // explicit `trust.historical_receipts` policy and only for a receipt
    // created at or before the key retired. A revoked key never gets here.
    if let Some(retired) = trust
        .retired_receipt_keys
        .iter()
        .find(|k| k.key_id == p.key_id)
    {
        if !trust.retired_key_acceptable(&p.key_id, p.created_at) {
            let detail = if trust.historical_receipts.is_none() {
                "no trust.historical_receipts policy is set"
            } else {
                "the receipt was created after the key retired"
            };
            return Err(ReceiptVerificationError::KeyRetired {
                key_id: retired.key_id.clone(),
                retired_at: retired.retired_at,
                created_at: p.created_at,
                detail: detail.to_string(),
            });
        }
    }
    let trusted = project
        .trusted_executors
        .iter()
        .find(|t| t.key_id == p.key_id)
        .ok_or_else(|| ReceiptVerificationError::UntrustedExecutor(p.key_id.clone()))?;

    // 3. Signature, before any semantic check: nothing below is trusted
    //    until the bytes are known to be the issuer's.
    let pk_bytes = hex_decode(&trusted.public_key).map_err(|e| {
        ReceiptVerificationError::InvalidSignature(format!("invalid public key hex: {}", e))
    })?;
    let signed_msg = receipt
        .signed_message()
        .map_err(|e| ReceiptVerificationError::Canonicalization(e.to_string()))?;
    let sig_bytes = hex_decode(&receipt.signature).map_err(|e| {
        ReceiptVerificationError::InvalidSignature(format!("invalid signature hex: {}", e))
    })?;
    verify_strict(&pk_bytes, &signed_msg, &sig_bytes)
        .map_err(ReceiptVerificationError::InvalidSignature)?;

    // 4. Profile allowlist.
    if !trusted.allowed_profiles.is_empty()
        && !trusted.allowed_profiles.contains(&p.execution_profile)
    {
        return Err(ReceiptVerificationError::DisallowedProfile {
            profile: p.execution_profile.clone(),
            key_id: p.key_id.clone(),
        });
    }

    // 5. Freshness.
    if let Some(max_age) = project.receipt_freshness_seconds {
        if p.created_at > now.saturating_add(300) {
            return Err(ReceiptVerificationError::FutureTimestamp {
                created_at: p.created_at,
                now,
            });
        }
        if now > p.created_at.saturating_add(max_age) {
            return Err(ReceiptVerificationError::StaleReceipt {
                created_at: p.created_at,
                now,
                max_age,
            });
        }
    }

    // 6. Project, candidate object and trunk bindings.
    if p.project_id != project.project_id {
        return Err(ReceiptVerificationError::ProjectMismatch {
            receipt_project: p.project_id.clone(),
            expected_project: project.project_id.clone(),
        });
    }
    if p.source_oid != expected_source_oid {
        return Err(ReceiptVerificationError::SourceMismatch {
            receipt_oid: p.source_oid.clone(),
            expected_oid: expected_source_oid.to_string(),
        });
    }
    if p.object_format != expected_object_format {
        return Err(ReceiptVerificationError::ObjectFormatMismatch {
            receipt_format: p.object_format.clone(),
            expected_format: expected_object_format.to_string(),
        });
    }
    if let Some(expected_trunk) = expected_trunk_oid {
        if !p.expected_trunk_oid.is_empty()
            && !expected_trunk.is_empty()
            && p.expected_trunk_oid != expected_trunk
        {
            return Err(ReceiptVerificationError::TrunkMismatch {
                receipt_trunk: p.expected_trunk_oid.clone(),
                expected_trunk: expected_trunk.to_string(),
            });
        }
    }

    // 7. Outcome and cleanup.
    if p.outcome != "succeeded" {
        return Err(ReceiptVerificationError::OutcomeNotSucceeded(
            p.outcome.clone(),
        ));
    }
    if !p.cleanup_confirmed {
        return Err(ReceiptVerificationError::CleanupNotConfirmed);
    }

    // 8. The accompanying manifest against the receipt and current policy.
    let manifest = receipt
        .manifest
        .as_ref()
        .ok_or(ReceiptVerificationError::ManifestMissing)?;
    if !manifest.gate_eligible {
        return Err(ReceiptVerificationError::NotGateEligible);
    }
    let computed_digest = manifest
        .digest()
        .map_err(|e| ReceiptVerificationError::Canonicalization(e.to_string()))?;
    if p.manifest_digest != computed_digest {
        return Err(ReceiptVerificationError::ManifestDigestMismatch {
            receipt_digest: p.manifest_digest.clone(),
            computed_digest,
        });
    }
    if p.manifest_format != manifest.format || p.manifest_schema != manifest.schema {
        return Err(ReceiptVerificationError::ManifestFormatMismatch {
            receipt_format: p.manifest_format,
            receipt_schema: p.manifest_schema.clone(),
            manifest_format: manifest.format,
            manifest_schema: manifest.schema.clone(),
        });
    }
    if manifest.project_id != project.project_id {
        return Err(ReceiptVerificationError::ProjectMismatch {
            receipt_project: manifest.project_id.clone(),
            expected_project: project.project_id.clone(),
        });
    }
    if manifest.source_oid != expected_source_oid {
        return Err(ReceiptVerificationError::SourceMismatch {
            receipt_oid: manifest.source_oid.clone(),
            expected_oid: expected_source_oid.to_string(),
        });
    }
    if manifest.object_format != expected_object_format {
        return Err(ReceiptVerificationError::ObjectFormatMismatch {
            receipt_format: manifest.object_format.clone(),
            expected_format: expected_object_format.to_string(),
        });
    }
    if p.policy_version != project.policy_version {
        return Err(ReceiptVerificationError::PolicyVersionMismatch {
            receipt_version: p.policy_version.clone(),
            expected_version: project.policy_version.clone(),
        });
    }
    if manifest.policy_version != project.policy_version {
        return Err(ReceiptVerificationError::PolicyVersionMismatch {
            receipt_version: manifest.policy_version.clone(),
            expected_version: project.policy_version.clone(),
        });
    }

    // 9. The gate flow file: the manifest must have read the file the
    //    registered project pins, by path and by digest. The steps are read
    //    from that file, so these two comparisons are what bind them to the
    //    operator's approval. Then the required steps: the receipt's must be
    //    the manifest's own, from this one attempt.
    if manifest.flow_path != project.gate_flow.path {
        return Err(ReceiptVerificationError::FlowPathMismatch {
            receipt_path: manifest.flow_path.clone(),
            expected_path: project.gate_flow.path.clone(),
        });
    }
    if manifest.flow_digest != project.gate_flow.digest {
        return Err(ReceiptVerificationError::FlowDigestMismatch {
            receipt_digest: manifest.flow_digest.clone(),
            expected_digest: project.gate_flow.digest.clone(),
        });
    }
    let expected_step_ids: Vec<String> = manifest.steps.iter().map(|s| s.id.clone()).collect();
    let receipt_step_ids: Vec<String> = p
        .required_step_results
        .iter()
        .map(|s| s.step_id.clone())
        .collect();
    if expected_step_ids != manifest.required_step_ids || expected_step_ids != receipt_step_ids {
        return Err(ReceiptVerificationError::StepSequenceMismatch {
            expected: expected_step_ids,
            got: receipt_step_ids,
        });
    }
    for step in &p.required_step_results {
        if step.status != AttemptStepStatus::Succeeded || step.exit_code != Some(0) {
            return Err(ReceiptVerificationError::StepNotSucceeded {
                step_id: step.step_id.clone(),
                status: step.status,
                exit_code: step.exit_code,
            });
        }
    }

    // 9b. The current merge policy, pinned to trunk (`policy-pinned-manifest`):
    //     the manifest must carry the pinned revision, the pinned gate flow
    //     path and digest, and the pinned image, profile, network policy and
    //     secret versions. This runs after the gate flow checks above, so a
    //     project with no pinned policy behaves as before.
    if let Some(pinned) = &project.pinned_policy {
        pinned.check_manifest(manifest)?;
    }

    // 10. Build provenance alignment.
    if p.build != manifest.build {
        return Err(ReceiptVerificationError::BuildProvenanceMismatch {
            receipt_build: Box::new(p.build.clone()),
            manifest_build: Box::new(manifest.build.clone()),
        });
    }

    let digest = receipt
        .digest()
        .map_err(|e| ReceiptVerificationError::Canonicalization(e.to_string()))?;
    Ok(ReceiptVerdict {
        key_id: p.key_id.clone(),
        install_profile: p.install_profile,
        satisfies_protected: p.install_profile == InstallProfile::Protected,
        digest,
    })
}

/// [`verify_receipt`] plus the protected-gate rule: a receipt that verifies
/// but was issued by a `developer` install cannot satisfy a protected gate,
/// and a closed-account receipt passes a closed-account gate only
/// ([`InstallProfile::satisfies`]).
#[allow(clippy::too_many_arguments)]
pub fn verify_receipt_for_gate(
    receipt: &ExecutionReceipt,
    project: &RegisteredProject,
    expected_source_oid: &str,
    expected_object_format: &str,
    expected_trunk_oid: Option<&str>,
    now: u64,
    gate_profile: InstallProfile,
    trust: &crate::config::TrustConfig,
) -> Result<ReceiptVerdict, ReceiptVerificationError> {
    let verdict = verify_receipt(
        receipt,
        project,
        expected_source_oid,
        expected_object_format,
        expected_trunk_oid,
        now,
        trust,
    )?;
    if !verdict.install_profile.satisfies(gate_profile) {
        return Err(ReceiptVerificationError::InstallProfileNotProtected(
            verdict.install_profile.as_str().to_string(),
        ));
    }
    Ok(verdict)
}

#[cfg(test)]
mod tests {
    include!("receipt_tests.rs");
}
