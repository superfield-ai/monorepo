//! `ci-disk-reservations-never-released`, at the command surface: a finished
//! run's persisted disk reservation is released by `forgectl ci prune` once
//! its log is gone, and `forgectl ci capacity` lists every holder and names
//! that command. Real binary, own state directory — `ci prune` deletes.
//!
//! `ci-capacity-remeasures-finished-reservations`: a run whose log is still
//! retained holds the log's measured size, not the working-set estimate it
//! stored; the estimate is shown beside it and prune reports the difference.

use std::path::{Path, PathBuf};
use std::process::Output;

use crate::support;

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
    crate::support::forgectl()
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

/// `ci-cache-partitions-reclaimed`: prune takes exactly the partition whose
/// checkout is gone, names its size, and leaves a live checkout's partition
/// and a markerless directory alone; capacity lists them first.
#[test]
fn ci_prune_reclaims_the_partition_of_a_checkout_that_no_longer_exists() {
    let root = scratch("partition-reclaim");
    let (store, _log_root, _disk_dir, _runs) = seed(&root);
    let cache_root = root
        .join("state")
        .join("forgectl")
        .join("proj")
        .join("cache");
    let live = root.join("wt-live");
    let dead = root.join("wt-dead");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::create_dir_all(&dead).unwrap();
    let mounts = vec![forge_core::CacheMount {
        name: "target".to_string(),
        key: String::new(),
        paths: vec!["/workspace/target".to_string()],
        ephemeral: false,
        read_only: false,
    }];
    for wt in [&live, &dead] {
        let prepared =
            forge_core::cache::prepare_mounts_in(&cache_root, "ci", &mounts, wt, "/workspace")
                .unwrap();
        let p0 = cache_root
            .join(prepared.partitions[0].split_once('=').unwrap().1)
            .join("p0");
        std::fs::write(p0.join("artifact"), vec![0u8; 8192]).unwrap();
    }
    // A markerless directory beside them: shared, never touched.
    std::fs::create_dir_all(cache_root.join("ci").join("registry").join("_").join("p0")).unwrap();
    std::fs::remove_dir_all(&dead).unwrap();

    let cap = forgectl(&root, &store, &["ci", "capacity"]);
    let text = stdout(&cap);
    assert!(text.contains("cache partitions: 2 per-checkout"), "{text}");
    assert!(
        text.contains("(gone)") && text.contains("(present)"),
        "{text}"
    );

    let preview = forgectl(&root, &store, &["ci", "prune", "--dry-run"]);
    let text = stdout(&preview);
    assert!(text.contains("would reclaim cache partition"), "{text}");
    assert!(text.contains("wt-dead is gone"), "{text}");
    assert!(!text.contains("wt-live"), "{text}");
    assert_eq!(
        forge_core::cache::checkout_partitions(&cache_root, 0).len(),
        2,
        "a dry run removed something"
    );

    let done = forgectl(&root, &store, &["ci", "prune"]);
    let text = stdout(&done);
    assert!(text.contains("reclaimed 1 cache partition(s)"), "{text}");
    let left = forge_core::cache::checkout_partitions(&cache_root, 0);
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].checkout_exists);
    assert!(cache_root
        .join("ci")
        .join("registry")
        .join("_")
        .join("p0")
        .exists());

    let again = forgectl(&root, &store, &["ci", "prune"]);
    assert!(
        stdout(&again).contains("no cache partition to reclaim"),
        "{}",
        stdout(&again)
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// `ci-ephemeral-target-partitions`: per-run build directories are listed with
/// their owner, an orphan (owner gone) is named in capacity and removed by
/// prune, and a live run's directory is never touched.
#[test]
fn ci_prune_removes_a_run_directory_whose_run_is_gone_and_keeps_a_live_one() {
    let root = scratch("run-dirs");
    let (store, _log_root, _disk_dir, _runs) = seed(&root);
    let cache_root = root
        .join("state")
        .join("forgectl")
        .join("proj")
        .join("cache");
    let work = root.join("wt");
    std::fs::create_dir_all(&work).unwrap();
    let mounts = vec![forge_core::CacheMount {
        name: "target".to_string(),
        key: String::new(),
        paths: vec!["/workspace/target".to_string()],
        ephemeral: true,
        read_only: false,
    }];
    // A live run: this test process owns it.
    let live =
        forge_core::cache::prepare_mounts_in(&cache_root, "ci", &mounts, &work, "/workspace")
            .unwrap();
    let live_dir = live.ephemeral_dirs[0].clone();
    // A run that died: same shape, an owner that cannot exist.
    let dead =
        forge_core::cache::prepare_mounts_in(&cache_root, "ci", &mounts, &work, "/workspace")
            .unwrap();
    let dead_dir = dead.ephemeral_dirs[0].clone();
    std::fs::write(
        dead_dir.join(forge_core::cache::RUN_MARKER),
        "4194300\n1\n1\n",
    )
    .unwrap();
    std::fs::write(dead_dir.join("p0").join("artifact"), vec![0u8; 16384]).unwrap();

    let cap = forgectl(&root, &store, &["ci", "capacity"]);
    let text = stdout(&cap);
    assert!(
        text.contains("run build directories: 1 live, 1 orphaned"),
        "{text}"
    );
    assert!(text.contains("owner pid 4194300"), "{text}");

    let preview = forgectl(&root, &store, &["ci", "prune", "--dry-run"]);
    let text = stdout(&preview);
    assert!(
        text.contains("would remove orphaned run directory"),
        "{text}"
    );
    assert!(dead_dir.exists(), "a dry run removed something");

    let done = forgectl(&root, &store, &["ci", "prune"]);
    let text = stdout(&done);
    assert!(text.contains("removed orphaned run directory"), "{text}");
    assert!(!dead_dir.exists(), "the orphan survived");
    assert!(live_dir.exists(), "a live run's directory was removed");
    let _ = std::fs::remove_dir_all(&root);
}

/// `ci-build-footprint-budget`: capacity shows the budget, where the bytes
/// are, and what eviction would take next, oldest use first.
#[test]
fn ci_capacity_shows_the_cache_budget_its_breakdown_and_the_eviction_order() {
    let root = scratch("budget-view");
    let (store, _log_root, _disk_dir, _runs) = seed(&root);
    let cache_root = root
        .join("state")
        .join("forgectl")
        .join("proj")
        .join("cache");
    let entries = cache_root.join("ci/rustc-store/_/p0/entries");
    let now = std::time::SystemTime::now();
    for (key, idle_secs) in [("aa11", 90_000u64), ("bb22", 40_000), ("cc33", 20_000)] {
        let dir = entries.join(&key[..2]).join(key);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("libz.rlib.zst"), vec![9u8; 8192]).unwrap();
        let meta = dir.join("meta.json");
        std::fs::write(&meta, "{}").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&meta)
            .unwrap()
            .set_modified(now - std::time::Duration::from_secs(idle_secs))
            .unwrap();
    }
    let out = forgectl(&root, &store, &["ci", "capacity"]);
    let text = stdout(&out);
    assert!(text.contains("cache budget:"), "{text}");
    assert!(text.contains("in 3 entries"), "{text}");
    let order: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("would evict next: compile-store entry"))
        .collect();
    assert_eq!(order.len(), 3, "{text}");
    assert!(
        order[0].contains("aa11") && order[1].contains("bb22") && order[2].contains("cc33"),
        "oldest use first: {order:?}"
    );
    let json = forgectl(&root, &store, &["ci", "capacity", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&stdout(&json)).expect("json");
    assert_eq!(v["cache_budget"]["breakdown"]["store_entry_count"], 3);
    assert!(v["cache_budget"]["budget_bytes"].as_u64().unwrap() > 0);
    let _ = std::fs::remove_dir_all(&root);
}

