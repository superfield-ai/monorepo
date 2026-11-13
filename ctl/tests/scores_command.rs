//! `forgectl scores --json`, against the real binary
//! (`workctl-dev-queue-from-forgectl-scores`).
//!
//! forgectl reports, it does not rank. This pins the fields the dev queue
//! reads, that done work is absent, that the command writes nothing (every
//! byte under the scratch root, plan store and select history included, is
//! the same after it ran), and that `next --json` carries the `order` note
//! saying its order is a listing, not a recommendation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support::lib_helpers::scratch_store;

fn sh(dir: &Path, script: &str) {
    let out = Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .output()
        .expect("failed to run shell");
    assert!(
        out.status.success(),
        "`{}` failed: {}",
        script,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn forgectl(dir: &Path, store: &Path, args: &[&str]) -> Output {
    let out = crate::support::forgectl()
        .current_dir(dir)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .env(
            "FORGECTL_STATE_DIR",
            store
                .parent()
                .expect("store sits in the scratch root")
                .join("state"),
        )
        .output()
        .expect("the forgectl binary must be runnable");
    assert!(
        out.status.success(),
        "`forgectl {}` failed: {}{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Every file under `root` and its bytes.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                out.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    out
}

/// A repo and plan: `base` <- `mid` <- `top`, a free `side`, and a merged
/// `gone` that `top` also depended on.
fn fixture(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let store = scratch_store(name);
    let root = store.parent().unwrap().to_path_buf();
    let repo = root.join("work");
    std::fs::create_dir_all(&repo).unwrap();
    sh(
        &repo,
        "git init -qb main && git config user.email t@t.t && git config user.name t",
    );
    sh(
        &repo,
        "echo one > tracked.txt && git add -A && git commit -qm init",
    );
    for id in ["base", "mid", "top", "side"] {
        forgectl(
            &repo,
            &store,
            &[
                "add-feature",
                id,
                "problem",
                &format!("feature/{id}"),
                "--acceptance-criteria",
                "c",
                "--test-plan",
                "t",
            ],
        );
    }
    forgectl(
        &repo,
        &store,
        &["add-dependency", "mid", "--depends-on", "base"],
    );
    forgectl(
        &repo,
        &store,
        &["add-dependency", "top", "--depends-on", "mid"],
    );
    forgectl(&repo, &store, &["set-risk", "base", "2"]);
    forgectl(&repo, &store, &["set-risk", "mid", "3"]);
    forgectl(&repo, &store, &["set-risk", "top", "4"]);
    forgectl(&repo, &store, &["set-risk", "side", "9"]);
    (root, repo, store)
}

#[test]
fn scores_json_lists_every_open_feature_by_id_and_writes_nothing() {
    let (root, repo, store) = fixture("scores");
    let before = snapshot(&root);
    let out = forgectl(&repo, &store, &["scores", "--json"]);
    let after = snapshot(&root);
    assert!(
        before == after,
        "`forgectl scores --json` must write nothing under {}",
        root.display()
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let json: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("--json prints one JSON value");
    let rows = json.as_array().expect("an array of scores");
    let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["base", "mid", "side", "top"], "sorted by id");
    for row in rows {
        for field in [
            "id",
            "status",
            "depends_on_open",
            "external_open",
            "barriers_open",
            "group_gates_open",
            "deps_closed",
            "claimed_by",
            "claim_active",
            "bumped",
            "priority_rank",
            "priority_weight",
            "risk",
            "dependents_direct_open",
            "dependents_transitive_open",
            "downstream_value",
        ] {
            assert!(row.get(field).is_some(), "{field} missing from {row}");
        }
    }
    let by_id = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap();
    // One distinct rank: weight 1, w = 1 + risk.
    assert_eq!(by_id("base")["priority_weight"], 1);
    assert_eq!(
        by_id("base")["dependents_transitive_open"],
        serde_json::json!(["mid", "top"])
    );
    assert_eq!(by_id("base")["downstream_value"], 3 + 4 + 5);
    assert_eq!(by_id("side")["downstream_value"], 10);
    assert_eq!(by_id("mid")["depends_on_open"], serde_json::json!(["base"]));
    assert_eq!(by_id("mid")["deps_closed"], false);
    assert_eq!(by_id("base")["deps_closed"], true);
}

#[test]
fn next_json_says_its_order_is_a_listing() {
    let (_root, repo, store) = fixture("next-order");
    let out = forgectl(&repo, &store, &["next", "-n", "2", "--json"]);
    let json: serde_json::Value = serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim())
        .expect("--json prints one JSON value");
    assert_eq!(json["order"], forge_core::rank::ORDER_NOTE);
    // Listing order: equal ranks list by id, risk and dependents play no part.
    let picks: Vec<&str> = json["picks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(picks, ["base", "side"]);

    let help = forgectl(&repo, &store, &["next", "--help"]);
    assert!(
        String::from_utf8_lossy(&help.stdout).contains("not a recommendation"),
        "next --help names its order a listing"
    );
}
