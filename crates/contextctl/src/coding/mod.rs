//! The coding profile and an independent harness adapter's library half
//! (`docs/contextctl/architecture.md` §11.1).
//!
//! The profile is configuration over the same primitives as every other
//! (capture streams, checkpoints, continuation, records, channels). It adds
//! what is specific to code: resolving the exact workspace
//! ([`scope`]), discovery with source maps and coverage ([`discovery`]),
//! authoritative command evidence and failed approaches with applicability
//! ([`evidence`]), and the glue a harness needs ([`session`]).
//!
//! The runner performs tests and changes code. Nothing here runs a build or
//! edits the workspace on a session's behalf; [`scope::restore_workspace`] is
//! the harness-side restore the runner owns, kept here so the adapter can
//! prove a destroyed workspace comes back.

pub mod discovery;
pub mod evidence;
pub mod scope;
pub mod session;

use crate::continuation::Profile;
use serde::{Deserialize, Serialize};

/// The coding configuration's version. A configuration of another version is
/// refused rather than guessed at.
pub const CONFIG_VERSION: &str = "coding/1";

/// Versioned coding configuration, kept as a file by the harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodingConfig {
    pub version: String,
    pub namespace: String,
    pub stream: String,
    /// The workspace the session works in.
    pub root: String,
    /// The namespace store directory.
    pub store_dir: String,
    /// The producer name this harness captures under.
    pub producer: String,
    pub recovery_profile: Profile,
    /// Producers whose command results are authoritative.
    pub authoritative_producers: Vec<String>,
    pub max_tail_events: u64,
    pub discovery_max_files: usize,
    pub discovery_max_file_bytes: u64,
    pub discovery_max_hits: usize,
    /// Policy and selector identities a checkpoint is composed under.
    pub policy_digest: String,
    pub selector_digest: String,
}

impl CodingConfig {
    pub fn new(root: &str, store_dir: &str) -> Self {
        CodingConfig {
            version: CONFIG_VERSION.into(),
            namespace: "coding".into(),
            stream: "session".into(),
            root: root.into(),
            store_dir: store_dir.into(),
            producer: "harness".into(),
            recovery_profile: Profile::PortableArtifacts,
            authoritative_producers: vec!["runner".into()],
            max_tail_events: 10_000,
            discovery_max_files: 20_000,
            discovery_max_file_bytes: 1 << 20,
            discovery_max_hits: 200,
            policy_digest: "coding-policy-1".into(),
            selector_digest: "coding-selector-1".into(),
        }
    }

    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let cfg: CodingConfig =
            serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
        if cfg.version != CONFIG_VERSION {
            return Err(format!(
                "coding configuration version {:?} is not {CONFIG_VERSION:?}",
                cfg.version
            ));
        }
        Ok(cfg)
    }

    pub fn save(&self, path: &std::path::Path) -> Result<(), String> {
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| format!("write {}: {e}", path.display()))
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}
