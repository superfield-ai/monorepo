//! Canonical bytes of an execution receipt (`signed-receipts`).
//!
//! The receipt payload is the one thing a receipt signature commits to, so
//! its bytes are produced here and nowhere else:
//!
//! 1. the payload is serialized to a JSON value and canonicalized through
//!    the in-repo RFC 8785 canonicalizer ([`crate::jcs`], restricted layer:
//!    bounded integers), the canonicalization `docs/flowd-transports.md`
//!    §7.1 already selected;
//! 2. the signed message is the domain separator
//!    [`RECEIPT_DOMAIN_PREFIX`] — the fixed context string
//!    [`RECEIPT_CONTEXT`], the payload version [`RECEIPT_PAYLOAD_VERSION`]
//!    and a NUL byte — followed by those canonical bytes;
//! 3. the receipt digest is `sha256:` of the canonical bytes alone.
//!
//! ## Security fields: duplicates, unknowns, absence
//!
//! - [`parse_payload`] is the only entry point for payload *text* from
//!   outside this process. It parses through [`jcs::canonicalize_text`],
//!   which rejects duplicate object keys (I-JSON), and then deserializes
//!   into [`ReceiptPayload`], whose `deny_unknown_fields` rejects any member
//!   the payload version does not define. A receipt that smuggles an
//!   unknown or repeated security field fails before any signature check.
//! - Every payload field is required. There are no serde defaults on the
//!   payload: an absent field is a parse error, never a silently defaulted
//!   value. The two fields with an explicit "not bound" spelling are
//!   `expected_trunk_oid` (empty string: the attempt verified no candidate
//!   binding, so the gate checks the live trunk itself) and `build`
//!   (`null`: no confined builder ran). Both spellings are canonical bytes
//!   and therefore signed.
//! - `canon_version` pins [`jcs::JCS_VERSION`]; a payload canonicalized by
//!   a future canonicalizer is refused rather than reinterpreted.
//! - Nothing here is a secret: the payload binds names, ids, digests and
//!   statuses only. The manifest travels beside the receipt and carries only
//!   secret *references* ([`crate::SecretReference`]).
//!
//! Golden vectors for a fixed payload (canonical bytes and digest) are
//! pinned in this module's tests; the signature vector over the same
//! payload with a fixed test key is pinned in `crates/flowd/src/receipt.rs`,
//! where the signing implementation lives. Canonicalization drift fails
//! both.

use crate::jcs;
use crate::receipts::{ReceiptPayload, RECEIPT_ALGORITHM};

/// The fixed domain-separation context string of execution receipts.
pub const RECEIPT_CONTEXT: &str = "flowd.execution-receipt";

/// Version of the receipt payload layout. Bump when a field is added,
/// removed or re-typed; the schema string and domain prefix follow it.
pub const RECEIPT_PAYLOAD_VERSION: u32 = 2;

/// Schema name of canonical execution receipts: context + payload version.
pub const RECEIPT_SCHEMA: &str = "flowd.execution-receipt.v2";

/// Domain separation prefix for receipt signatures: the schema name
/// followed by a NUL byte, then the canonical payload bytes.
pub const RECEIPT_DOMAIN_PREFIX: &[u8] = b"flowd.execution-receipt.v2\0";

/// Errors from receipt canonicalization or payload parsing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReceiptCanonError {
    #[error("receipt canonicalization: {0}")]
    Jcs(#[from] jcs::JcsError),
    #[error("receipt payload rejected: {0}")]
    Payload(String),
    #[error("unsupported receipt schema: {0}")]
    UnsupportedSchema(String),
    #[error("unsupported receipt algorithm: {0}")]
    UnsupportedAlgorithm(String),
    #[error("unsupported receipt canonicalization version: {0}")]
    UnsupportedCanonVersion(u32),
}

/// The canonical JCS text of `payload` (restricted layer).
pub fn canonical_json(payload: &ReceiptPayload) -> Result<String, ReceiptCanonError> {
    let value =
        serde_json::to_value(payload).map_err(|e| jcs::JcsError::Unsupported(e.to_string()))?;
    Ok(jcs::canonicalize_restricted(&value)?)
}

