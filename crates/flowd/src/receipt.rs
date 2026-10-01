//! Dedicated Ed25519 execution receipt signing and gate verification (§7.2, §7.3).
//!
//! Provides:
//! - Dedicated Ed25519 key pair management (`ReceiptKey`) for the protected executor.
//! - Distinctness validation ensuring executor key is separate from TLS certs, SSH keys, and node keys.
//! - Domain-separated versioned canonical signing over JCS receipt payload.
//! - Strict gate verification against allowlisted executor keys, profiles, revocation, freshness,
//!   exact source OID/format, required step sequence, manifest semantics, and attempt cleanup state.

use forge_flowd_protocol::{
    AttemptRecord, AttemptStepStatus, ExecutionManifest, ExecutionReceipt, ReceiptPayload,
    ReceiptStepResult, ReceiptVerificationError, RegisteredProject, RECEIPT_ALGORITHM,
    RECEIPT_SCHEMA,
};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use std::path::Path;
use std::sync::Arc;

/// Hex encode byte slice to lowercase hex string.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{:02x}", b);
    }
    s
}

/// Hex decode hex string to byte vector.
#[allow(clippy::manual_is_multiple_of)]
pub fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return Err(format!("odd hex string length: {}", s.len()));
    }
    let mut bytes = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        let b = u8::from_str_radix(&s[i..i + 2], 16)
            .map_err(|e| format!("invalid hex character at {}: {}", i, e))?;
        bytes.push(b);
    }
    Ok(bytes)
}

/// Dedicated Ed25519 signing key for protected executor (§7.2).
#[derive(Clone)]
pub struct ReceiptKey {
    key_id: String,
    issuer: String,
    key_pair: Arc<Ed25519KeyPair>,
}

