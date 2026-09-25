//! Execution receipts, peer evidence bindings, and protected push types (§7.2, §7.3).

use crate::jcs;
use crate::{AttemptStepStatus, BuildProvenance, ExecutionManifest, OperationId};
use serde::{Deserialize, Serialize};

/// Schema name of canonical execution receipts (§7.2).
pub const RECEIPT_SCHEMA: &str = "flowd.execution-receipt.v1";

/// Algorithm for execution receipt signatures (§7.2).
pub const RECEIPT_ALGORITHM: &str = "ed25519";

/// Domain separation prefix for receipt signatures (§7.2:
/// "Sign a domain-separated canonical payload (for example
/// flowd.execution-receipt.v1 followed by a NUL byte and the JCS payload)").
pub const RECEIPT_DOMAIN_PREFIX: &[u8] = b"flowd.execution-receipt.v1\0";

/// One policy-designated step result bound into an execution receipt (§7.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptStepResult {
    pub step_id: String,
    pub status: AttemptStepStatus,
    pub exit_code: Option<i32>,
    pub started_at: u64,
    pub finished_at: u64,
}

/// The canonical receipt payload before signature (§7.2).
///
/// Binds issuer and key ID, project, source object and object format, execution
/// and attempt IDs, resolved manifest digest, policy version, ordered required
/// step results, build/image provenance and platform, execution profile,
/// timestamps, final outcome, and attempt cleanup state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptPayload {
    pub schema: String,
    pub algorithm: String,
    pub issuer: String,
    pub key_id: String,
    pub project_id: String,
    pub source_oid: String,
    pub object_format: String,
    pub execution_id: OperationId,
    pub attempt_id: OperationId,
    pub manifest_digest: String,
    pub policy_version: String,
    pub required_step_results: Vec<ReceiptStepResult>,
    pub build: Option<BuildProvenance>,
    pub platform: String,
    pub execution_profile: String,
    pub created_at: u64,
    pub started_at: u64,
    pub finished_at: u64,
    pub outcome: String,
    pub cleanup_confirmed: bool,
}

impl ReceiptPayload {
    /// JCS canonical representation of the receipt payload.
    pub fn canonical_json(&self) -> Result<String, jcs::JcsError> {
        let value =
            serde_json::to_value(self).map_err(|e| jcs::JcsError::Unsupported(e.to_string()))?;
        jcs::canonicalize_restricted(&value)
    }

    /// Domain-separated message signed by the dedicated Ed25519 key.
    pub fn signed_message(&self) -> Result<Vec<u8>, jcs::JcsError> {
        let canonical = self.canonical_json()?;
        let mut msg = Vec::with_capacity(RECEIPT_DOMAIN_PREFIX.len() + canonical.len());
        msg.extend_from_slice(RECEIPT_DOMAIN_PREFIX);
        msg.extend_from_slice(canonical.as_bytes());
        Ok(msg)
    }
}

/// A signed complete-attempt execution receipt issued by a protected executor (§7.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionReceipt {
    pub schema: String,
    pub algorithm: String,
    pub issuer: String,
    pub key_id: String,
    pub project_id: String,
    pub source_oid: String,
    pub object_format: String,
    pub execution_id: OperationId,
    pub attempt_id: OperationId,
    pub manifest_digest: String,
    pub policy_version: String,
    pub required_step_results: Vec<ReceiptStepResult>,
    pub build: Option<BuildProvenance>,
    pub platform: String,
    pub execution_profile: String,
    pub created_at: u64,
    pub started_at: u64,
    pub finished_at: u64,
    pub outcome: String,
    pub cleanup_confirmed: bool,
    /// Hex-encoded Ed25519 signature over `RECEIPT_DOMAIN_PREFIX` + canonical JCS payload.
    pub signature: String,
    /// The public manifest published alongside the receipt, without secrets (§7.2).
    #[serde(default)]
    pub manifest: Option<ExecutionManifest>,
}

