//! The Chord contract pin: proof that the `chord/` directory this crate reads
//! is exactly `runtimeVersion` 1 as frozen in `chord/runtime-v1.pin.json`.
//!
//! The pin names every normative file under `chord/` with its SHA-256 digest.
//! [`verify_contract_pin`] fails when any of these hold:
//!
//! - the pin does not declare `runtimeVersion` "1";
//! - `schema.json` does not allow exactly that one `runtimeVersion`;
//! - `capabilities.json` declares a different `registryVersion`;
//! - a pinned file is missing or its bytes changed;
//! - a normative file exists that the pin does not name.
//!
//! A change to the contract is therefore a deliberate edit to the pin. The
//! digests come from the `sha2` crate. Nothing here hand-writes a hash.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The file name of the pin, relative to the `chord/` directory.
pub const PIN_FILE: &str = "runtime-v1.pin.json";

/// The only `runtimeVersion` this crate implements.
pub const PINNED_RUNTIME_VERSION: &str = "1";

/// Files under `chord/` that explain the contract without being part of it.
/// Every other file must be named in the pin.
const NON_NORMATIVE_FILE_NAMES: [&str; 2] = ["README.md", "REFACTOR-PLAN.md"];

/// The parsed pin file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractPin {
    #[serde(rename = "runtimeVersion")]
    pub runtime_version: String,
    #[serde(rename = "registryVersion")]
    pub registry_version: String,
    /// The digest algorithm. Only "sha256" is accepted.
    pub digest: String,
    /// Path relative to `chord/`, with `/` separators, mapped to its
    /// lowercase hex SHA-256 digest.
    pub artifacts: BTreeMap<String, String>,
}

/// Why the `chord/` directory does not match its pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinError {
    /// A file could not be read.
    Io { path: PathBuf, message: String },
    /// A JSON file could not be parsed.
    Parse { path: PathBuf, message: String },
    /// The pin declares a runtime version other than "1".
    RuntimeVersion { pinned: String },
    /// `schema.json` allows a different set of runtime versions.
    SchemaRuntimeVersion { found: Value },
    /// `capabilities.json` declares a different registry version.
    RegistryVersion { pinned: String, found: Value },
    /// The pin names an algorithm other than "sha256".
    DigestAlgorithm { found: String },
    /// A pinned file's bytes no longer match its digest.
    DigestMismatch {
        artifact: String,
        pinned: String,
        actual: String,
    },
    /// A normative file exists that the pin does not name.
    Unpinned { artifact: String },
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
                "the pin declares runtimeVersion {pinned:?}; this crate implements \
                 {PINNED_RUNTIME_VERSION:?} only"
            ),
            PinError::SchemaRuntimeVersion { found } => write!(
                f,
                "schema.json must allow exactly runtimeVersion \
                 [{PINNED_RUNTIME_VERSION:?}], found {found}"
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
                "{artifact} changed: pinned sha256 {pinned}, actual {actual}. A contract \
                 change must update {PIN_FILE} on purpose"
            ),
            PinError::Unpinned { artifact } => write!(
                f,
                "{artifact} is a normative file that {PIN_FILE} does not name"
            ),
        }
    }
}

impl std::error::Error for PinError {}

fn read_bytes(path: &Path) -> Result<Vec<u8>, PinError> {
    fs::read(path).map_err(|err| PinError::Io {
        path: path.to_path_buf(),
        message: err.to_string(),
    })
}

fn read_json(path: &Path) -> Result<Value, PinError> {
    let bytes = read_bytes(path)?;
    serde_json::from_slice(&bytes).map_err(|err| PinError::Parse {
        path: path.to_path_buf(),
        message: err.to_string(),
    })
}

/// The lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Every normative file under `chord_dir`, as `/`-separated relative paths.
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

/// Check `chord_dir` against its pin and return the parsed pin on success.
pub fn verify_contract_pin(chord_dir: &Path) -> Result<ContractPin, PinError> {
    let pin_path = chord_dir.join(PIN_FILE);
    let pin_bytes = read_bytes(&pin_path)?;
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

    // Digests first, so an edited file is named as an edit before any
    // semantic check reads it.
    for (artifact, pinned) in &pin.artifacts {
        let path = chord_dir.join(artifact);
        let actual = sha256_hex(&read_bytes(&path)?);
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

    let schema = read_json(&chord_dir.join("schema.json"))?;
    let allowed = schema
        .pointer("/properties/runtimeVersion/enum")
        .cloned()
        .unwrap_or(Value::Null);
    if allowed != Value::Array(vec![Value::String(pin.runtime_version.clone())]) {
        return Err(PinError::SchemaRuntimeVersion { found: allowed });
    }

    let capabilities = read_json(&chord_dir.join("capabilities.json"))?;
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