/// The canonical bytes of `payload`: the UTF-8 of [`canonical_json`].
pub fn canonical_bytes(payload: &ReceiptPayload) -> Result<Vec<u8>, ReceiptCanonError> {
    Ok(canonical_json(payload)?.into_bytes())
}

/// The domain-separated message a receipt key signs and a verifier checks:
/// [`RECEIPT_DOMAIN_PREFIX`] followed by the canonical bytes.
pub fn signed_message(payload: &ReceiptPayload) -> Result<Vec<u8>, ReceiptCanonError> {
    let canonical = canonical_bytes(payload)?;
    let mut msg = Vec::with_capacity(RECEIPT_DOMAIN_PREFIX.len() + canonical.len());
    msg.extend_from_slice(RECEIPT_DOMAIN_PREFIX);
    msg.extend_from_slice(&canonical);
    Ok(msg)
}

/// `sha256:` digest of the canonical payload bytes — the receipt digest
/// the push record and ledger refer to.
pub fn payload_digest(payload: &ReceiptPayload) -> Result<String, ReceiptCanonError> {
    Ok(jcs::digest(&canonical_json(payload)?))
}

/// The schema, algorithm and canonicalizer version a payload must carry.
pub fn check_versions(payload: &ReceiptPayload) -> Result<(), ReceiptCanonError> {
    if payload.schema != RECEIPT_SCHEMA {
        return Err(ReceiptCanonError::UnsupportedSchema(payload.schema.clone()));
    }
    if payload.algorithm != RECEIPT_ALGORITHM {
        return Err(ReceiptCanonError::UnsupportedAlgorithm(
            payload.algorithm.clone(),
        ));
    }
    if payload.canon_version != jcs::JCS_VERSION {
        return Err(ReceiptCanonError::UnsupportedCanonVersion(
            payload.canon_version,
        ));
    }
    Ok(())
}

/// Parse receipt payload text from outside this process.
///
/// Rejects duplicate keys (through [`jcs::canonicalize_text`]), unknown and
/// missing fields (through the payload's strict serde layout), and a
/// schema, algorithm or canonicalizer version this build does not emit.
pub fn parse_payload(text: &str) -> Result<ReceiptPayload, ReceiptCanonError> {
    let canonical = jcs::canonicalize_text(text)?;
    let payload: ReceiptPayload =
        serde_json::from_str(&canonical).map_err(|e| ReceiptCanonError::Payload(e.to_string()))?;
    check_versions(&payload)?;
    // The parsed payload must re-canonicalize to the same bytes: a payload
    // that canonicalizes differently after a round trip would let two
    // readers disagree on what was signed.
    let again = canonical_json(&payload)?;
    if again != canonical {
        return Err(ReceiptCanonError::Payload(
            "payload does not round-trip through canonicalization".to_string(),
        ));
    }
    Ok(payload)
}

/// The fixed payload every golden vector is computed over, and the pinned
/// canonical bytes and digest. Public so the signing crate pins its
/// signature vector over the same payload.
pub mod vectors {
    use crate::receipts::{ReceiptPayload, ReceiptStepResult, RECEIPT_ALGORITHM};
    use crate::{AttemptStepStatus, BuildProvenance, InstallProfile, OperationId};

    pub fn fixed_operation_id() -> OperationId {
        OperationId::from_uuid(
            uuid::Uuid::parse_str("0f6a4b4e-3c2d-4e1f-8a9b-1c2d3e4f5a6b").unwrap(),
        )
    }

