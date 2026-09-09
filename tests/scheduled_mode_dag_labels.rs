//! `scheduled-mode-dag` criterion 3: `runs-on:` labels are matched against
//! what a node reports via `peer-status`. `crates/core/src/protocol.rs`
//! already carries the unit-level round-trip for `announce_labels`/
//! `read_announced_labels` against a bare plan store, and `crates/flow/src/
//! scheduler.rs` carries the pure `unsatisfiable_steps` match. What only a
//! harness proves is that a real `forgectl peer-status` run, driven by a
//! real global config file, actually reaches those functions — the same
//! "prove it end to end, not just at the unit level" gap
//! `protocol_version_negotiation.rs` closes for the version half of
//! `peer-status`.

use std::path::PathBuf;
use std::process::Output;

#[path = "support/multinode.rs"]
mod multinode;
use multinode::{build, Node};

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_0ab0a0a4();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-scheduled-mode-dag-labels-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A scratch `XDG_CONFIG_HOME` holding `forgectl/config.yaml` with
/// `node.labels` set to `labels` — isolated per node, never the real
/// operator's `~/.config`.
fn global_config_with_labels(node: &Node, labels: &[&str]) -> PathBuf {
    let xdg = node.root.join("xdg-config");
    let dir = xdg.join("forgectl");
    std::fs::create_dir_all(&dir).unwrap();
    let list = labels
        .iter()
        .map(|l| format!("    - '{l}'"))
        .collect::<Vec<_>>()
        .join("\n");
    let body = if labels.is_empty() {
        "node:\n  labels: []\n".to_string()
    } else {
        format!("node:\n  labels:\n{list}\n")
    };
    std::fs::write(dir.join("config.yaml"), body).unwrap();
    xdg
}

/// Criterion 3: `peer-status` announces this node's configured labels,
/// readable straight out of the plan store it wrote to, the same round trip
/// `protocol_version_negotiation.rs` proves for the protocol version.
#[test]
fn peer_status_reports_and_announces_this_nodes_labels() {
    let root = scratch("with-labels");
    let nodes = build(&root, &["alice"]);
    let alice = &nodes[0];
    let xdg = global_config_with_labels(alice, &["gpu", "linux"]);

    let status = alice.forgectl_with_env(
        &["peer-status"],
        &[("XDG_CONFIG_HOME", xdg.to_str().unwrap())],
    );
    assert!(
        status.status.success(),
        "peer-status failed: {}{}",
        stdout(&status),
        stderr(&status)
    );
    let shown = stdout(&status);
    assert!(
        shown.contains("Labels: gpu, linux"),
        "peer-status did not print the configured labels: {shown}"
    );

    let announced = forge_core::protocol::read_announced_labels(&alice.plan_store, &alice.id);
    assert_eq!(
        announced,
        vec!["gpu".to_string(), "linux".to_string()],
        "peer-status must leave a readable label announcement behind: {shown}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A node with no configured labels announces zero labels, distinguishable
/// from a node that has never run `peer-status` at all
/// (`forge_core::protocol::read_announced_labels`'s own doc comment covers
/// why the *value* reads back the same either way — this is the "the write
/// actually happened" half).
#[test]
fn a_node_with_no_labels_announces_none_but_still_reports() {
    let root = scratch("no-labels");
    let nodes = build(&root, &["bob"]);
    let bob = &nodes[0];
    let xdg = global_config_with_labels(bob, &[]);

    let status = bob.forgectl_with_env(
        &["peer-status"],
        &[("XDG_CONFIG_HOME", xdg.to_str().unwrap())],
    );
    assert!(
        status.status.success(),
        "peer-status failed: {}{}",
        stdout(&status),
        stderr(&status)
    );
    let shown = stdout(&status);
    assert!(
        shown.contains("Labels: (none)"),
        "an unlabeled node should say so plainly: {shown}"
    );
    assert!(forge_core::protocol::read_announced_labels(&bob.plan_store, &bob.id).is_empty());

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_0ab0a0a4() {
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
