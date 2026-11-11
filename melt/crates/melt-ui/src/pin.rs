//! Pinned Chord runtimeVersion 1 contract verification.
//!
//! Verifies that the normative Chord contract artifacts (`schema.json`, `capabilities.json`)
//! match the SHA-256 digests frozen in `runtime-v1.pin.json`.
//!
//! Cites canonical docs:
//! - `docs/engineering-strategy.md` section 3 and Stage 5 item 3
//! - `chord/README.md`
//! - `melt/docs/deps.md`

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The file name of the pin.
pub const PIN_FILE: &str = "runtime-v1.pin.json";

/// The only runtimeVersion this implementation validates.
pub const PINNED_RUNTIME_VERSION: &str = "1";

// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: `contract/` is one of four byte-identical contract
// copies (chord/, studio/chord/, studio/chord-runtime-js/, here). With one copy kept, embed from that copy (or a
// generated file) instead of this vendored directory, and delete `melt/crates/melt-ui/contract/`.
/// The embedded copy of the pinned runtime-v1 contract.
pub const EMBEDDED_PIN_JSON: &str = include_str!("../contract/runtime-v1.pin.json");
pub const EMBEDDED_SCHEMA_JSON: &str = include_str!("../contract/schema.json");
pub const EMBEDDED_CAPABILITIES_JSON: &str = include_str!("../contract/capabilities.json");

/// Files under `chord/` that explain the contract without being part of the normative schema.
const NON_NORMATIVE_FILE_NAMES: [&str; 2] = ["README.md", "REFACTOR-PLAN.md"];

/// The parsed pin file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractPin {
    #[serde(rename = "runtimeVersion")]
    pub runtime_version: String,
    #[serde(rename = "registryVersion")]
    pub registry_version: String,
    pub digest: String,
    pub artifacts: BTreeMap<String, String>,
}

/// Errors occurring during contract pin verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinError {
    Io {
        path: PathBuf,
        message: String,
    },
    Parse {
        path: PathBuf,
        message: String,
    },
    RuntimeVersion {
        pinned: String,
    },
    SchemaRuntimeVersion {
        found: Value,
    },
    RegistryVersion {
        pinned: String,
        found: Value,
    },
    DigestAlgorithm {
        found: String,
    },
    DigestMismatch {
        artifact: String,
        pinned: String,
        actual: String,
    },
    Unpinned {
        artifact: String,
    },
}

impl fmt::Display for PinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PinError::Io { path, message } => {
                write!(f, "cannot read {}: {message}", path.display())
            }
            PinError::Parse { path, message } => {
                write!(f, "cannot parse {}: {message}", path.display())
            }
            PinError::RuntimeVersion { pinned } => write!(
                f,
                "the pin declares runtimeVersion {pinned:?}; this crate implements {PINNED_RUNTIME_VERSION:?} only"
            ),
            PinError::SchemaRuntimeVersion { found } => write!(
                f,
                "schema.json must allow exactly runtimeVersion [{PINNED_RUNTIME_VERSION:?}], found {found}"
            ),
            PinError::RegistryVersion { pinned, found } => write!(
                f,
                "capabilities.json declares registryVersion {found}; the pin says {pinned:?}"
            ),
            PinError::DigestAlgorithm { found } => {
                write!(
                    f,
                    "the pin names digest {found:?}; only \"sha256\" is accepted"
                )
            }
            PinError::DigestMismatch {
                artifact,
                pinned,
                actual,
            } => write!(
                f,
                "{artifact} changed: pinned sha256 {pinned}, actual {actual}. A contract change must update {PIN_FILE} on purpose"
            ),
            PinError::Unpinned { artifact } => write!(
                f,
                "{artifact} is a normative file that {PIN_FILE} does not name"
            ),
        }
    }
}

impl std::error::Error for PinError {}

