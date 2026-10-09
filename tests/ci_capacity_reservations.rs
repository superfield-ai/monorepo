//! `ci-disk-reservations-never-released`, at the command surface: a finished
//! run's persisted disk reservation is released by `forgectl ci prune` once
//! its log is gone, and `forgectl ci capacity` lists every holder and names
//! that command. Real binary, own state directory — `ci prune` deletes.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod support;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-ci-capacity-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn forgectl(root: &Path, store: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .arg("--db")
        .arg(store)
        .args(args)
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_DB")
        .env("FORGECTL_NODE_KEY_PATH", support::absent_node_key())
        .current_dir(root)
        .output()
        .expect("the forgectl binary must be runnable")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn code(out: &Output) -> i32 {
    out.status
        .code()
        .expect("forgectl must not die from a signal")
}

/// The store, three finished runs with logs under this node's root, and a
/// persisted reservation for each — written where `run_ci` writes them.
fn seed(root: &Path) -> (PathBuf, PathBuf, PathBuf, Vec<String>) {
    let store = root.join("proj.plan");
    let out = forgectl(
        root,
        &store,
        &["add-feature", "a", "a problem", "feature/a", "--risk", "3"],
    );
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let node_root = root.join("state").join("forgectl").join("proj");
    let log_root = node_root.join("logs").join("ci");
    let disk_dir = node_root.join("capacity").join("disk");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut runs = Vec::new();
    for (i, feature) in ["one", "two", "three"].iter().enumerate() {
        let log = forge_ci::log::RunLog::open(&log_root, feature, now - i as u64).unwrap();
        log.output("stdout", now, "ok").unwrap();
        forge_ci::capacity::persist_disk_reservation(
            &disk_dir,
            log.run_id(),
            4096 * (i as u64 + 1),
        )
        .unwrap();
        runs.push(log.run_id().to_string());
    }
    (store, log_root, disk_dir, runs)
}

fn log_path(log_root: &Path, run_id: &str) -> PathBuf {
    let (y, m, d) = forge_ci::log::run_day(run_id).unwrap();
    log_root
        .join(format!("{y:04}"))
        .join(format!("{m:02}"))
        .join(format!("{d:02}"))
        .join(format!("{run_id}.jsonl"))
}

#[test]
fn ci_capacity_lists_every_persisted_reservation_and_names_the_release_command() {
    let root = scratch("capacity-lists");
    let (store, _log_root, _disk_dir, runs) = seed(&root);
    let out = forgectl(&root, &store, &["ci", "capacity"]);
    assert_eq!(code(&out), 0, "{}", stdout(&out));
    let text = stdout(&out);
    assert!(
        text.contains("persisted disk reservations: 3 holding 24576B"),
        "{text}"
    );
    assert!(text.contains("released by `forgectl ci prune`"), "{text}");
    for (i, run) in runs.iter().enumerate() {
        assert!(
            text.contains(&format!("  {run}  {}B  ", 4096 * (i + 1))),
            "{run} missing from:\n{text}"
        );
    }
    let json = forgectl(&root, &store, &["ci", "capacity", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&json)).expect("json");
    assert_eq!(v["reservations"].as_array().map(|a| a.len()), Some(3));
    assert_eq!(v["release_command"], "forgectl ci prune");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ci_prune_releases_exactly_the_reservations_whose_logs_are_gone() {
    let root = scratch("prune-releases");
    let (store, log_root, disk_dir, runs) = seed(&root);
    std::fs::remove_file(log_path(&log_root, &runs[1])).unwrap();

    let preview = forgectl(&root, &store, &["ci", "prune", "--dry-run"]);
    assert_eq!(code(&preview), 0, "{}", stdout(&preview));
    let text = stdout(&preview);
    assert!(
        text.contains(&format!(
            "would release disk reservation {} (8192 bytes)",
            runs[1]
        )),
        "{text}"
    );
    assert!(
        !text.contains(&format!("release disk reservation {}", runs[0])),
        "{text}"
    );
    assert_eq!(
        std::fs::read_dir(&disk_dir).unwrap().count(),
        3,
        "a dry run released something"
    );

    let done = forgectl(&root, &store, &["ci", "prune"]);
    assert_eq!(code(&done), 0, "{}", stdout(&done));
    let text = stdout(&done);
    assert!(
        text.contains(&format!(
            "released disk reservation {} (8192 bytes)",
            runs[1]
        )),
        "{text}"
    );
    assert!(
        text.contains("released 1 disk reservation(s), 8192 bytes"),
        "{text}"
    );
    assert!(disk_dir.join(format!("{}.json", runs[0])).exists());
    assert!(
        !disk_dir.join(format!("{}.json", runs[1])).exists(),
        "the stale reservation survived"
    );
    assert!(disk_dir.join(format!("{}.json", runs[2])).exists());

    let after = forgectl(&root, &store, &["ci", "capacity"]);
    assert!(
        stdout(&after).contains("persisted disk reservations: 2 holding 16384B"),
        "{}",
        stdout(&after)
    );

    let again = forgectl(&root, &store, &["ci", "prune"]);
    assert!(
        stdout(&again).contains("no disk reservation to release"),
        "{}",
        stdout(&again)
    );
    let _ = std::fs::remove_dir_all(&root);
}
