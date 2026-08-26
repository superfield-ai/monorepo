//! Shared scaffolding for the integration tests, for the one thing every one of
//! them has to say and none of them is about.
//!
//! Not a test target of its own: `tests/support/mod.rs` is a module cargo does
//! not build as a test binary, so each file that needs it declares
//! `mod support;`.

pub mod lib_helpers;

use std::path::PathBuf;

/// Where a node key would live for this test binary — a path nothing here ever
/// creates.
///
/// Pinned rather than left to the default, which is the operator's own
/// `~/.config/forgectl/node.key`. Two things follow from leaving it unpinned,
/// and both are machine state a test cannot control: a plan commit made by
/// these tests would be signed by whatever key that machine happens to have,
/// and the tests' git objects would differ between a machine that has run
/// `forgectl node init` and one that has not. Pointing it at a path that does not
/// exist turns signing off, which is what every test outside
/// `node_identity_commands.rs` assumes.
///
/// Pid-stamped like the scratch roots beside it, so two test binaries running
/// at once cannot describe the same path.
#[allow(dead_code)]
pub fn absent_node_key() -> PathBuf {
    std::env::temp_dir().join(format!(
        "forgectl-tests-no-such-node-key-{}",
        std::process::id()
    ))
}