impl ReceiptKey {
    /// Generate a fresh random Ed25519 key pair with random 32-byte seed.
    pub fn generate(key_id: impl Into<String>, issuer: impl Into<String>) -> Result<Self, String> {
        let rng = SystemRandom::new();
        let doc = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|e| format!("failed to generate Ed25519 key: {}", e))?;
        let key_pair = Ed25519KeyPair::from_pkcs8(doc.as_ref())
            .map_err(|e| format!("failed to parse generated key: {}", e))?;
        Ok(Self {
            key_id: key_id.into(),
            issuer: issuer.into(),
            key_pair: Arc::new(key_pair),
        })
    }

    /// Load or construct from a 32-byte raw seed.
    pub fn from_seed(
        seed: &[u8; 32],
        key_id: impl Into<String>,
        issuer: impl Into<String>,
    ) -> Result<Self, String> {
        let key_pair = Ed25519KeyPair::from_seed_unchecked(seed)
            .map_err(|e| format!("failed to create Ed25519 key from seed: {}", e))?;
        Ok(Self {
            key_id: key_id.into(),
            issuer: issuer.into(),
            key_pair: Arc::new(key_pair),
        })
    }

    /// Load from a file on disk (supports PKCS#8 document, raw 32-byte binary seed, or 64-char hex string).
    pub fn load(
        path: &Path,
        key_id: impl Into<String>,
        issuer: impl Into<String>,
    ) -> Result<Self, String> {
        let bytes = std::fs::read(path)
            .map_err(|e| format!("failed to read receipt key at {}: {}", path.display(), e))?;

        // 1. Try PKCS#8
        if let Ok(kp) = Ed25519KeyPair::from_pkcs8(&bytes) {
            return Ok(Self {
                key_id: key_id.into(),
                issuer: issuer.into(),
                key_pair: Arc::new(kp),
            });
        }

        // 2. Try raw 32-byte seed
        if bytes.len() == 32 {
            let mut seed = [0u8; 32];
            seed.copy_from_slice(&bytes);
            return Self::from_seed(&seed, key_id, issuer);
        }

        // 3. Try hex string
        if let Ok(text) = std::str::from_utf8(&bytes) {
            let trimmed = text.trim();
            if trimmed.len() == 64 {
                if let Ok(decoded) = hex_decode(trimmed) {
                    if decoded.len() == 32 {
                        let mut seed = [0u8; 32];
                        seed.copy_from_slice(&decoded);
                        return Self::from_seed(&seed, key_id, issuer);
                    }
                }
            }
        }

        Err(format!(
            "unrecognized Ed25519 key format at {}; expected PKCS#8, 32-byte raw seed, or 64-char hex seed",
            path.display()
        ))
    }

    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Public key bytes (32 bytes).
    pub fn public_key_bytes(&self) -> &[u8] {
        self.key_pair.public_key().as_ref()
    }

    /// Hex-encoded public key.
    pub fn public_key_hex(&self) -> String {
        hex_encode(self.public_key_bytes())
    }

    /// Sign domain-separated canonical payload.
    pub fn sign_payload(
        &self,
        payload: &ReceiptPayload,
        manifest: Option<ExecutionManifest>,
    ) -> Result<ExecutionReceipt, String> {
        let msg = payload
            .signed_message()
            .map_err(|e| format!("canonicalization error: {}", e))?;
        let sig = self.key_pair.sign(&msg);
        let sig_hex = hex_encode(sig.as_ref());

        Ok(ExecutionReceipt {
            schema: payload.schema.clone(),
            algorithm: payload.algorithm.clone(),
            issuer: payload.issuer.clone(),
            key_id: payload.key_id.clone(),
            project_id: payload.project_id.clone(),
            source_oid: payload.source_oid.clone(),
            object_format: payload.object_format.clone(),
            execution_id: payload.execution_id,
            attempt_id: payload.attempt_id,
            manifest_digest: payload.manifest_digest.clone(),
            policy_version: payload.policy_version.clone(),
            required_step_results: payload.required_step_results.clone(),
            build: payload.build.clone(),
            platform: payload.platform.clone(),
            execution_profile: payload.execution_profile.clone(),
            created_at: payload.created_at,
            started_at: payload.started_at,
            finished_at: payload.finished_at,
            outcome: payload.outcome.clone(),
            cleanup_confirmed: payload.cleanup_confirmed,
            signature: sig_hex,
            manifest,
        })
    }

    /// Construct and sign a receipt for a successfully completed and cleaned-up attempt.
    pub fn sign_attempt(
        &self,
        record: &AttemptRecord,
        now: u64,
        cleanup_confirmed: bool,
    ) -> Result<ExecutionReceipt, String> {
        // Passing evidence only from a confirmed Succeeded attempt: never
        // from Reconciling, Unknown, or anything still in flight.
        if !record.state().may_emit_success() {
            return Err(format!(
                "refusing to sign a receipt: attempt {} is {}, not succeeded",
                record.execution_id,
                record.state()
            ));
        }
        let step_results: Vec<ReceiptStepResult> = record
            .steps
            .iter()
            .map(|s| ReceiptStepResult {
                step_id: s.step_id.clone(),
                status: s.status,
                exit_code: s.exit_code,
                started_at: s.started_at.unwrap_or(0),
                finished_at: s.finished_at.unwrap_or(0),
            })
            .collect();

        let payload = ReceiptPayload {
            schema: RECEIPT_SCHEMA.to_string(),
            algorithm: RECEIPT_ALGORITHM.to_string(),
            issuer: self.issuer.clone(),
            key_id: self.key_id.clone(),
            project_id: record.project_id.clone(),
            source_oid: record.manifest.source_oid.clone(),
            object_format: record.manifest.object_format.clone(),
            execution_id: record.execution_id,
            attempt_id: record.execution_id,
            manifest_digest: record.manifest_digest.clone(),
            policy_version: record.manifest.policy_version.clone(),
            required_step_results: step_results,
            build: record.manifest.build.clone(),
            platform: record
                .manifest
                .build
                .as_ref()
                .map(|b| b.platform.clone())
                .unwrap_or_else(|| "linux/amd64".to_string()),
            execution_profile: record.manifest.execution_profile.clone(),
            created_at: now,
            started_at: record.started_at.unwrap_or(record.created_at),
            finished_at: record.finished_at.unwrap_or(now),
            outcome: "succeeded".to_string(),
            cleanup_confirmed,
        };

        // Public manifest published alongside without secrets (§7.2)
        let public_manifest = Some(record.manifest.clone());
        self.sign_payload(&payload, public_manifest)
    }
}

