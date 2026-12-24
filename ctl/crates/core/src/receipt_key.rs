//! The node's Ed25519 receipt signing key and the CI-step signing functions.
//!
//! These live in `forge-core`, not `forge-flowd`, so `forge-ci` and
//! `forge-workflow` sign a receipt without linking flowd's server crate
//! (`technical/flowd.md`: workctl never links flowd's server side).
//! `forge_flowd::receipt` re-exports every item here and keeps verification,
//! which reads flowd's trust configuration.

use forge_flowd_protocol::{
    AttemptRecord, ExecutionManifest, ExecutionReceipt, InstallProfile, ReceiptPayload,
    ReceiptStepResult, RECEIPT_ALGORITHM, RECEIPT_SCHEMA,
};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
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
/// The closed-account profile never reads this path: systemd hands it the key.
pub fn default_key_path(profile: InstallProfile, config_path: &Path) -> PathBuf {
    match profile {
        InstallProfile::Protected | InstallProfile::ProtectedClosedAccount => config_path
            .parent()
            .unwrap_or(config_path)
            .join(RECEIPT_KEY_FILE),
        InstallProfile::Developer => {
            let path = developer_config_dir().join("flowd").join(RECEIPT_KEY_FILE);
            crate::test_home::guard_path(&path);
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

    /// Sign arbitrary caller-framed bytes (the caller frames its own
    /// domain-separated message). Returns the raw signature, hex-encoded.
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
        step_runs: Vec::new(),
        selection: None,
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

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: [u8; 32] = [7u8; 32];

    #[test]
    fn from_seed_is_deterministic_and_generate_is_not() {
        let a = ReceiptKey::from_seed(&SEED, "k", "node").unwrap();
        let b = ReceiptKey::from_seed(&SEED, "k", "node").unwrap();
        assert_eq!(a.public_key_hex(), b.public_key_hex());
        assert_eq!(a.sign_bytes(b"m"), b.sign_bytes(b"m"));
        let g1 = ReceiptKey::generate("k", "node").unwrap();
        let g2 = ReceiptKey::generate("k", "node").unwrap();
        assert_ne!(g1.public_key_hex(), g2.public_key_hex());
        assert_eq!(g1.key_id(), "k");
        assert_eq!(g1.issuer(), "node");
    }

    #[test]
    fn load_reads_a_raw_seed_and_a_hex_seed_and_refuses_junk() {
        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("raw");
        std::fs::write(&raw, SEED).unwrap();
        let hex = dir.path().join("hex");
        std::fs::write(&hex, hex_encode(&SEED)).unwrap();
        let junk = dir.path().join("junk");
        std::fs::write(&junk, b"nope").unwrap();
        let want = ReceiptKey::from_seed(&SEED, "k", "n")
            .unwrap()
            .public_key_hex();
        assert_eq!(
            ReceiptKey::load(&raw, "k", "n").unwrap().public_key_hex(),
            want
        );
        assert_eq!(
            ReceiptKey::load(&hex, "k", "n").unwrap().public_key_hex(),
            want
        );
        assert!(ReceiptKey::load(&junk, "k", "n").is_err());
        assert!(ReceiptKey::load(&dir.path().join("absent"), "k", "n").is_err());
    }

    #[test]
    fn load_existing_derives_the_key_id_and_never_creates_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("receipt.key");
        assert!(ReceiptKey::load_existing(&path, "n").is_err());
        assert!(!path.exists());
        std::fs::write(&path, SEED).unwrap();
        let key = ReceiptKey::load_existing(&path, "n").unwrap();
        assert_eq!(key.key_id(), derive_key_id(key.public_key_bytes()));
    }

    #[test]
    fn sign_attempt_refuses_a_failed_step_and_an_unconfirmed_cleanup() {
        let key = ReceiptKey::from_seed(&SEED, "k", "n").unwrap();
        let claim = CiStepClaim {
            project_id: "p",
            source_oid: "abc",
            step_id: "ci",
            execution_profile: "ci",
            policy_version: "v1",
            started_at: 1,
            finished_at: 2,
        };
        let ok = sign_ci_step(&key, &claim, true, true, 3).unwrap();
        assert_eq!(ok.signature.len(), 128);
        let failed = sign_ci_step(&key, &claim, false, true, 3).unwrap_err();
        assert!(failed.contains("not succeeded"), "{failed}");
        let dirty = sign_ci_step(&key, &claim, true, false, 3).unwrap_err();
        assert!(dirty.contains("cleanup is not confirmed"), "{dirty}");
    }
}