/// `ci-cache-auto-reclaim`: a partition written before the checkout marker
/// existed has no known checkout. `ci capacity` lists it as unknown, and
/// neither `ci prune` nor a run removes it.
#[test]
fn ci_capacity_lists_pre_marker_partitions_as_unknown_and_prune_keeps_them() {
    let root = scratch("unknown-partitions");
    let (store, _log_root, _disk_dir, _runs) = seed(&root);
    let cache_root = root
        .join("state")
        .join("forgectl")
        .join("proj")
        .join("cache");
    let old = cache_root.join("ci/target/_/checkout-00000000deadbeef");
    std::fs::create_dir_all(old.join("p0")).unwrap();
    std::fs::write(old.join("p0/artifact"), vec![0u8; 8192]).unwrap();
    // Shared mounts are not per-checkout partitions.
    std::fs::create_dir_all(cache_root.join("ci/cargo-registry/_/p0")).unwrap();

    let cap = stdout(&forgectl(&root, &store, &["ci", "capacity"]));
    assert!(cap.contains("unknown cache partitions: 1"), "{cap}");
    assert!(cap.contains("checkout-00000000deadbeef"), "{cap}");
    assert!(!cap.contains("unknown  ci/cargo-registry"), "{cap}");

    let done = forgectl(&root, &store, &["ci", "prune", "--idle-secs", "0"]);
    assert_eq!(code(&done), 0);
    assert!(
        old.join("p0/artifact").exists(),
        "prune removed an unmarked partition"
    );
    let _ = std::fs::remove_dir_all(&root);
}
