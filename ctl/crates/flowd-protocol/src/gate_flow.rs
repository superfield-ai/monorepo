//! The gate flow file pin (`flowd-gate-steps-from-pinned-flow-file`).

use serde::{Deserialize, Serialize};

/// A gate flow file pinned by path and digest
/// (`flowd-gate-steps-from-pinned-flow-file`). flowd reads the file at `path`
/// from the expected trunk object, refuses it when its sha256 is not
/// `digest`, and takes the steps from it with the shared flow parser. A
/// candidate never supplies its own gate file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateFlowPin {
    /// The workflow name stamped into the manifest.
    pub name: String,
    /// Repository path of the flow file, relative to the repository root.
    pub path: String,
    /// `sha256:<64 lowercase hex>` of the file's bytes.
    pub digest: String,
}

impl GateFlowPin {
    /// The pin digest of `bytes`: `sha256:` and 64 lowercase hex digits.
    pub fn digest_of(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        let out = Sha256::digest(bytes);
        let mut hex = String::with_capacity(71);
        hex.push_str("sha256:");
        for byte in out {
            use std::fmt::Write;
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }

    /// A flow file with one `run:` step per `(id, command)` pair, and the pin
    /// that names it: `(file text, pin)`. The commands are written as JSON
    /// strings, which YAML reads as written. For the fixtures that need a gate
    /// file whose steps they choose, and for tooling that must not hand-write
    /// YAML.
    pub fn render(name: &str, path: &str, steps: &[(&str, &str)]) -> (String, GateFlowPin) {
        let mut text = format!("name: {name}\nsteps:\n");
        for (id, command) in steps {
            let command = serde_json::to_string(command).unwrap_or_default();
            text.push_str(&format!("  - id: {id}\n    run: {command}\n"));
        }
        let pin = GateFlowPin {
            name: name.to_string(),
            path: path.to_string(),
            digest: GateFlowPin::digest_of(text.as_bytes()),
        };
        (text, pin)
    }

    /// Whether `digest` is `sha256:` followed by 64 lowercase hex digits.
    pub fn digest_is_sha256(digest: &str) -> bool {
        digest.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    }
}
