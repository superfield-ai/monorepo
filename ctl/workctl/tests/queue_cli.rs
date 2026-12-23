//! `workctl queue --json` and `forgectl scores --json`, both real binaries,
//! over one plan commit (`workctl-dev-queue-from-forgectl-scores`).
//!
//! forgectl reports the numbers; workctl builds the dev queue from them. This
//! pins that the two agree on every queued feature's value, that the queue
//! orders by value where ranks tie (and forgectl's own listing does not),
//! and that `workctl queue` writes nothing.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// `forgectl` belongs to another package, so `CARGO_BIN_EXE` does not cover
/// it. Built here (declared in `[package.metadata.ci] builds`) and found
/// beside this test binary in the target directory.
fn forgectl() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let workctl = PathBuf::from(&*std::env::var("CARGO_BIN_EXE_workctl").unwrap().leak());
            let path = workctl.with_file_name(format!("forgectl{}", std::env::consts::EXE_SUFFIX));
            let mut args = vec!["build", "-p", "forgectl", "--bin", "forgectl"];
            if workctl.to_string_lossy().contains("/release/") {
                args.push("--release");
            }
            let status = Command::new(env!("CARGO"))
                .current_dir(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
                .args(&args)
                .status()
                .expect("failed to run cargo build");
            assert!(status.success(), "cargo {:?} failed", args);
            assert!(path.exists(), "forgectl not found at {}", path.display());
            path
        })
        .clone()
}

fn scratch(name: &str) -> PathBuf {
    let root = PathBuf::from(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join(format!("workctl-queue-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn run(bin: &Path, repo: &Path, store: &Path, args: &[&str]) -> Output {
    let out = Command::new(bin)
        .current_dir(repo)
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_TRUNK")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_STATE_DIR", store.parent().unwrap().join("state"))
        .output()
        .expect("the binary must be runnable");
    assert!(
        out.status.success(),
        "`{} {}` failed: {}{}",
        bin.display(),
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn sh(dir: &Path, script: &str) {
    let out = Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "`{script}` failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                out.insert(entry.path(), std::fs::read(entry.path()).unwrap());
            }
        }
    }
    out
}

fn json(out: &Output) -> serde_json::Value {
    serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim())
        .expect("--json prints one JSON value")
}

#[test]
fn queue_json_agrees_with_forgectl_scores_on_one_plan_commit() {
    let root = scratch("agree");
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
    let store = root.join("work.plan");
    let forge = forgectl();
    for id in ["a-leaf", "z-unblocker", "held"] {
        run(
            &forge,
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
    run(
        &forge,
        &repo,
        &store,
        &["add-dependency", "held", "--depends-on", "z-unblocker"],
    );

    let scores = json(&run(&forge, &repo, &store, &["scores", "--json"]));
    let before = snapshot(&root);
    let queue = json(&run(
        Path::new(&*std::env::var("CARGO_BIN_EXE_workctl").unwrap().leak()),
        &repo,
        &store,
        &["queue", "--json"],
    ));
    assert!(
        before == snapshot(&root),
        "`workctl queue` must write nothing"
    );

    let entries = queue["queue"].as_array().expect("a queue array");
    let ids: Vec<&str> = entries.iter().map(|e| e["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        ["z-unblocker", "a-leaf"],
        "equal ranks: the higher downstream value first"
    );
    for e in entries {
        let s = scores
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == e["id"])
            .expect("every queued feature is scored");
        assert_eq!(e["downstream_value"], s["downstream_value"], "{}", e["id"]);
        assert_eq!(e["priority_rank"], s["priority_rank"], "{}", e["id"]);
    }

    // forgectl's own listing is id order on the same plan.
    let next = json(&run(&forge, &repo, &store, &["next", "-n", "2", "--json"]));
    let listed: Vec<&str> = next["picks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ["a-leaf", "z-unblocker"]);
}