/// Compute lowercase hex SHA-256 digest of bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Verify embedded contract artifacts against the embedded pin.
pub fn verify_embedded_pin() -> Result<ContractPin, PinError> {
    let pin: ContractPin =
        serde_json::from_str(EMBEDDED_PIN_JSON).map_err(|err| PinError::Parse {
            path: PathBuf::from(PIN_FILE),
            message: err.to_string(),
        })?;

    if pin.runtime_version != PINNED_RUNTIME_VERSION {
        return Err(PinError::RuntimeVersion {
            pinned: pin.runtime_version,
        });
    }
    if pin.digest != "sha256" {
        return Err(PinError::DigestAlgorithm { found: pin.digest });
    }

    // Check schema.json digest
    let schema_digest = sha256_hex(EMBEDDED_SCHEMA_JSON.as_bytes());
    if let Some(pinned) = pin.artifacts.get("schema.json") {
        if &schema_digest != pinned {
            return Err(PinError::DigestMismatch {
                artifact: "schema.json".into(),
                pinned: pinned.clone(),
                actual: schema_digest,
            });
        }
    } else {
        return Err(PinError::Unpinned {
            artifact: "schema.json".into(),
        });
    }

    // Check capabilities.json digest
    let cap_digest = sha256_hex(EMBEDDED_CAPABILITIES_JSON.as_bytes());
    if let Some(pinned) = pin.artifacts.get("capabilities.json") {
        if &cap_digest != pinned {
            return Err(PinError::DigestMismatch {
                artifact: "capabilities.json".into(),
                pinned: pinned.clone(),
                actual: cap_digest,
            });
        }
    } else {
        return Err(PinError::Unpinned {
            artifact: "capabilities.json".into(),
        });
    }

    // Check schema runtimeVersion enum
    let schema: Value =
        serde_json::from_str(EMBEDDED_SCHEMA_JSON).map_err(|err| PinError::Parse {
            path: PathBuf::from("schema.json"),
            message: err.to_string(),
        })?;
    let allowed = schema
        .pointer("/properties/runtimeVersion/enum")
        .cloned()
        .unwrap_or(Value::Null);
    if allowed != Value::Array(vec![Value::String(pin.runtime_version.clone())]) {
        return Err(PinError::SchemaRuntimeVersion { found: allowed });
    }

    // Check registryVersion
    let capabilities: Value =
        serde_json::from_str(EMBEDDED_CAPABILITIES_JSON).map_err(|err| PinError::Parse {
            path: PathBuf::from("capabilities.json"),
            message: err.to_string(),
        })?;
    let registry = capabilities
        .get("registryVersion")
        .cloned()
        .unwrap_or(Value::Null);
    if registry != Value::String(pin.registry_version.clone()) {
        return Err(PinError::RegistryVersion {
            pinned: pin.registry_version,
            found: registry,
        });
    }

    Ok(pin)
}

/// Check an on-disk chord directory against its pin.
pub fn verify_contract_pin(chord_dir: &Path) -> Result<ContractPin, PinError> {
    let pin_path = chord_dir.join(PIN_FILE);
    let pin_bytes = fs::read(&pin_path).map_err(|err| PinError::Io {
        path: pin_path.clone(),
        message: err.to_string(),
    })?;
    let pin: ContractPin = serde_json::from_slice(&pin_bytes).map_err(|err| PinError::Parse {
        path: pin_path.clone(),
        message: err.to_string(),
    })?;

    if pin.runtime_version != PINNED_RUNTIME_VERSION {
        return Err(PinError::RuntimeVersion {
            pinned: pin.runtime_version,
        });
    }
    if pin.digest != "sha256" {
        return Err(PinError::DigestAlgorithm { found: pin.digest });
    }

    for (artifact, pinned) in &pin.artifacts {
        let path = chord_dir.join(artifact);
        let bytes = fs::read(&path).map_err(|err| PinError::Io {
            path: path.clone(),
            message: err.to_string(),
        })?;
        let actual = sha256_hex(&bytes);
        if &actual != pinned {
            return Err(PinError::DigestMismatch {
                artifact: artifact.clone(),
                pinned: pinned.clone(),
                actual,
            });
        }
    }

    for artifact in normative_files(chord_dir)? {
        if !pin.artifacts.contains_key(&artifact) {
            return Err(PinError::Unpinned { artifact });
        }
    }

    let schema_bytes = fs::read(chord_dir.join("schema.json")).map_err(|err| PinError::Io {
        path: chord_dir.join("schema.json"),
        message: err.to_string(),
    })?;
    let schema: Value = serde_json::from_slice(&schema_bytes).map_err(|err| PinError::Parse {
        path: chord_dir.join("schema.json"),
        message: err.to_string(),
    })?;
    let allowed = schema
        .pointer("/properties/runtimeVersion/enum")
        .cloned()
        .unwrap_or(Value::Null);
    if allowed != Value::Array(vec![Value::String(pin.runtime_version.clone())]) {
        return Err(PinError::SchemaRuntimeVersion { found: allowed });
    }

    let cap_bytes = fs::read(chord_dir.join("capabilities.json")).map_err(|err| PinError::Io {
        path: chord_dir.join("capabilities.json"),
        message: err.to_string(),
    })?;
    let capabilities: Value =
        serde_json::from_slice(&cap_bytes).map_err(|err| PinError::Parse {
            path: chord_dir.join("capabilities.json"),
            message: err.to_string(),
        })?;
    let registry = capabilities
        .get("registryVersion")
        .cloned()
        .unwrap_or(Value::Null);
    if registry != Value::String(pin.registry_version.clone()) {
        return Err(PinError::RegistryVersion {
            pinned: pin.registry_version,
            found: registry,
        });
    }

    Ok(pin)
}

fn normative_files(chord_dir: &Path) -> Result<Vec<String>, PinError> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        let dir = chord_dir.join(&rel_dir);
        let entries = fs::read_dir(&dir).map_err(|err| PinError::Io {
            path: dir.clone(),
            message: err.to_string(),
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| PinError::Io {
                path: dir.clone(),
                message: err.to_string(),
            })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = rel_dir.join(&name);
            let file_type = entry.file_type().map_err(|err| PinError::Io {
                path: entry.path(),
                message: err.to_string(),
            })?;
            if file_type.is_dir() {
                stack.push(rel);
                continue;
            }
            if name == PIN_FILE || NON_NORMATIVE_FILE_NAMES.contains(&name.as_str()) {
                continue;
            }
            let parts: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            out.push(parts.join("/"));
        }
    }
    out.sort();
    Ok(out)
}
