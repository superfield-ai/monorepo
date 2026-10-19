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
    AttemptRecord, AttemptStepStatus, ExecutionManifest, ExecutionReceipt, InstallProfile,
    ReceiptPayload, ReceiptStepResult, ReceiptVerificationError, RegisteredProject,
    RECEIPT_ALGORITHM, RECEIPT_SCHEMA,
};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// File name of the receipt key under the custody directory.
pub const RECEIPT_KEY_FILE: &str = "receipt.key";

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

/// The key id a public key gets when none is configured: `rk-` plus the
/// first 16 hex characters of the SHA-256 of the raw public key bytes.
pub fn derive_key_id(public_key: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, public_key);
    format!("rk-{}", &hex_encode(digest.as_ref())[..16])
}

/// Where the receipt key lives for an install profile when `config.yaml`
/// names none: beside `config.yaml` for a protected install (owned by the
/// flowd account, `0600`), under the user's config dir for a developer one.
pub fn default_key_path(profile: InstallProfile, config_path: &Path) -> PathBuf {
    match profile {
        InstallProfile::Protected => config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/etc/flowd"))
            .join(RECEIPT_KEY_FILE),
        InstallProfile::Developer => {
            let path = developer_config_dir().join("flowd").join(RECEIPT_KEY_FILE);
            forge_core::test_home::guard_path(&path);
            path
        }
    }
}

fn developer_config_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            return p;
        }
    }
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".config"))
        .unwrap_or_else(|| PathBuf::from(".config"))
}

/// Dedicated Ed25519 signing key for execution receipts (§7.2).
#[derive(Clone)]
pub struct ReceiptKey {
    key_id: String,
    issuer: String,
    key_pair: Arc<Ed25519KeyPair>,
}

impl ReceiptKey {
    /// Generate a fresh random Ed25519 key pair.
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

    /// Construct from a 32-byte raw seed.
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

    /// Load from a file on disk (PKCS#8 document, raw 32-byte seed, or
    /// 64-char hex seed).
    pub fn load(
        path: &Path,
        key_id: impl Into<String>,
        issuer: impl Into<String>,
    ) -> Result<Self, String> {
        let bytes = std::fs::read(path)
            .map_err(|e| format!("failed to read receipt key at {}: {}", path.display(), e))?;
        if let Ok(kp) = Ed25519KeyPair::from_pkcs8(&bytes) {
            return Ok(Self {
                key_id: key_id.into(),
                issuer: issuer.into(),
                key_pair: Arc::new(kp),
            });
        }
        if bytes.len() == 32 {
            let mut seed = [0u8; 32];
            seed.copy_from_slice(&bytes);
            return Self::from_seed(&seed, key_id, issuer);
        }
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

    /// Load the receipt key at `path`, generating it on first use.
    ///
    /// A new key is written as a PKCS#8 document with mode `0600` into a
    /// `0700` directory; the key id is [`derive_key_id`] of the public key
    /// unless `key_id` names one. A key that already exists is never
    /// rewritten.
    pub fn load_or_generate(
        path: &Path,
        key_id: Option<&str>,
        issuer: impl Into<String>,
    ) -> Result<(Self, bool), String> {
        let issuer = issuer.into();
        if path.exists() {
            let key = Self::load(path, "", issuer)?;
            let id = key_id
                .map(str::to_string)
                .unwrap_or_else(|| derive_key_id(key.public_key_bytes()));
            return Ok((Self { key_id: id, ..key }, false));
        }
        let rng = SystemRandom::new();
        let doc = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|e| format!("failed to generate Ed25519 key: {}", e))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create key directory {}: {e}", dir.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
        }
        write_private(path, doc.as_ref())?;
        let key = Self::load(path, "", issuer)?;
        let id = key_id
            .map(str::to_string)
            .unwrap_or_else(|| derive_key_id(key.public_key_bytes()));
        Ok((Self { key_id: id, ..key }, true))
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

    /// Sign arbitrary caller-framed bytes (the release-tag receipt frames its
    /// own domain-separated message). Returns the raw signature, hex-encoded.
    pub fn sign_bytes(&self, message: &[u8]) -> String {
        hex_encode(self.key_pair.sign(message).as_ref())
    }

    /// Sign the domain-separated canonical payload.
    pub fn sign_payload(
        &self,
        payload: &ReceiptPayload,
        manifest: Option<ExecutionManifest>,
    ) -> Result<ExecutionReceipt, String> {
        forge_flowd_protocol::receipt_canon::check_versions(payload).map_err(|e| e.to_string())?;
        let msg = payload
            .signed_message()
            .map_err(|e| format!("canonicalization error: {}", e))?;
        let sig = self.key_pair.sign(&msg);
        Ok(ExecutionReceipt {
            payload: payload.clone(),
            signature: hex_encode(sig.as_ref()),
            manifest,
        })
    }

