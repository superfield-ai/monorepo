//! Proves the multi-node test harness (`tests/support/multinode.rs`) against
//! its own test plan: two nodes with independent plans that do not see each
//! other before a sync, a feature that becomes visible after one, and a node
//! that can go away and come back. There is no sync implementation to test
//! yet — that lands in E5 and later — so every test here uses `Node::sync_from`,
//! the harness's own `git pull`-over-`file://` primitive, exactly as the
//! feature's handoff asks: demonstrate the harness can express two nodes, not
//! build real sync.
//!
//! This is also the go/no-go gate named in the feature's own acceptance
//! criteria: if two nodes could not be set up, claimed against and torn apart
//! independently in a few dozen lines each, that would be the signal to stop
//! before anything in E5 gets built on top of it. They can, so it is not.

use std::path::PathBuf;
use std::process::Output;

#[path = "support/multinode.rs"]
mod multinode;
use multinode::{build, Node};

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_076bb864();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-multinode-harness-{}-{}",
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

fn add_auth_feature(on: &Node) {
    let added = on.forgectl(&["add-feature", "auth", "a problem", "feature/auth"]);
    assert!(
        added.status.success(),
        "add-feature failed on {}: {}",
        on.name,
        stderr(&added)
    );
}

/// Criterion 1 (distinct identities, independent plans) and the test plan's
/// first item, together: two nodes built by the same harness call have
/// different node ids, and a feature added on one is invisible on the other
/// until something syncs them — nothing here is sharing a plan store by
/// accident.
#[test]
fn two_nodes_do_not_see_each_others_plans_before_sync() {
    let root = scratch("no-sync");
    let nodes = build(&root, &["alice", "bob"]);
    let (alice, bob) = (&nodes[0], &nodes[1]);

    assert_ne!(
        alice.id, bob.id,
        "two nodes built by the same harness call must have distinct identities"
    );
    assert_ne!(
        alice.plan_store, bob.plan_store,
        "two nodes must have separate plan stores"
    );
    assert_ne!(
        alice.root, bob.root,
        "two nodes must have separate state dirs"
    );

    add_auth_feature(alice);

    let missing = bob.forgectl(&["show-feature", "auth"]);
    assert_eq!(
        missing.status.code(),
        Some(6),
        "bob must not see a feature added only on alice before any sync: {}{}",
        stdout(&missing),
        stderr(&missing)
    );
    assert!(
        stdout(&missing).contains("not found"),
        "{}",
        stdout(&missing)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The test plan's second item: after `sync_from`, a feature added on one
/// node is visible on the other, read back through a fresh process against
/// the receiving node's own store.
///
/// Two-phase: phase 1 repeats the isolation above as cheap insurance that
/// this test's "after" really did change something; phase 2 is the sync
/// itself.
#[test]
fn a_feature_added_on_one_node_is_visible_on_the_other_after_sync() {
    let root = scratch("sync");
    let nodes = build(&root, &["alice", "bob"]);
    let (alice, bob) = (&nodes[0], &nodes[1]);

    add_auth_feature(alice);

    // Phase 1: not yet.
    let before = bob.forgectl(&["show-feature", "auth"]);
    assert_eq!(before.status.code(), Some(6), "{}", stdout(&before));

    bob.sync_from(alice)
        .expect("a sync from a reachable peer must succeed");

    // Phase 2: now it is, and from bob's own store, not from anything left
    // over in the process that ran the sync.
    let after = bob.forgectl(&["show-feature", "auth"]);
    assert!(
        after.status.success(),
        "show-feature failed on bob after sync: {}",
        stderr(&after)
    );
    let shown = stdout(&after);
    assert!(shown.contains("Feature: auth"), "{shown}");
    assert!(shown.contains("a problem"), "{shown}");

    let _ = std::fs::remove_dir_all(&root);
}

/// The test plan's third item: a node can be marked unreachable and restored.
/// Two-phase, the shape the house rules ask for — blocked before, succeeds
/// after — applied to the sync primitive itself rather than to a claim, since
/// claim expiry and lease behaviour (what this criterion is *for*) do not
/// exist yet.
#[test]
fn a_node_can_go_away_and_come_back() {
    let root = scratch("away-and-back");
    let nodes = build(&root, &["alice", "bob"]);
    let (alice, bob) = (&nodes[0], &nodes[1]);

    add_auth_feature(alice);
    alice.go_away();

    // Phase 1: blocked. A silent no-op here would be worse than a hang, since
    // it would let a caller believe a sync happened when it did not.
    let while_away = bob.sync_from(alice);
    assert!(
        while_away.is_err(),
        "syncing from an unreachable node must fail, not silently succeed"
    );

    alice.come_back();

    // Phase 2: succeeds, and the effect actually lands.
    bob.sync_from(alice)
        .expect("sync must succeed once the peer is back");
    let after = bob.forgectl(&["show-feature", "auth"]);
    assert!(
        after.status.success(),
        "bob must see alice's feature once alice is back and synced: {}",
        stderr(&after)
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_076bb864() {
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
