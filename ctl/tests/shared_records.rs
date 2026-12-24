//! `ctl-shared-batch-and-queue-records`: every writer of a plan sees the same queue and batch records, and the
//! node-local ones of before still work and can move. Real stores, real nodes, real `forgectl` processes.

use crate::multinode;
use crate::support;
use forge_core::batches::{BatchMember, BatchRecord, BatchState};
use forge_core::plan::sidecar::local_path;
use forge_core::plan::SaveOutcome;
use forge_core::Database;
use std::path::{Path, PathBuf};
use support::lib_helpers::*;

/// `local.json` as `forgectl` 0.25 wrote it: no `seq` and no `entered_by`.
const OLD_LOCAL: &str = r#"{
  "remediation_attempts": { "a": 2 },
  "merge_queue": [
    { "feature_id": "b", "branch": "feature/b", "branch_sha": "bbbb", "enqueued_at": 20,
      "speculative_commit": "cccc", "speculative_entries": ["x"], "expected_trunk_parent": "dddd" },
    { "feature_id": "a", "branch": "feature/a", "branch_sha": "aaaa", "enqueued_at": 10 }
  ],
  "composition_conflicts": { "c": ["src/lib.rs"] },
  "batches": { "nightly": {
      "name": "nightly", "expected_trunk": "t0", "tip_commit": "t1", "tip_tree": "t2", "state": "landed",
      "members": [ { "id": "a", "branch": "feature/a", "branch_sha": "aaaa", "position": 1, "merge_commit": "t1" } ],
      "evidence": { "verdict": "pass", "sha": "t1", "tree": "t2", "packages": ["forgectl"],
                    "source": "hand-run", "recorded_at": 7 },
      "composed_at": 5 } }
}"#;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("forgectl-shared-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// A plan with the tickets `a` to `d` and the node-local records of an older `forgectl`.
fn old_plan(root: &Path) -> PathBuf {
    let store = root.join("proj.plan");
    let mut db = Database::new();
    for id in ["a", "b", "c", "d"] {
        db.add_feature(make_feature(id));
    }
    db.save(&store).unwrap();
    std::fs::write(local_path(&store), OLD_LOCAL).unwrap();
    store
}

fn line(db: &Database) -> Vec<&str> {
    db.merge_queue
        .iter()
        .map(|e| e.feature_id.as_str())
        .collect()
}

fn local(store: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(local_path(store)).unwrap()).unwrap()
}

fn holds_no_records(store: &Path) -> bool {
    let local = local(store);
    local["merge_queue"] == serde_json::json!([])
        && local["composition_conflicts"] == serde_json::json!({})
        && local.get("batches").is_none()
}

fn share(store: &Path) {
    let mut db = Database::load(store).unwrap();
    db.share_records();
    db.save(store).unwrap();
}

fn batch(name: &str, at: u64) -> BatchRecord {
    BatchRecord {
        name: name.into(),
        expected_trunk: "t0".into(),
        tip_commit: "t1".into(),
        tip_tree: "t2".into(),
        state: BatchState::Composed,
        members: vec![BatchMember {
            id: "a".into(),
            branch: "feature/a".into(),
            branch_sha: "aaaa".into(),
            position: 1,
            merge_commit: "t1".into(),
        }],
        evidence: None,
        composed_at: at,
        landed: None,
        composer: None,
    }
}