impl ExecutionReceipt {
    pub fn payload(&self) -> ReceiptPayload {
        ReceiptPayload {
            schema: self.schema.clone(),
            algorithm: self.algorithm.clone(),
            issuer: self.issuer.clone(),
            key_id: self.key_id.clone(),
            project_id: self.project_id.clone(),
            source_oid: self.source_oid.clone(),
            object_format: self.object_format.clone(),
            execution_id: self.execution_id,
            attempt_id: self.attempt_id,
            manifest_digest: self.manifest_digest.clone(),
            policy_version: self.policy_version.clone(),
            required_step_results: self.required_step_results.clone(),
            build: self.build.clone(),
            platform: self.platform.clone(),
            execution_profile: self.execution_profile.clone(),
            created_at: self.created_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
            outcome: self.outcome.clone(),
            cleanup_confirmed: self.cleanup_confirmed,
        }
    }

    pub fn canonical_payload_json(&self) -> Result<String, jcs::JcsError> {
        self.payload().canonical_json()
    }

    pub fn signed_message(&self) -> Result<Vec<u8>, jcs::JcsError> {
        self.payload().signed_message()
    }
}

/// An executor key explicitly allowlisted by project gate policy (§7.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedExecutor {
    pub key_id: String,
    /// Hex-encoded 32-byte Ed25519 public key.
    pub public_key: String,
    #[serde(default)]
    pub allowed_profiles: Vec<String>,
}

/// A revoked executor key (§7.2, §7.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevokedKey {
    pub key_id: String,
    #[serde(default)]
    pub revoked_at: u64,
    #[serde(default)]
    pub reason: String,
}

/// The configured ancestry rule for protected pushes (§7.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AncestryRule {
    FastForwardOnly,
    #[default]
    FastForwardOrMerge,
    ExactParent,
}

/// Status of an authorized push operation (§7.3, §8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushStatus {
    Authorized,
    Pushing,
    Succeeded,
    Conflict,
    Unknown,
    Failed,
    Refused,
}

/// Persisted push record for exact non-rewinding protected ref updates (§7.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushRecord {
    pub push_id: OperationId,
    pub session_id: String,
    pub project_id: String,
    pub feature_id: String,
    pub destination_ref: String,
    pub expected_old_oid: String,
    pub new_oid: String,
    pub decision: String,
    pub status: PushStatus,
    pub receipt_digest: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
    pub failure_reason: Option<String>,
}