/// Validate that the receipt key is distinct from TLS credentials, trunk-push SSH key, and node pairing keys (§7.2, AC1).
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
        others.push(("Node pairing key", p));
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

        // Compare contents if both exist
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

/// Verify an execution receipt against registered project gate policy (§7.2, §7.3, AC3, AC4, AC5).
pub fn verify_receipt(
    receipt: &ExecutionReceipt,
    project: &RegisteredProject,
    expected_source_oid: &str,
    expected_object_format: &str,
    now: u64,
) -> Result<(), ReceiptVerificationError> {
    // 1. Schema check
    if receipt.schema != RECEIPT_SCHEMA {
        return Err(ReceiptVerificationError::UnsupportedSchema(
            receipt.schema.clone(),
        ));
    }

    // 2. Algorithm check
    if receipt.algorithm != RECEIPT_ALGORITHM {
        return Err(ReceiptVerificationError::UnsupportedAlgorithm(
            receipt.algorithm.clone(),
        ));
    }

    // 3. Revocation check
    if let Some(revoked) = project
        .revoked_keys
        .iter()
        .find(|r| r.key_id == receipt.key_id)
    {
        return Err(ReceiptVerificationError::KeyRevoked {
            key_id: revoked.key_id.clone(),
            revoked_at: revoked.revoked_at,
            reason: revoked.reason.clone(),
        });
    }

    // 4. Allowlist check
    let trusted = project
        .trusted_executors
        .iter()
        .find(|t| t.key_id == receipt.key_id)
        .ok_or_else(|| ReceiptVerificationError::UntrustedExecutor(receipt.key_id.clone()))?;

    // 5. Profile allowlist check
    if !trusted.allowed_profiles.is_empty()
        && !trusted
            .allowed_profiles
            .contains(&receipt.execution_profile)
    {
        return Err(ReceiptVerificationError::DisallowedProfile {
            profile: receipt.execution_profile.clone(),
            key_id: receipt.key_id.clone(),
        });
    }

    // 6. Freshness check
    if let Some(max_age) = project.receipt_freshness_seconds {
        // Clock skew tolerance: 300 seconds
        if receipt.created_at > now.saturating_add(300) {
            return Err(ReceiptVerificationError::FutureTimestamp {
                created_at: receipt.created_at,
                now,
            });
        }
        if now > receipt.created_at.saturating_add(max_age) {
            return Err(ReceiptVerificationError::StaleReceipt {
                created_at: receipt.created_at,
                now,
                max_age,
            });
        }
    }

    // 7. Project and object bindings
    if receipt.project_id != project.project_id {
        return Err(ReceiptVerificationError::ProjectMismatch {
            receipt_project: receipt.project_id.clone(),
            expected_project: project.project_id.clone(),
        });
    }
    if receipt.source_oid != expected_source_oid {
        return Err(ReceiptVerificationError::SourceMismatch {
            receipt_oid: receipt.source_oid.clone(),
            expected_oid: expected_source_oid.to_string(),
        });
    }
    if receipt.object_format != expected_object_format {
        return Err(ReceiptVerificationError::ObjectFormatMismatch {
            receipt_format: receipt.object_format.clone(),
            expected_format: expected_object_format.to_string(),
        });
    }

    // 8. Outcome and cleanup checks
    if receipt.outcome != "succeeded" {
        return Err(ReceiptVerificationError::OutcomeNotSucceeded(
            receipt.outcome.clone(),
        ));
    }
    if !receipt.cleanup_confirmed {
        return Err(ReceiptVerificationError::CleanupNotConfirmed);
    }

    // 9. Public manifest semantics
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
    if receipt.manifest_digest != computed_digest {
        return Err(ReceiptVerificationError::ManifestDigestMismatch {
            receipt_digest: receipt.manifest_digest.clone(),
            computed_digest,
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

    if receipt.policy_version != project.policy_version {
        return Err(ReceiptVerificationError::PolicyVersionMismatch {
            receipt_version: receipt.policy_version.clone(),
            expected_version: project.policy_version.clone(),
        });
    }

    if manifest.policy_version != project.policy_version {
        return Err(ReceiptVerificationError::PolicyVersionMismatch {
            receipt_version: manifest.policy_version.clone(),
            expected_version: project.policy_version.clone(),
        });
    }

    // 10. Required steps verification
    let expected_step_ids: Vec<String> = project
        .gate_workflow
        .steps
        .iter()
        .map(|s| s.id.clone())
        .collect();
    let receipt_step_ids: Vec<String> = receipt
        .required_step_results
        .iter()
        .map(|s| s.step_id.clone())
        .collect();

    if expected_step_ids != receipt_step_ids {
        return Err(ReceiptVerificationError::StepSequenceMismatch {
            expected: expected_step_ids.clone(),
            got: receipt_step_ids.clone(),
        });
    }

    let require_command_match = project.policy_adoption.is_none()
        || !project
            .policy_adoption
            .as_ref()
            .unwrap()
            .adopt_source_workflow;
    if require_command_match {
        for expected_step in &project.gate_workflow.steps {
            if let Some(m_step) = manifest.steps.iter().find(|s| s.id == expected_step.id) {
                if m_step.command != expected_step.command {
                    return Err(ReceiptVerificationError::StepCommandMismatch {
                        step_id: expected_step.id.clone(),
                        receipt_command: m_step.command.clone(),
                        expected_command: expected_step.command.clone(),
                    });
                }
            }
        }
    }

    for step in &receipt.required_step_results {
        if step.status != AttemptStepStatus::Succeeded || step.exit_code != Some(0) {
            return Err(ReceiptVerificationError::StepNotSucceeded {
                step_id: step.step_id.clone(),
                status: step.status,
                exit_code: step.exit_code,
            });
        }
    }

    // 11. Build provenance alignment
    if receipt.build != manifest.build {
        return Err(ReceiptVerificationError::BuildProvenanceMismatch {
            receipt_build: Box::new(receipt.build.clone()),
            manifest_build: Box::new(manifest.build.clone()),
        });
    }

    // 12. Ed25519 signature verification
    let pk_bytes = hex_decode(&trusted.public_key).map_err(|e| {
        ReceiptVerificationError::InvalidSignature(format!("invalid public key hex: {}", e))
    })?;
    let unparsed = UnparsedPublicKey::new(&ED25519, &pk_bytes);
    let signed_msg = receipt
        .signed_message()
        .map_err(|e| ReceiptVerificationError::Canonicalization(e.to_string()))?;
    let sig_bytes = hex_decode(&receipt.signature).map_err(|e| {
        ReceiptVerificationError::InvalidSignature(format!("invalid signature hex: {}", e))
    })?;

    unparsed.verify(&signed_msg, &sig_bytes).map_err(|e| {
        ReceiptVerificationError::InvalidSignature(format!(
            "Ed25519 signature verification failed: {}",
            e
        ))
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_flowd_protocol::{
        AncestryRule, ManifestStep, OperationId, RegisteredWorkflow, RevokedKey, TrustedExecutor,
    };

    fn sample_project(key_id: &str, pk_hex: &str) -> RegisteredProject {
        RegisteredProject {
            project_id: "ctl".to_string(),
            repository: "/var/lib/flowd/repos/ctl".to_string(),
            protected_destination: "refs/heads/main".to_string(),
            allowed_staging_refs: vec!["refs/staging/*".to_string()],
            gate_workflow: RegisteredWorkflow {
                name: "ci".to_string(),
                steps: vec![
                    ManifestStep {
                        id: "build".to_string(),
                        command: "cargo build".to_string(),
                        timeout_seconds: Some(600),
                    },
                    ManifestStep {
                        id: "test".to_string(),
                        command: "cargo test".to_string(),
                        timeout_seconds: Some(1200),
                    },
                ],
            },
            policy_adoption: None,
            execution_profile: "ci-unprivileged".to_string(),
            image: "rust:1.80".to_string(),
            builder_image: "docker:cli".to_string(),
            builder_platform: "linux/amd64".to_string(),
            secrets: Vec::new(),
            mounts: Vec::new(),
            network_rules: Vec::new(),
            allowed_parameters: Vec::new(),
            defaults: forge_flowd_protocol::ManifestDefaults {
                max_runtime_seconds: 3600,
                lease_seconds: 600,
                max_attempt_duration_seconds: 14400,
            },
            runtime_limits: forge_flowd_protocol::ResourceLimits::default(),
            policy_version: "v1".to_string(),
            allow_submodules: false,
            trusted_executors: vec![TrustedExecutor {
                key_id: key_id.to_string(),
                public_key: pk_hex.to_string(),
                allowed_profiles: vec!["ci-unprivileged".to_string()],
            }],
            revoked_keys: Vec::new(),
            receipt_freshness_seconds: Some(86400),
            ancestry_rule: Some(AncestryRule::FastForwardOrMerge),
        }
    }

    #[test]
    fn receipt_key_generation_signing_and_verification() {
        let key = ReceiptKey::generate("exec-key-1", "node-1/executor").unwrap();
        let project = sample_project("exec-key-1", &key.public_key_hex());

        let source_oid = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        let manifest = ExecutionManifest {
            project_id: "ctl".to_string(),
            source_oid: source_oid.to_string(),
            object_format: "sha1".to_string(),
            gate_eligible: true,
            required_step_ids: vec!["build".to_string(), "test".to_string()],
            steps: vec![
                ManifestStep {
                    id: "build".to_string(),
                    command: "cargo build".to_string(),
                    timeout_seconds: Some(600),
                },
                ManifestStep {
                    id: "test".to_string(),
                    command: "cargo test".to_string(),
                    timeout_seconds: Some(1200),
                },
            ],
            execution_profile: "ci-unprivileged".to_string(),
            policy_version: "v1".to_string(),
            ..ExecutionManifest::default()
        };
        let manifest_digest = manifest.digest().unwrap();

        let payload = ReceiptPayload {
            schema: RECEIPT_SCHEMA.to_string(),
            algorithm: RECEIPT_ALGORITHM.to_string(),
            issuer: key.issuer().to_string(),
            key_id: key.key_id().to_string(),
            project_id: "ctl".to_string(),
            source_oid: source_oid.to_string(),
            object_format: "sha1".to_string(),
            execution_id: OperationId::new(),
            attempt_id: OperationId::new(),
            manifest_digest,
            policy_version: "v1".to_string(),
            required_step_results: vec![
                ReceiptStepResult {
                    step_id: "build".to_string(),
                    status: AttemptStepStatus::Succeeded,
                    exit_code: Some(0),
                    started_at: 100,
                    finished_at: 150,
                },
                ReceiptStepResult {
                    step_id: "test".to_string(),
                    status: AttemptStepStatus::Succeeded,
                    exit_code: Some(0),
                    started_at: 151,
                    finished_at: 200,
                },
            ],
            build: None,
            platform: "linux/amd64".to_string(),
            execution_profile: "ci-unprivileged".to_string(),
            created_at: 210,
            started_at: 90,
            finished_at: 205,
            outcome: "succeeded".to_string(),
            cleanup_confirmed: true,
        };

        let receipt = key.sign_payload(&payload, Some(manifest)).unwrap();

        // Verification succeeds
        verify_receipt(&receipt, &project, source_oid, "sha1", 215).unwrap();

        // 1. Altered signature fails
        let mut bad_sig = receipt.clone();
        bad_sig.signature = hex_encode(&[0xaa; 64]);
        assert!(matches!(
            verify_receipt(&bad_sig, &project, source_oid, "sha1", 215),
            Err(ReceiptVerificationError::InvalidSignature(_))
        ));

        // 2. Tampered source OID fails
        let mut tampered = receipt.clone();
        tampered.source_oid = "0000000000000000000000000000000000000000".to_string();
        assert!(matches!(
            verify_receipt(&tampered, &project, source_oid, "sha1", 215),
            Err(ReceiptVerificationError::SourceMismatch { .. })
        ));

        // 3. Stale receipt fails
        assert!(matches!(
            verify_receipt(&receipt, &project, source_oid, "sha1", 210 + 90000),
            Err(ReceiptVerificationError::StaleReceipt { .. })
        ));

        // 4. Revoked key fails
        let mut revoked_project = project.clone();
        revoked_project.revoked_keys.push(RevokedKey {
            key_id: "exec-key-1".to_string(),
            revoked_at: 200,
            reason: "emergency key rotation".to_string(),
        });
        assert!(matches!(
            verify_receipt(&receipt, &revoked_project, source_oid, "sha1", 215),
            Err(ReceiptVerificationError::KeyRevoked { .. })
        ));

        // 5. Developer mutable-workspace run (not gate-eligible) fails
        let mut non_gate_receipt = receipt.clone();
        let mut non_gate_manifest = non_gate_receipt.manifest.take().unwrap();
        non_gate_manifest.gate_eligible = false;
        non_gate_receipt.manifest = Some(non_gate_manifest);
        assert!(matches!(
            verify_receipt(&non_gate_receipt, &project, source_oid, "sha1", 215),
            Err(ReceiptVerificationError::NotGateEligible)
        ));

        // 6. Cleanup not confirmed fails
        let mut no_cleanup = receipt.clone();
        no_cleanup.cleanup_confirmed = false;
        assert!(matches!(
            verify_receipt(&no_cleanup, &project, source_oid, "sha1", 215),
            Err(ReceiptVerificationError::CleanupNotConfirmed)
        ));

        // 7. Policy version mismatch fails (e.g. updating project policy to v2)
        let mut v2_project = project.clone();
        v2_project.policy_version = "v2".to_string();
        assert!(matches!(
            verify_receipt(&receipt, &v2_project, source_oid, "sha1", 215),
            Err(ReceiptVerificationError::PolicyVersionMismatch { .. })
        ));

        // 8. Command mismatch fails (e.g. changed test command in policy without updating version)
        let mut modified_cmd_project = project.clone();
        modified_cmd_project.gate_workflow.steps[1].command = "cargo test --release".to_string();
        assert!(matches!(
            verify_receipt(&receipt, &modified_cmd_project, source_oid, "sha1", 215),
            Err(ReceiptVerificationError::StepCommandMismatch { .. })
        ));
    }

    #[test]
    fn key_distinctness_enforcement() {
        let temp = tempfile::tempdir().unwrap();
        let rk = temp.path().join("receipt.key");
        let tls = temp.path().join("tls.key");
        let ssh = temp.path().join("id_ed25519");

        std::fs::write(&rk, "key-material-1").unwrap();
        std::fs::write(&tls, "key-material-2").unwrap();
        std::fs::write(&ssh, "key-material-1").unwrap(); // Duplicate!

        // Distinct check between rk and tls passes
        assert!(check_key_distinctness(Some(&rk), None, Some(&tls), None, None).is_ok());

        // Same path fails
        assert!(check_key_distinctness(Some(&rk), None, Some(&rk), None, None).is_err());

        // Duplicate content fails
        assert!(check_key_distinctness(Some(&rk), None, None, Some(&ssh), None).is_err());
    }
}
