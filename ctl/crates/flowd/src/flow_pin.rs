//! Gate steps from a flow file pinned by path and digest
//! (`flowd-gate-steps-from-pinned-flow-file`, design step 5 of
//! `docs/technical/control-flow-design.md`).
//!
//! The operator's `policy.yaml` pins a project's gate flow file with
//! `gate_flow: {name, path, digest}` ([`forge_flowd_protocol::GateFlowPin`]).
//! [`resolve`] reads that file at `path` from the *expected trunk object*,
//! never from the candidate's tree, and refuses it unless the sha256 of its
//! bytes is the pinned digest. The steps are then the file's `run:` steps in
//! file order, read by the shared parser ([`forge_flow::gate`]), the same code
//! `run-ci` uses on a node with no v2 listener.
//!
//! What this closes:
//!
//! * A candidate cannot supply its own gate file. It is read from trunk, so a
//!   candidate that drops a step is still run with the pinned file's whole
//!   step list.
//! * A changed gate file does not take effect when it merges. The next attempt
//!   measured against the new trunk is refused, naming both digests, until an
//!   operator pins the new digest.
//!
//! There is no step list anywhere else: the registered project, the pinned
//! policy and the application registration hold a path and a digest only.

use forge_flowd_protocol::{GateFlowPin, ManifestStep, ProtocolError};
use std::path::Path;

/// The steps of a gate flow file, with the digest that was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGateFlow {
    /// The file's `run:` steps in file order.
    pub steps: Vec<ManifestStep>,
    /// `sha256:` of the file's bytes. Equal to the pinned digest.
    pub digest: String,
}

/// Read `pin.path` at `trunk_oid` in the git directory `clone`, check its
/// digest against the pin, and return its run steps.
///
/// Refused by name, each as [`ProtocolError::PolicyDenied`]: no expected trunk
/// object, a gate path that is absent at trunk, a file whose sha256 is not the
/// pinned digest (both digests are named), a file the shared parser refuses,
/// and a file that holds a prompt or wait step or no run step.
pub fn resolve(
    clone: &Path,
    trunk_oid: Option<&str>,
    pin: &GateFlowPin,
) -> Result<ResolvedGateFlow, ProtocolError> {
    let Some(trunk) = trunk_oid.filter(|oid| !oid.is_empty()) else {
        return Err(ProtocolError::PolicyDenied(format!(
            "no expected trunk object: the gate flow file {} is read from trunk, and there is no \
             trunk to read it from (the destination has no tip)",
            pin.path
        )));
    };
    if !(trunk.len() == 40 || trunk.len() == 64) || !trunk.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ProtocolError::PolicyDenied(format!(
            "no expected trunk object: {trunk:?} is not a git object id"
        )));
    }
    let bytes = read_at(clone, trunk, &pin.path)?;
    let digest = GateFlowPin::digest_of(&bytes);
    if digest != pin.digest {
        return Err(ProtocolError::PolicyDenied(format!(
            "gate flow file {} at trunk object {trunk} has digest {digest}, not the pinned digest \
             {}: a change to the gate file takes effect only when an operator pins the new digest",
            pin.path, pin.digest
        )));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        ProtocolError::PolicyDenied(format!(
            "gate flow file {} at trunk object {trunk} is not UTF-8 text",
            pin.path
        ))
    })?;
    Ok(ResolvedGateFlow {
        steps: steps_from_text(&text, &pin.path)?,
        digest,
    })
}

/// The `run:` steps of a flow file's text, in file order.
pub(crate) fn steps_from_text(text: &str, path: &str) -> Result<Vec<ManifestStep>, ProtocolError> {
    let steps = forge_flow::gate::gate_steps_from_flow_text(text, path)
        .map_err(|why| ProtocolError::PolicyDenied(format!("gate flow file refused: {why}")))?;
    Ok(steps
        .into_iter()
        .map(|s| ManifestStep {
            id: s.id,
            command: s.command,
            timeout_seconds: s.timeout_seconds,
        })
        .collect())
}

/// The bytes of `path` at `oid`, exactly as git stores them.
fn read_at(clone: &Path, oid: &str, path: &str) -> Result<Vec<u8>, ProtocolError> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(clone)
        .args(["cat-file", "blob"])
        .arg(format!("{oid}:{path}"))
        .output()
        .map_err(|e| ProtocolError::ExecutionFailed(format!("cannot run git: {e}")))?;
    if !out.status.success() {
        return Err(ProtocolError::PolicyDenied(format!(
            "gate flow file {path} is absent at trunk object {oid}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out.stdout)
}

// The tests are `include!`d into `execution.rs`'s test module
// (`flow_pin_tests.rs`), where they share the attempt-engine harness.