/// Errors during gate verification of execution receipts (§7.2, §7.3).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReceiptVerificationError {
    #[error("unsupported schema: {0}")]
    UnsupportedSchema(String),
    #[error("unsupported algorithm: {0}")]
    UnsupportedAlgorithm(String),
    #[error("executor key is revoked: key {key_id} revoked at {revoked_at}: {reason}")]
    KeyRevoked {
        key_id: String,
        revoked_at: u64,
        reason: String,
    },
    #[error("untrusted executor key: {0}")]
    UntrustedExecutor(String),
    #[error("invalid signature: {0}")]
    InvalidSignature(String),
    #[error("execution profile '{profile}' is not allowlisted for executor key '{key_id}'")]
    DisallowedProfile { profile: String, key_id: String },
    #[error("receipt is stale: created_at {created_at}, now {now}, max age {max_age}s")]
    StaleReceipt {
        created_at: u64,
        now: u64,
        max_age: u64,
    },
    #[error("receipt timestamp is in the future: created_at {created_at}, now {now}")]
    FutureTimestamp { created_at: u64, now: u64 },
    #[error("project mismatch: receipt has '{receipt_project}', expected '{expected_project}'")]
    ProjectMismatch {
        receipt_project: String,
        expected_project: String,
    },
    #[error("source OID mismatch: receipt has '{receipt_oid}', expected '{expected_oid}'")]
    SourceMismatch {
        receipt_oid: String,
        expected_oid: String,
    },
    #[error(
        "object format mismatch: receipt has '{receipt_format}', expected '{expected_format}'"
    )]
    ObjectFormatMismatch {
        receipt_format: String,
        expected_format: String,
    },
    #[error("manifest missing for verification")]
    ManifestMissing,
    #[error(
        "manifest digest mismatch: receipt has '{receipt_digest}', computed '{computed_digest}'"
    )]
    ManifestDigestMismatch {
        receipt_digest: String,
        computed_digest: String,
    },
    #[error("manifest is not gate eligible (developer mutable-workspace run)")]
    NotGateEligible,
    #[error("step sequence mismatch: expected {expected:?}, got {got:?}")]
    StepSequenceMismatch {
        expected: Vec<String>,
        got: Vec<String>,
    },
    #[error(
        "policy version mismatch: receipt has '{receipt_version}', expected '{expected_version}'"
    )]
    PolicyVersionMismatch {
        receipt_version: String,
        expected_version: String,
    },
    #[error("step command mismatch for step '{step_id}': receipt has '{receipt_command}', expected '{expected_command}'")]
    StepCommandMismatch {
        step_id: String,
        receipt_command: String,
        expected_command: String,
    },
    #[error("step {step_id} failed or not succeeded: status {status:?}, exit code {exit_code:?}")]
    StepNotSucceeded {
        step_id: String,
        status: AttemptStepStatus,
        exit_code: Option<i32>,
    },
    #[error(
        "build provenance mismatch: receipt has {receipt_build:?}, manifest has {manifest_build:?}"
    )]
    BuildProvenanceMismatch {
        receipt_build: Box<Option<BuildProvenance>>,
        manifest_build: Box<Option<BuildProvenance>>,
    },
    #[error("attempt cleanup was not confirmed")]
    CleanupNotConfirmed,
    #[error("attempt outcome was not successful: {0}")]
    OutcomeNotSucceeded(String),
    #[error("canonicalization error: {0}")]
    Canonicalization(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_receipt_and_push_record_roundtrip() {
        let op_id = OperationId::new();
        let payload = ReceiptPayload {
            schema: RECEIPT_SCHEMA.to_string(),
            algorithm: RECEIPT_ALGORITHM.to_string(),
            issuer: "node-1/executor".to_string(),
            key_id: "exec-key-1".to_string(),
            project_id: "ctl".to_string(),
            source_oid: "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string(),
            object_format: "sha1".to_string(),
            execution_id: op_id,
            attempt_id: op_id,
            manifest_digest: "sha256:abc123".to_string(),
            policy_version: "v1".to_string(),
            required_step_results: vec![ReceiptStepResult {
                step_id: "test".to_string(),
                status: AttemptStepStatus::Succeeded,
                exit_code: Some(0),
                started_at: 100,
                finished_at: 120,
            }],
            build: None,
            platform: "linux/amd64".to_string(),
            execution_profile: "ci-unprivileged".to_string(),
            created_at: 130,
            started_at: 95,
            finished_at: 125,
            outcome: "succeeded".to_string(),
            cleanup_confirmed: true,
        };

        let msg = payload.signed_message().unwrap();
        assert!(msg.starts_with(RECEIPT_DOMAIN_PREFIX));
        assert!(msg.len() > RECEIPT_DOMAIN_PREFIX.len());

        let receipt = ExecutionReceipt {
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
            signature: "deadbeef".to_string(),
            manifest: None,
        };

        let json = serde_json::to_string(&receipt).unwrap();
        let parsed: ExecutionReceipt = serde_json::from_str(&json).unwrap();
        assert_eq!(receipt, parsed);

        let push = PushRecord {
            push_id: op_id,
            session_id: "sess-1".to_string(),
            project_id: "ctl".to_string(),
            feature_id: "feat-1".to_string(),
            destination_ref: "refs/heads/main".to_string(),
            expected_old_oid: "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string(),
            new_oid: "67a3e0b2e2d6b0a68da561a34d5cfad5f9215014".to_string(),
            decision: "authorized".to_string(),
            status: PushStatus::Pushing,
            receipt_digest: Some("sha256:fedcba".to_string()),
            created_at: 200,
            updated_at: 205,
            failure_reason: None,
        };

        let push_json = serde_json::to_string(&push).unwrap();
        let push_parsed: PushRecord = serde_json::from_str(&push_json).unwrap();
        assert_eq!(push, push_parsed);
    }
}
