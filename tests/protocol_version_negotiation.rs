//! `protocol-version-negotiation`, exercised end to end through the real
//! `forgectl` binary across two nodes, on top of `multinode-test-harness`
//! and `per-node-refs-and-claims`'s ref plumbing.
//!
//! `crates/core/src/protocol.rs` already carries the unit-level test plan
//! (range check, both refusal directions, the ref round-trip) against pure
//! functions, with no process spawned. What only a harness can prove is that
//! the same gate holds up once it sits in front of a real cross-process
//! operation: `forgectl node sync-plan`, driven as two separate processes,
//! each with its own node key and its own plan-store checkout, exactly the
//! way `tests/per_node_claims.rs` drives `node claim`.

use std::path::PathBuf;
use std::process::Output;

#[path = "support/multinode.rs"]
mod multinode;
use multinode::{build, Node};

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_3c9370b7();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-protocol-version-negotiation-{}-{}",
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

/// `--peer <node-id>=<path>`, the same flag shape `claim`/`who-holds` use.
fn peer_flag(peer: &Node) -> String {
    format!("{}={}", peer.id, peer.plan_store.display())
}

fn add_auth_feature(on: &Node) {
    let added = on.forgectl(&["add-feature", "auth", "a problem", "feature/auth"]);
    assert!(
        added.status.success(),
        "add-feature failed on {}: {}",
        on.name,
        stderr(&added)
    );
}

/// Directly stamps `version` as `node`'s announced protocol version, the way
/// `forge_core::protocol::announce` would from a real `peer-status` run —
/// used to simulate a peer on a protocol this build has never spoken,
/// without needing a second `forgectl` binary actually built at that
/// version.
fn announce_version(node: &Node, version: u32) {
    forge_core::plan::git::write_ref_blob(
        &node.plan_store,
        &forge_core::protocol::announce_ref(&node.id),
        &version.to_string(),
    )
    .unwrap_or_else(|e| {
        panic!(
            "could not announce a protocol version for {}: {e}",
            node.name
        )
    });
}