    pub fn fixed_payload() -> ReceiptPayload {
        ReceiptPayload {
            schema: super::RECEIPT_SCHEMA.to_string(),
            algorithm: RECEIPT_ALGORITHM.to_string(),
            canon_version: crate::jcs::JCS_VERSION,
            issuer: "installation-42".to_string(),
            key_id: "rk-0123456789abcdef".to_string(),
            project_id: "ctl".to_string(),
            source_oid: "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string(),
            object_format: "sha1".to_string(),
            expected_trunk_oid: "67a3e0b2e2d6b0a68da561a34d5cfad5f9215014".to_string(),
            execution_id: fixed_operation_id(),
            attempt_id: fixed_operation_id(),
            manifest_digest:
                "sha256:0000000000000000000000000000000000000000000000000000000000000001"
                    .to_string(),
            manifest_format: crate::EXECUTION_MANIFEST_FORMAT,
            manifest_schema: crate::EXECUTION_MANIFEST_SCHEMA.to_string(),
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
            build: Some(BuildProvenance {
                recipe_digest: "sha256:ab".to_string(),
                context: ".".to_string(),
                base_image: "rust:1.80".to_string(),
                result_image: "flowd-build:1".to_string(),
                result_digest: None,
                entrypoint: vec![],
                platform: "linux/amd64".to_string(),
            }),
            platform: "linux/amd64".to_string(),
            execution_profile: "ci-small".to_string(),
            install_profile: InstallProfile::Protected,
            created_at: 210,
            started_at: 90,
            finished_at: 205,
            outcome: "succeeded".to_string(),
            cleanup_confirmed: true,
        }
    }

    /// Golden canonical bytes of [`fixed_payload`].
    pub const GOLDEN_CANONICAL: &str = concat!(
        r#"{"algorithm":"ed25519","attempt_id":"0f6a4b4e-3c2d-4e1f-8a9b-1c2d3e4f5a6b","#,
        r#""build":{"base_image":"rust:1.80","context":".","entrypoint":[],"platform":"linux/amd64","#,
        r#""recipe_digest":"sha256:ab","result_digest":null,"result_image":"flowd-build:1"},"#,
        r#""canon_version":1,"cleanup_confirmed":true,"created_at":210,"#,
        r#""execution_id":"0f6a4b4e-3c2d-4e1f-8a9b-1c2d3e4f5a6b","execution_profile":"ci-small","#,
        r#""expected_trunk_oid":"67a3e0b2e2d6b0a68da561a34d5cfad5f9215014","finished_at":205,"#,
        r#""install_profile":"protected","issuer":"installation-42","key_id":"rk-0123456789abcdef","#,
        r#""manifest_digest":"sha256:0000000000000000000000000000000000000000000000000000000000000001","#,
        r#""manifest_format":1,"manifest_schema":"flowd.execution-manifest.v1","object_format":"sha1","#,
        r#""outcome":"succeeded","platform":"linux/amd64","policy_version":"v1","project_id":"ctl","#,
        r#""required_step_results":[{"exit_code":0,"finished_at":150,"started_at":100,"status":"succeeded","step_id":"build"},"#,
        r#"{"exit_code":0,"finished_at":200,"started_at":151,"status":"succeeded","step_id":"test"}],"#,
        r#""schema":"flowd.execution-receipt.v2","source_oid":"4b825dc642cb6eb9a060e54bf8d69288fbee4904","#,
        r#""started_at":90}"#,
    );

    /// Golden `sha256:` digest of [`GOLDEN_CANONICAL`].
    pub const GOLDEN_DIGEST: &str =
        "sha256:7f66a9c1b90ff7847823cce9ee2297bfce55980c97db4b6092510737eeb970ff";
}

#[cfg(test)]
mod tests {
    use super::vectors::*;
    use super::*;

    #[test]
    fn golden_canonical_bytes_and_digest_are_pinned() {
        let payload = fixed_payload();
        let canonical = canonical_json(&payload).unwrap();
        assert_eq!(canonical, GOLDEN_CANONICAL, "canonical bytes drifted");
        assert_eq!(
            payload_digest(&payload).unwrap(),
            GOLDEN_DIGEST,
            "digest drifted"
        );
        let msg = signed_message(&payload).unwrap();
        assert!(msg.starts_with(RECEIPT_DOMAIN_PREFIX));
        assert_eq!(&msg[RECEIPT_DOMAIN_PREFIX.len()..], canonical.as_bytes());
        assert_eq!(
            RECEIPT_DOMAIN_PREFIX,
            format!("{RECEIPT_CONTEXT}.v{RECEIPT_PAYLOAD_VERSION}\0").as_bytes()
        );
        assert_eq!(
            RECEIPT_SCHEMA,
            format!("{RECEIPT_CONTEXT}.v{RECEIPT_PAYLOAD_VERSION}")
        );
    }

