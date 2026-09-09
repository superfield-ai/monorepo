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
    {
        sweep_dead_scratch_dirs_1da99c47();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-tests-no-such-node-key-{}",
        std::process::id()
    ))
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_1da99c47() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
