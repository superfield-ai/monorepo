//! `ci-disk-reservations-never-released`, at the command surface: a finished
//! run's persisted disk reservation is released by `forgectl ci prune` once
//! its log is gone, and `forgectl ci capacity` lists every holder and names
//! that command. Real binary, own state directory — `ci prune` deletes.
//!
//! `ci-capacity-remeasures-finished-reservations`: a run whose log is still
//! retained holds the log's measured size, not the working-set estimate it
//! stored; the estimate is shown beside it and prune reports the difference.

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
    // Every log is a few bytes of "ok", so each run holds the minimum
    // retained-log reservation, not the 4096/8192/12288 it stored.
    let min = forge_ci::capacity::MIN_RETAINED_LOG_RESERVATION;
    assert!(
        text.contains(&format!(
            "persisted disk reservations: 3 holding {}B",
            3 * min
        )),
        "{text}"
    );
    assert!(text.contains("released by `forgectl ci prune`"), "{text}");
    for (i, run) in runs.iter().enumerate() {
        let stored = 4096 * (i as u64 + 1);
        assert!(
            text.contains(&format!("  {run}  {min}B  ")),
            "{run} missing from:\n{text}"
        );
        let note = format!("(estimated {stored}B at reservation)");
        assert_eq!(
            text.lines().any(|l| l.contains(run) && l.contains(&note)),
            stored != min,
            "{run} estimate note wrong in:\n{text}"
        );
    }
    let json = forgectl(&root, &store, &["ci", "capacity", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&json)).expect("json");
    assert_eq!(v["reservations"].as_array().map(|a| a.len()), Some(3));
    let two = v["reservations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["run_id"] == runs[1])
        .expect("the second run is listed");
    assert_eq!(two["disk_bytes"], min);
    assert_eq!(two["stored_bytes"], 8192);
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
    // runs[2] stored 12288 and holds the minimum; runs[0] stored exactly the
    // minimum; runs[1] has no log to measure against.
    let min = forge_ci::capacity::MIN_RETAINED_LOG_RESERVATION;
    let overstated = 12288 - min;
    assert!(
        text.contains(&format!("would re-measure {overstated} bytes")),
        "{text}"
    );
    assert_eq!(
        std::fs::read_dir(&disk_dir).unwrap().count(),
        3,
        "a dry run released something"
    );
    assert_eq!(
        forge_ci::capacity::persisted_reservations(&disk_dir, 0)
            .iter()
            .map(|r| r.stored_bytes)
            .sum::<u64>(),
        24576,
        "a dry run rewrote the stored estimates"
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
    assert!(
        text.contains(&format!("re-measured {overstated} bytes")),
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
        stdout(&after).contains(&format!(
            "persisted disk reservations: 2 holding {}B",
            2 * min
        )),
        "{}",
        stdout(&after)
    );

    let again = forgectl(&root, &store, &["ci", "prune"]);
    assert!(
        stdout(&again).contains("no disk reservation to release"),
        "{}",
        stdout(&again)
    );
    assert!(
        !stdout(&again).contains("re-measured"),
        "the records were not rewritten by the first prune:\n{}",
        stdout(&again)
    );
    let _ = std::fs::remove_dir_all(&root);
}
