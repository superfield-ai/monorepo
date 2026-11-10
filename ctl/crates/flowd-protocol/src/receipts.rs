//! Execution receipts, peer evidence bindings, and protected push types (§7.2, §7.3).

use crate::receipt_canon::{self, ReceiptCanonError};
use crate::{AttemptStepStatus, BuildProvenance, ExecutionManifest, InstallProfile, OperationId};
use serde::{Deserialize, Serialize};

/// Schema name of canonical execution receipts (`receipt_canon`).
pub use crate::receipt_canon::RECEIPT_SCHEMA;

/// Domain separation prefix for receipt signatures (`receipt_canon`).
pub use crate::receipt_canon::RECEIPT_DOMAIN_PREFIX;

/// Algorithm for execution receipt signatures (§7.2).
pub const RECEIPT_ALGORITHM: &str = "ed25519";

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

/// The canonical receipt payload before signature (`signed-receipts`).
///
/// Covers one whole attempt: project, candidate object, expected trunk tip,
/// attempt id, the full resolved manifest (digest, format and schema),
/// ordered required step results, platform, execution profile, install
/// profile, policy revision and the issuer's receipt key id. Every field is
/// required; see `receipt_canon` for the absent/default rules and the
/// duplicate/unknown-field rejection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptPayload {
    /// [`RECEIPT_SCHEMA`]: context string and payload version.
    pub schema: String,
    /// [`RECEIPT_ALGORITHM`].
    pub algorithm: String,
    /// [`crate::jcs::JCS_VERSION`] the payload was canonicalized under.
    pub canon_version: u32,
    /// The issuing installation.
    pub issuer: String,
    /// The issuer's receipt key id; the verifier resolves it in the
    /// project's trusted key set and refuses any key not listed there.
    pub key_id: String,
    pub project_id: String,
    /// The candidate object (commit) the attempt tested.
    pub source_oid: String,
    pub object_format: String,
    /// The protected destination's tip the candidate was verified against.
    /// Empty when the attempt verified no candidate binding.
    pub expected_trunk_oid: String,
    pub execution_id: OperationId,
    pub attempt_id: OperationId,
    /// Digest of the full resolved manifest (`ExecutionManifest::digest`).
    pub manifest_digest: String,
    pub manifest_format: u32,
    pub manifest_schema: String,
    /// The policy revision the manifest was resolved under.
    pub policy_version: String,
    /// Every required step of this one attempt, in manifest order.
    pub required_step_results: Vec<ReceiptStepResult>,
    pub build: Option<BuildProvenance>,
    pub platform: String,
    pub execution_profile: String,
    /// The install profile the issuing node qualified for: a `developer`
    /// receipt verifies but never satisfies a protected gate.
    pub install_profile: InstallProfile,
    pub created_at: u64,
    pub started_at: u64,
    pub finished_at: u64,
    pub outcome: String,
    pub cleanup_confirmed: bool,
}

impl ReceiptPayload {
    /// JCS canonical representation of the receipt payload.
    pub fn canonical_json(&self) -> Result<String, ReceiptCanonError> {
        receipt_canon::canonical_json(self)
    }

    /// Domain-separated message signed by the dedicated Ed25519 key.
    pub fn signed_message(&self) -> Result<Vec<u8>, ReceiptCanonError> {
        receipt_canon::signed_message(self)
    }

    /// `sha256:` digest of the canonical payload bytes.
    pub fn digest(&self) -> Result<String, ReceiptCanonError> {
        receipt_canon::payload_digest(self)
    }
}

/// A signed complete-attempt execution receipt (§7.2, `signed-receipts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionReceipt {
    /// The signed payload, exactly as canonicalized.
    pub payload: ReceiptPayload,
    /// Hex-encoded Ed25519 signature over `RECEIPT_DOMAIN_PREFIX` + canonical JCS payload.
    pub signature: String,
    /// The public manifest published alongside the receipt, without secrets (§7.2).
    #[serde(default)]
    pub manifest: Option<ExecutionManifest>,
}

impl ExecutionReceipt {
    pub fn payload(&self) -> &ReceiptPayload {
        &self.payload
    }

    pub fn canonical_payload_json(&self) -> Result<String, ReceiptCanonError> {
        self.payload.canonical_json()
    }

    pub fn signed_message(&self) -> Result<Vec<u8>, ReceiptCanonError> {
        self.payload.signed_message()
    }

    /// `sha256:` digest of the canonical payload bytes.
    pub fn digest(&self) -> Result<String, ReceiptCanonError> {
        self.payload.digest()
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
    /// No push was attempted or the push failed, and the work landed on the
    /// caller's local trunk anyway (`merge-lands-without-push-credential`).
    /// `forgectl backup` is the retry.
    Pending,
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
    #[error(
        "executor key is retired: key {key_id} retired at {retired_at}; receipt created_at \
         {created_at}; {detail}"
    )]
    KeyRetired {
        key_id: String,
        retired_at: u64,
        created_at: u64,
        detail: String,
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
    #[error("manifest does not match the pinned merge policy: {0}")]
    PolicyPin(#[from] crate::policy_pin::PolicyPinError),
    #[error(
        "gate flow path mismatch: the manifest read '{receipt_path}', the registered project pins '{expected_path}'"
    )]
    FlowPathMismatch {
        receipt_path: String,
        expected_path: String,
    },
    #[error(
        "gate flow digest mismatch: the manifest read a file with digest '{receipt_digest}', the registered project pins '{expected_digest}'"
    )]
    FlowDigestMismatch {
        receipt_digest: String,
        expected_digest: String,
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
    #[error("unsupported canonicalization version: {0}")]
    UnsupportedCanonVersion(u32),
    #[error(
        "expected trunk mismatch: receipt bound '{receipt_trunk}', gate expects '{expected_trunk}'"
    )]
    TrunkMismatch {
        receipt_trunk: String,
        expected_trunk: String,
    },
    #[error("manifest format mismatch: receipt has {receipt_format}/'{receipt_schema}', manifest has {manifest_format}/'{manifest_schema}'")]
    ManifestFormatMismatch {
        receipt_format: u32,
        receipt_schema: String,
        manifest_format: u32,
        manifest_schema: String,
    },
    #[error("receipt was issued by a '{0}' install profile and cannot satisfy a protected gate")]
    InstallProfileNotProtected(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_receipt_and_push_record_roundtrip() {
        let op_id = OperationId::new();
        let payload = crate::receipt_canon::vectors::fixed_payload();
        let msg = payload.signed_message().unwrap();
        assert!(msg.starts_with(RECEIPT_DOMAIN_PREFIX));
        assert!(msg.len() > RECEIPT_DOMAIN_PREFIX.len());

        let receipt = ExecutionReceipt {
            payload,
            signature: "deadbeef".to_string(),
            manifest: None,
        };
        let json = serde_json::to_string(&receipt).unwrap();
        let parsed: ExecutionReceipt = serde_json::from_str(&json).unwrap();
        assert_eq!(receipt, parsed);
        // An unknown field at the receipt level is refused too.
        let json = json.replacen("\"signature\"", "\"extra\":1,\"signature\"", 1);
        assert!(serde_json::from_str::<ExecutionReceipt>(&json).is_err());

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