    #[test]
    fn parse_payload_round_trips_the_golden_bytes() {
        let parsed = parse_payload(GOLDEN_CANONICAL).unwrap();
        assert_eq!(parsed, fixed_payload());
        // Non-canonical spelling of the same payload parses to the same value.
        let pretty = serde_json::to_string_pretty(&fixed_payload()).unwrap();
        assert_eq!(parse_payload(&pretty).unwrap(), fixed_payload());
    }

    #[test]
    fn parse_payload_rejects_duplicate_unknown_and_missing_security_fields() {
        let dup = GOLDEN_CANONICAL.replacen(
            r#""outcome":"succeeded""#,
            r#""outcome":"failed","outcome":"succeeded""#,
            1,
        );
        assert!(matches!(
            parse_payload(&dup),
            Err(ReceiptCanonError::Jcs(jcs::JcsError::DuplicateKey(_)))
        ));

        let unknown =
            GOLDEN_CANONICAL.replacen(r#""started_at":90}"#, r#""started_at":90,"admin":true}"#, 1);
        assert!(matches!(
            parse_payload(&unknown),
            Err(ReceiptCanonError::Payload(_))
        ));

        let unknown_step = GOLDEN_CANONICAL.replacen(
            r#""step_id":"build"}"#,
            r#""step_id":"build","retried":true}"#,
            1,
        );
        assert!(matches!(
            parse_payload(&unknown_step),
            Err(ReceiptCanonError::Payload(_))
        ));

        let missing = GOLDEN_CANONICAL.replacen(r#""install_profile":"protected","#, "", 1);
        assert!(matches!(
            parse_payload(&missing),
            Err(ReceiptCanonError::Payload(_))
        ));

        let wrong_schema = GOLDEN_CANONICAL.replacen(
            "flowd.execution-receipt.v2",
            "flowd.execution-receipt.v1",
            1,
        );
        assert!(matches!(
            parse_payload(&wrong_schema),
            Err(ReceiptCanonError::UnsupportedSchema(_))
        ));

        let wrong_canon =
            GOLDEN_CANONICAL.replacen(r#""canon_version":1"#, r#""canon_version":2"#, 1);
        assert!(matches!(
            parse_payload(&wrong_canon),
            Err(ReceiptCanonError::UnsupportedCanonVersion(2))
        ));
    }

    #[test]
    fn every_bound_field_changes_the_canonical_bytes() {
        let base = canonical_json(&fixed_payload()).unwrap();
        type Mutation = Box<dyn Fn(&mut ReceiptPayload)>;
        let variants: Vec<Mutation> = vec![
            Box::new(|p| p.project_id.push('x')),
            Box::new(|p| p.source_oid.push('0')),
            Box::new(|p| p.expected_trunk_oid.clear()),
            Box::new(|p| p.attempt_id = OperationIdHelper::other()),
            Box::new(|p| p.manifest_digest.push('f')),
            Box::new(|p| p.manifest_format += 1),
            Box::new(|p| p.required_step_results.swap(0, 1)),
            Box::new(|p| p.required_step_results.pop().map(drop).unwrap_or(())),
            Box::new(|p| p.platform = "linux/arm64".to_string()),
            Box::new(|p| p.execution_profile = "ci-large".to_string()),
            Box::new(|p| p.install_profile = crate::InstallProfile::Developer),
            Box::new(|p| p.policy_version = "v2".to_string()),
            Box::new(|p| p.key_id = "rk-other".to_string()),
            Box::new(|p| p.build = None),
            Box::new(|p| p.cleanup_confirmed = false),
            Box::new(|p| p.outcome = "failed".to_string()),
        ];
        for (i, mutate) in variants.iter().enumerate() {
            let mut p = fixed_payload();
            mutate(&mut p);
            assert_ne!(
                canonical_json(&p).unwrap(),
                base,
                "variant {i} left bytes unchanged"
            );
        }
    }

    struct OperationIdHelper;
    impl OperationIdHelper {
        fn other() -> crate::OperationId {
            crate::OperationId::from_uuid(
                uuid::Uuid::parse_str("ffffffff-3c2d-4e1f-8a9b-1c2d3e4f5a6b").unwrap(),
            )
        }
    }
}