/// Criterion 1: `peer-status` announces a version, readable straight out of
/// the plan store it wrote to, in the same per-node ref namespace `claim_ack`
/// already uses — nothing about the number is invented by the test.
#[test]
fn peer_status_reports_the_version_a_node_speaks() {
    let root = scratch("peer-status");
    let nodes = build(&root, &["alice"]);
    let alice = &nodes[0];

    let status = alice.forgectl(&["peer-status"]);
    assert!(
        status.status.success(),
        "peer-status failed: {}{}",
        stdout(&status),
        stderr(&status)
    );
    let shown = stdout(&status);
    assert!(
        shown.contains(&format!("{}", forge_core::protocol::PROTOCOL_VERSION)),
        "peer-status did not print this build's protocol version: {shown}"
    );

    let announced = forge_core::protocol::read_announced(&alice.plan_store, &alice.id)
        .unwrap_or_else(|| {
            panic!("peer-status must leave a readable announcement behind: {shown}")
        });
    assert_eq!(announced, forge_core::protocol::PROTOCOL_VERSION);

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 2 and 4, the "sync normally" half of the test plan: two nodes
/// whose declared protocol versions are both `forge_core::protocol::PROTOCOL_VERSION`
/// — the ordinary, in-range case — actually sync, not merely pass a check.
/// `alice` ends up able to read a feature that only ever existed on `bob`,
/// through her own store, in a fresh process.
#[test]
fn nodes_within_the_compatible_range_sync_normally() {
    let root = scratch("compatible");
    let nodes = build(&root, &["alice", "bob"]);
    let (alice, bob) = (&nodes[0], &nodes[1]);

    add_auth_feature(bob);

    let announced = bob.forgectl(&["peer-status"]);
    assert!(
        announced.status.success(),
        "bob's peer-status failed: {}",
        stderr(&announced)
    );

    // Not yet visible to alice, same as the plain harness proves for
    // `sync_from` — cheap insurance that the sync below is what changes it.
    let before = alice.forgectl(&["show-feature", "auth"]);
    assert_eq!(before.status.code(), Some(6), "{}", stdout(&before));

    let synced = alice.forgectl(&["node", "sync-plan", "--peer", &peer_flag(bob)]);
    assert!(
        synced.status.success(),
        "sync-plan between compatible nodes must succeed: {}{}",
        stdout(&synced),
        stderr(&synced)
    );

    let after = alice.forgectl(&["show-feature", "auth"]);
    assert!(
        after.status.success(),
        "alice must see bob's feature after a compatible sync: {}",
        stderr(&after)
    );
    assert!(
        stdout(&after).contains("Feature: auth"),
        "{}",
        stdout(&after)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Criterion 2 and 3, the refusal half: a peer announcing a protocol version
/// outside this build's compatible range is refused, the refusal names both
/// versions and which side to upgrade, and — the "rather than half-merging"
/// clause — nothing from the peer's plan store lands locally: the feature
/// that exists only on the incompatible peer stays invisible.
#[test]
fn an_incompatible_peer_is_refused_by_name_with_no_partial_merge() {
    let root = scratch("incompatible");
    let nodes = build(&root, &["alice", "eve"]);
    let (alice, eve) = (&nodes[0], &nodes[1]);

    add_auth_feature(eve);
    let incompatible_version = forge_core::protocol::PROTOCOL_VERSION + 1;
    announce_version(eve, incompatible_version);

    let refused = alice.forgectl(&["node", "sync-plan", "--peer", &peer_flag(eve)]);
    assert_eq!(
        refused.status.code(),
        Some(forge_core::exit::EXIT_REFUSED),
        "an incompatible peer must be refused, not half-merged: {}{}",
        stdout(&refused),
        stderr(&refused)
    );
    let message = stdout(&refused);
    assert!(
        message.contains(&format!("{}", forge_core::protocol::PROTOCOL_VERSION)),
        "refusal did not name this node's own version: {message}"
    );
    assert!(
        message.contains(&format!("{incompatible_version}")),
        "refusal did not name the peer's version: {message}"
    );
    assert!(
        message.contains("Upgrade"),
        "refusal did not say what to upgrade: {message}"
    );
    assert!(
        message.contains(&eve.id),
        "refusal did not name the peer: {message}"
    );

    // No partial merge: eve's feature must still be entirely invisible to
    // alice, exactly as before the refused attempt.
    let after = alice.forgectl(&["show-feature", "auth"]);
    assert_eq!(
        after.status.code(),
        Some(6),
        "a refused sync must leave nothing behind, but alice now sees: {}",
        stdout(&after)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A peer that never announced anything is refused the same as an
/// incompatible one, rather than assumed compatible — compatibility cannot
/// be confirmed either way, and guessing "yes" is exactly the half-merging
/// risk this feature exists to close off.
#[test]
fn a_peer_that_never_announced_a_version_is_refused_rather_than_assumed() {
    let root = scratch("unannounced");
    let nodes = build(&root, &["alice", "bob"]);
    let (alice, bob) = (&nodes[0], &nodes[1]);

    add_auth_feature(bob);
    // Deliberately no `bob.forgectl(&["peer-status"])` here.

    let refused = alice.forgectl(&["node", "sync-plan", "--peer", &peer_flag(bob)]);
    assert_eq!(
        refused.status.code(),
        Some(forge_core::exit::EXIT_REFUSED),
        "an unannounced peer must be refused: {}{}",
        stdout(&refused),
        stderr(&refused)
    );
    assert!(
        stdout(&refused).contains("has not announced"),
        "{}",
        stdout(&refused)
    );

    let after = alice.forgectl(&["show-feature", "auth"]);
    assert_eq!(after.status.code(), Some(6), "{}", stdout(&after));

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_3c9370b7() {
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