    /// Construct and sign a receipt for one whole attempt that reached
    /// `Succeeded` with its cleanup confirmed. Any other state, or an
    /// unconfirmed cleanup, is refused: a receipt is passing evidence.
    pub fn sign_attempt(
        &self,
        record: &AttemptRecord,
        now: u64,
        cleanup_confirmed: bool,
    ) -> Result<ExecutionReceipt, String> {
        if !record.state().may_emit_success() {
            return Err(format!(
                "refusing to sign a receipt: attempt {} is {}, not succeeded",
                record.execution_id,
                record.state()
            ));
        }
        if !cleanup_confirmed {
            return Err(format!(
                "refusing to sign a receipt: attempt {} succeeded but its cleanup is not confirmed",
                record.execution_id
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
        let execution_profile = if record.execution_profile.is_empty() {
            record.manifest.execution_profile.clone()
        } else {
            record.execution_profile.clone()
        };
        let payload = ReceiptPayload {
            schema: RECEIPT_SCHEMA.to_string(),
            algorithm: RECEIPT_ALGORITHM.to_string(),
            canon_version: forge_flowd_protocol::jcs::JCS_VERSION,
            issuer: self.issuer.clone(),
            key_id: self.key_id.clone(),
            project_id: record.project_id.clone(),
            source_oid: record.manifest.source_oid.clone(),
            object_format: record.manifest.object_format.clone(),
            expected_trunk_oid: record
                .manifest
                .candidate
                .as_ref()
                .and_then(|c| c.destination_oid.clone())
                .unwrap_or_default(),
            execution_id: record.execution_id,
            attempt_id: record.execution_id,
            manifest_digest: record.manifest_digest.clone(),
            manifest_format: record.manifest.format,
            manifest_schema: record.manifest.schema.clone(),
            policy_version: record.manifest.policy_version.clone(),
            required_step_results: step_results,
            build: record.manifest.build.clone(),
            platform: record
                .manifest
                .build
                .as_ref()
                .map(|b| b.platform.clone())
                .unwrap_or_else(|| "linux/amd64".to_string()),
            execution_profile,
            install_profile: record.profile,
            created_at: now,
            started_at: record.started_at.unwrap_or(record.created_at),
            finished_at: record.finished_at.unwrap_or(now),
            outcome: "succeeded".to_string(),
            cleanup_confirmed,
        };
        // Public manifest published alongside without secrets (§7.2).
        self.sign_payload(&payload, Some(record.manifest.clone()))
    }
}

/// What a node asserts about one CI step it ran itself, outside a flowd
/// execution attempt (`executor-trust-receipts-producer`).
#[derive(Debug, Clone)]
pub struct CiStepClaim<'a> {
    pub project_id: &'a str,
    /// The commit the step ran against.
    pub source_oid: &'a str,
    /// The gated step's name (`ci` for the local path).
    pub step_id: &'a str,
    pub execution_profile: &'a str,
    pub policy_version: &'a str,
    pub started_at: u64,
    pub finished_at: u64,
}

/// Sign a receipt for one CI step that succeeded with its cleanup confirmed,
/// through [`ReceiptKey::sign_attempt`] (no second signing path). A failed
/// step or an unconfirmed cleanup is refused, so no passing evidence exists
/// for either.
pub fn sign_ci_step(
    key: &ReceiptKey,
    claim: &CiStepClaim<'_>,
    succeeded: bool,
    cleanup_confirmed: bool,
    now: u64,
) -> Result<ExecutionReceipt, String> {
    use forge_flowd_protocol::ManifestStep;
    let manifest = ExecutionManifest {
        project_id: claim.project_id.to_string(),
        source_oid: claim.source_oid.to_string(),
        workflow: claim.step_id.to_string(),
        required_step_ids: vec![claim.step_id.to_string()],
        steps: vec![ManifestStep {
            id: claim.step_id.to_string(),
            command: String::new(),
            timeout_seconds: None,
        }],
        execution_profile: claim.execution_profile.to_string(),
        policy_version: claim.policy_version.to_string(),
        ..ExecutionManifest::default()
    };
    sign_ci_manifest(key, manifest, claim, succeeded, cleanup_confirmed, now)
}

/// [`sign_ci_step`] for a manifest the caller built (`executor-trust-receipts-
/// manifest-digest`): the receipt signs `manifest`'s own digest, through the
/// same [`ReceiptKey::sign_attempt`]. The claim's step must be one of the
/// manifest's steps, so a receipt can never name a step the manifest lacks.
pub fn sign_ci_manifest(
    key: &ReceiptKey,
    manifest: ExecutionManifest,
    claim: &CiStepClaim<'_>,
    succeeded: bool,
    cleanup_confirmed: bool,
    now: u64,
) -> Result<ExecutionReceipt, String> {
    use forge_flowd_protocol::{
        AttemptState, AttemptStatus, AttemptStep, AttemptStepStatus, OperationId,
    };
    if !manifest.steps.iter().any(|s| s.id == claim.step_id) {
        return Err(format!("manifest has no step {}", claim.step_id));
    }
    let (state, status, step_status, exit) = if succeeded {
        (
            AttemptState::Succeeded,
            AttemptStatus::Succeeded,
            AttemptStepStatus::Succeeded,
            0,
        )
    } else {
        (
            AttemptState::Failed,
            AttemptStatus::Failed,
            AttemptStepStatus::Failed,
            1,
        )
    };
    let id = OperationId::new();
    let record = AttemptRecord {
        execution_id: id,
        preparation_operation_id: id,
        session_id: String::new(),
        project_id: claim.project_id.to_string(),
        status,
        intent_digest: String::new(),
        manifest_digest: manifest.digest().map_err(|e| e.to_string())?,
        manifest,
        workspace: String::new(),
        slot: 0,
        steps: vec![AttemptStep {
            step_id: claim.step_id.to_string(),
            command: String::new(),
            status: step_status,
            exit_code: Some(exit),
            started_at: Some(claim.started_at),
            finished_at: Some(claim.finished_at),
            failed_command: None,
            operation_id: None,
        }],
        created_at: claim.started_at,
        updated_at: claim.finished_at,
        started_at: Some(claim.started_at),
        finished_at: Some(claim.finished_at),
        failure_reason: None,
        lease_until: None,
        absolute_deadline: None,
        active_watchdog_id: None,
        output_bytes: 0,
        degraded: false,
        receipt: None,
        profile: InstallProfile::Protected,
        execution_profile: claim.execution_profile.to_string(),
        stop_cause: None,
        lifecycle: Some(state),
        lifecycle_history: Vec::new(),
        runtime_name: None,
    };
    key.sign_attempt(&record, now, cleanup_confirmed)
}

impl ReceiptKey {
    /// Load an existing key file and derive its key id from the public key.
    /// Never creates a file: a node without a key simply has none.
    pub fn load_existing(path: &Path, issuer: impl Into<String>) -> Result<Self, String> {
        let key = Self::load(path, "", issuer)?;
        let id = derive_key_id(key.public_key_bytes());
        Ok(Self { key_id: id, ..key })
    }
}

/// Environment variable naming this node's receipt key file for CI producers.
pub const NODE_RECEIPT_KEY_ENV: &str = "FORGECTL_RECEIPT_KEY";

/// The node's receipt key for a CI producer: loaded from the file named by
/// [`NODE_RECEIPT_KEY_ENV`], `None` when unset, missing or unreadable. Never
/// generates a key and never looks in a default location.
pub fn node_receipt_key(issuer: &str) -> Option<ReceiptKey> {
    let path = std::env::var_os(NODE_RECEIPT_KEY_ENV)?;
    let path = PathBuf::from(path);
    if !path.is_file() {
        return None;
    }
    ReceiptKey::load_existing(&path, issuer).ok()
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("cannot create receipt key {}: {e}", path.display()))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("cannot write receipt key {}: {e}", path.display()))
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes)
        .map_err(|e| format!("cannot write receipt key {}: {e}", path.display()))
}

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

    // 9. Required steps: the registered sequence, from this one attempt.
    let expected_step_ids: Vec<String> = project
        .gate_workflow
        .steps
        .iter()
        .map(|s| s.id.clone())
        .collect();
    let receipt_step_ids: Vec<String> = p
        .required_step_results
        .iter()
        .map(|s| s.step_id.clone())
        .collect();
    if expected_step_ids != receipt_step_ids {
        return Err(ReceiptVerificationError::StepSequenceMismatch {
            expected: expected_step_ids,
            got: receipt_step_ids,
        });
    }
    let require_command_match = project
        .policy_adoption
        .as_ref()
        .is_none_or(|rule| !rule.adopt_source_workflow);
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
    //     the manifest must carry the pinned revision and run exactly the
    //     pinned steps, image, profile, network policy and secret versions.
    //     This runs after the registered-workflow checks above, so a project
    //     with no pinned policy behaves as before.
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
/// but was issued by a `developer` install cannot satisfy a protected gate.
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
    if gate_profile == InstallProfile::Protected && !verdict.satisfies_protected {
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