/// Nobody asked for sharing: the old records load, and a save keeps them where they were.
#[test]
fn an_unshared_plan_keeps_its_node_local_records() {
    let root = scratch("unshared");
    let store = old_plan(&root);
    let mut db = Database::load(&store).unwrap();
    assert!(!db.records_shared);
    assert_eq!(line(&db), ["b", "a"]);
    assert!(db.batches["nightly"].is_green());
    db.queue_add("d", "feature/d", "dddd", 30);
    db.save(&store).unwrap();
    assert_eq!(local(&store)["merge_queue"].as_array().unwrap().len(), 3);
    for name in ["shared-records.yaml", "queue", "batches", "queue-conflicts"] {
        assert!(!store.join(name).exists(), "{name}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_move_takes_every_old_record_and_clears_the_node_local_copy() {
    let root = scratch("move");
    let store = old_plan(&root);
    let before = Database::load(&store).unwrap();
    share(&store);
    assert!(holds_no_records(&store), "{}", local(&store));
    assert_eq!(local(&store)["remediation_attempts"]["a"], 2);

    let after = Database::load(&store).unwrap();
    assert!(after.records_shared);
    assert_eq!(
        line(&after),
        ["b", "a"],
        "the order is the line's, not the clock's"
    );
    assert_eq!(after.batches, before.batches);
    assert_eq!(after.composition_conflicts, before.composition_conflicts);
    let (old, new) = (&before.merge_queue[0], &after.merge_queue[0]);
    assert_eq!(new.speculative_commit, old.speculative_commit);
    assert_eq!(new.expected_trunk_parent, old.expected_trunk_parent);

    // Committed, and not written again by a save that changes nothing.
    let commits = plan_commit_count(&store);
    after.save(&store).unwrap();
    assert_eq!(plan_commit_count(&store), commits);
    let tree = git_out(&store, &["ls-tree", "-r", "--name-only", "HEAD"]);
    for file in [
        "shared-records.yaml",
        "queue/a.yaml",
        "queue/b.yaml",
        "batches/nightly.yaml",
        "queue-conflicts/c.yaml",
    ] {
        assert!(tree.lines().any(|l| l == file), "{file}: {tree}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// The two places a move can stop: before its commit and after it. Neither loses a record, and the next save ends it.
#[test]
fn a_move_cut_off_at_either_side_of_its_commit_loses_nothing() {
    let root = scratch("cut-off");
    let store = old_plan(&root);
    // git cannot move the plan branch, so the save fails at its last step.
    let bare = forge_core::plan::bare_dir(&store);
    let hook = bare.join("refs/heads/plan.lock");
    std::fs::write(&hook, "").unwrap();
    let mut db = Database::load(&store).unwrap();
    db.share_records();
    db.save(&store).unwrap_err();
    assert_eq!(db.last_save_outcome(), SaveOutcome::Failed);
    assert_eq!(local(&store)["merge_queue"].as_array().unwrap().len(), 2);
    assert!(local(&store)["batches"]["nightly"].is_object());
    std::fs::remove_file(&hook).unwrap();
    assert_eq!(line(&Database::load(&store).unwrap()), ["b", "a"]);

    // The commit landed and the process died before it cleared the node-local copy.
    share(&store);
    std::fs::write(local_path(&store), OLD_LOCAL).unwrap();
    let db = Database::load(&store).unwrap();
    assert_eq!(line(&db), ["b", "a"]);
    assert_eq!(db.batches.len(), 1);
    let commits = plan_commit_count(&store);
    db.save(&store).unwrap();
    assert_eq!(plan_commit_count(&store), commits);
    assert!(holds_no_records(&store));
    let _ = std::fs::remove_dir_all(&root);
}

/// An older `forgectl` on the node still writes `local.json`. What it adds joins the line; what contradicts the
/// plan's record is kept beside it, not used and not lost.
#[test]
fn records_an_older_forgectl_adds_later_join_or_stay() {
    let root = scratch("later");
    let store = old_plan(&root);
    share(&store);
    let later = OLD_LOCAL
        .replace("\"feature_id\": \"b\"", "\"feature_id\": \"d\"")
        .replace("\"composed_at\": 5", "\"composed_at\": 6");
    std::fs::write(local_path(&store), later).unwrap();
    for _ in 0..2 {
        let db = Database::load(&store).unwrap();
        assert_eq!(line(&db), ["b", "a", "d"]);
        assert_eq!(db.batches["nightly"].composed_at, 5);
        db.save(&store).unwrap();
        assert_eq!(local(&store)["merge_queue"], serde_json::json!([]));
        assert_eq!(local(&store)["batches"]["nightly"]["composed_at"], 6);
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// Two writers of one shared plan: different tickets both land, and the same batch is refused by name.
#[test]
fn shared_records_are_contested_like_any_plan_entity() {
    let root = scratch("contested");
    let store = old_plan(&root);
    share(&store);
    let mut one = Database::load(&store).unwrap();
    let mut two = Database::load(&store).unwrap();
    one.queue_add("c", "feature/c", "cccc", 40);
    two.queue_add("d", "feature/d", "dddd", 40);
    one.save(&store).unwrap();
    two.save(&store).unwrap();
    // Both took the same place in the line, and every reader orders them the same way.
    assert_eq!(line(&Database::load(&store).unwrap()), ["b", "a", "c", "d"]);

    let mut one = Database::load(&store).unwrap();
    let mut two = Database::load(&store).unwrap();
    one.put_batch(batch("next", 1));
    two.put_batch(batch("next", 2));
    one.save(&store).unwrap();
    let refused = two.save(&store).unwrap_err();
    assert_eq!(two.last_save_outcome(), SaveOutcome::Refused);
    assert!(refused.contains("batches/next.yaml"), "{refused}");
    assert_eq!(
        Database::load(&store).unwrap().batches["next"].composed_at,
        1
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Many `forgectl queue-add` processes at once on a shared plan. Each says it entered
/// its ticket, so each ticket is in the line.
#[test]
fn concurrent_queue_adds_all_stay_in_the_line() {
    {
        let root = scratch("adds-shared");
        let nodes = multinode::build(&root, &["a"]);
        let node = &nodes[0];
        let ids: Vec<String> = (0..8).map(|i| format!("t{i}")).collect();
        let mut db = Database::load(&node.plan_store).unwrap();
        for id in &ids {
            let mut feature = make_feature(id);
            feature.branch_sha = Some("a".repeat(40));
            db.add_feature(feature);
        }
        db.share_records();
        db.save(&node.plan_store).unwrap();
        let running: Vec<_> = ids
            .iter()
            .map(|id| node.forgectl_spawn(&["queue-add", id]))
            .collect();
        for child in running {
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{out:?}");
        }
        let db = Database::load(&node.plan_store).unwrap();
        let mut entered = line(&db);
        entered.sort_unstable();
        assert_eq!(entered, ids);
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Two nodes with a store each: after a sync both hold one line and one set of batches, also when each added some
/// and one took a ticket out.
#[test]
fn two_nodes_hold_the_same_line_after_a_sync() {
    let root = scratch("nodes");
    let nodes = multinode::build(&root, &["a", "b"]);
    let (a, b) = (&nodes[0], &nodes[1]);
    let mut db = Database::load(&a.plan_store).unwrap();
    for id in ["one", "two", "three"] {
        db.add_feature(make_feature(id));
    }
    db.queue_add("one", "feature/one", "1111", 10);
    db.share_records();
    db.save(&a.plan_store).unwrap();
    b.sync_from(a).unwrap();
    assert_eq!(line(&Database::load(&b.plan_store).unwrap()), ["one"]);

    let mut on_a = Database::load(&a.plan_store).unwrap();
    on_a.queue_add("two", "feature/two", "2222", 30);
    on_a.queue_remove("one");
    on_a.save(&a.plan_store).unwrap();
    let mut on_b = Database::load(&b.plan_store).unwrap();
    on_b.queue_add("three", "feature/three", "3333", 20);
    on_b.put_batch(batch("nightly", 9));
    on_b.save(&b.plan_store).unwrap();
    a.sync_from(b).unwrap();
    b.sync_from(a).unwrap();

    let (on_a, on_b) = (
        Database::load(&a.plan_store).unwrap(),
        Database::load(&b.plan_store).unwrap(),
    );
    assert_eq!(line(&on_a), ["three", "two"]);
    assert_eq!(on_a.merge_queue, on_b.merge_queue);
    assert_eq!(on_a.batches, on_b.batches);
    assert_eq!(on_a.batches["nightly"].composed_at, 9);
    let _ = std::fs::remove_dir_all(&root);
}
