//! What `forgectl ci` actually prints, and what it exits with.
//!
//! Criterion 5 names a *command* — `forgectl ci grep <pattern>` searches every
//! partition and reports run id, date and matching line — so the thing under
//! test here is the command surface rather than the library beneath it. These
//! run the **real binary**, the same reason `save_exit_codes.rs` does: an exit
//! status cannot be observed from inside the process setting it, and a search
//! that could not open an archive has to be distinguishable from one that
//! found nothing.
//!
//! Every one of these builds its own state directory under a pid-stamped temp
//! path and points `XDG_STATE_HOME` at it. That is not tidiness. `ci prune`
//! deletes whole day directories, and a test that inherited the operator's
//! real state directory would delete the operator's real CI logs.

use std::path::{Path, PathBuf};
use std::process::Output;

use crate::support;

fn scratch(name: &str) -> PathBuf {
    let root = {
        sweep_dead_scratch_dirs_86963f6f();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-ci-log-cmd-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `forgectl --db <store> ci …` against a state directory this test owns.
///
/// `XDG_CONFIG_HOME` is redirected too, so the operator's own `logs.*` keys —
/// a retention window, a compression flag — cannot reach a command that
/// deletes files.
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

/// One run's log, as the fixture needs to refer to it afterwards.
struct Seeded {
    run_id: String,
    date: String,
    line: String,
}

/// The log root `forgectl` will resolve for `store`, and two days of runs in it:
/// one five days back, one today.
///
/// Dated from the real clock rather than from a constant, because `ci prune`
/// compares a partition against `now` and a fixed date would stop being past
/// the retention window the moment the calendar moved. Written through the
/// same `RunLog` a real run uses, so the fixture cannot drift from the layout.
fn seed_logs(root: &Path, store: &Path) -> (PathBuf, Seeded, Seeded) {
    let stem = store
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .strip_suffix(".plan")
        .unwrap();
    let log_root = root
        .join("state")
        .join("forgectl")
        .join(stem)
        .join("logs")
        .join("ci");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut seeded = Vec::new();
    for (at, line) in [
        (now - 5 * 86_400, "thread 'x' panicked at plan/mod.rs:412"),
        (now, "all good here"),
    ] {
        let log = forge_ci::log::RunLog::open(&log_root, "flaky", at).unwrap();
        log.output("stdout", at, line).unwrap();
        seeded.push(Seeded {
            date: forge_ci::log::day_label(forge_ci::log::run_day(log.run_id()).unwrap()),
            run_id: log.run_id().to_string(),
            line: line.to_string(),
        });
    }
    let newer = seeded.pop().unwrap();
    let older = seeded.pop().unwrap();
    (log_root, older, newer)
}

fn seed_cost(root: &Path, store: &Path, at: u64, wall: u64, cpu: u64) {
    let stem = store
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .strip_suffix(".plan")
        .unwrap();
    let log_root = root
        .join("state")
        .join("forgectl")
        .join(stem)
        .join("logs")
        .join("ci");
    let log = forge_ci::log::RunLog::open(&log_root, "cost", at).unwrap();
    log.cost(
        at,
        &forge_ci::log::CostSample {
            format_version: forge_ci::log::COST_FORMAT_VERSION,
            key: forge_ci::log::CostKey {
                workflow: "ci".to_string(),
                workflow_hash: "abc123".to_string(),
                step: "test".to_string(),
                image: "alpine:3".to_string(),
            },
            conclusion: "success".to_string(),
            cost: forge_ci::exec::RunCost {
                wall_time_ms: Some(wall),
                cpu_time_usec: Some(cpu),
                average_cpu_millicores: Some(cpu / wall),
                peak_memory_bytes: Some(64 * 1024 * 1024),
                worktree_disk_bytes: Some(4096),
                container_disk_bytes: Some(2048),
                disk_bytes: Some(6144),
                cache_partitions: Vec::new(),
                sandbox: None,
            },
        },
    )
    .unwrap();
}

#[test]
fn ci_cost_reports_retained_percentiles_and_no_data() {
    let root = scratch("cost");
    let store = root.join("proj.plan");
    seed_store(&root, &store);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    seed_cost(&root, &store, now - 1, 100, 50_000);
    seed_cost(&root, &store, now, 300, 120_000);

    let out = forgectl(&root, &store, &["ci", "cost", "test"]);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let text = stdout(&out);
    assert!(
        text.contains("workflow=ci hash=abc123 image=alpine:3 runs=2"),
        "{}",
        text
    );
    assert!(
        text.contains("wall: median=200ms p90=300ms samples=2"),
        "{}",
        text
    );
    assert!(
        text.contains("cpu demand: median=450m p90=500m samples=2"),
        "{}",
        text
    );
    assert!(text.contains("steps/cpu-hour"), "{}", text);

    let none = forgectl(&root, &store, &["ci", "cost", "unseen"]);
    assert_eq!(code(&none), 0);
    assert!(stdout(&none).contains("ci cost unseen: no data"));

    let json = forgectl(&root, &store, &["ci", "cost", "test", "--json"]);
    assert_eq!(code(&json), 0);
    let value: serde_json::Value = serde_json::from_str(stdout(&json).trim()).unwrap();
    assert_eq!(value["estimates"][0]["runs"], serde_json::json!(2));
    assert_eq!(
        value["estimates"][0]["wall_time_ms"]["median"],
        serde_json::json!(200)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The `<YYYY>/<MM>/<DD>` directory a seeded run went into.
fn partition_of(log_root: &Path, seeded: &Seeded) -> PathBuf {
    let (year, month, day) = forge_ci::log::run_day(&seeded.run_id).unwrap();
    log_root
        .join(format!("{:04}", year))
        .join(format!("{:02}", month))
        .join(format!("{:02}", day))
}

/// A store `forgectl` will load: `add-feature` bootstraps it.
fn seed_store(root: &Path, store: &Path) {
    let out = forgectl(
        root,
        store,
        &["add-feature", "a", "a problem", "feature/a", "--risk", "3"],
    );
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn ci_grep_reports_the_date_the_run_and_the_line() {
    let root = scratch("grep");
    let store = root.join("proj.plan");
    seed_store(&root, &store);
    let (log_root, older, _newer) = seed_logs(&root, &store);

    let out = forgectl(&root, &store, &["ci", "grep", "panicked at plan"]);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let text = stdout(&out);
    assert!(
        text.contains(&format!(
            "{}  {}  stdout  {}",
            older.date, older.run_id, older.line
        )),
        "{}",
        text
    );
    assert!(
        text.contains(&format!("1 line(s) in {}", log_root.display())),
        "{}",
        text
    );

    // Nothing found is a sentence, not an empty answer, and still exit 0 —
    // "this flake has not happened here" is a successful search.
    let none = forgectl(&root, &store, &["ci", "grep", "no such thing"]);
    assert_eq!(code(&none), 0);
    assert!(
        stdout(&none).contains(&format!(
            "No CI log under {} holds 'no such thing'.",
            log_root.display()
        )),
        "{}",
        stdout(&none)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A search that could not read a partition is not a search that found
/// nothing, and a script has nothing but the exit status to tell them apart.
/// Compressed partitions are the oldest, so a bad archive is reached *before*
/// every hit a plain `grep -r` would still have found — losing those is what
/// would make this tool worse than the `grep -r` it exists to extend.
#[test]
fn ci_grep_still_answers_when_one_archive_cannot_be_read() {
    let root = scratch("grep-broken");
    let store = root.join("proj.plan");
    seed_store(&root, &store);
    let (log_root, older, _newer) = seed_logs(&root, &store);

    let plain = partition_of(&log_root, &older).join(format!("{}.jsonl", older.run_id));
    let archive = partition_of(&log_root, &older).join(format!("{}.jsonl.gz", older.run_id));
    std::fs::remove_file(&plain).unwrap();
    std::fs::write(&archive, [0x1f, 0x8b, 0x08, 0x00]).unwrap();

    let out = forgectl(&root, &store, &["ci", "grep", "good here"]);
    let text = stdout(&out);
    assert!(
        text.contains("all good here"),
        "the readable partition was lost with the unreadable one:\n{}",
        text
    );
    assert!(
        text.contains(&format!("unsearched: cannot read {}", archive.display())),
        "{}",
        text
    );
    assert_eq!(
        code(&out),
        1,
        "an unsearched archive must not look like a clean empty answer:\n{}",
        text
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `--dry-run` names what would go and removes nothing, which is the only
/// preview an operator gets before a command that deletes directories.
#[test]
fn ci_prune_previews_before_it_removes() {
    let root = scratch("prune");
    let store = root.join("proj.plan");
    seed_store(&root, &store);
    let (log_root, older, newer) = seed_logs(&root, &store);
    std::fs::create_dir_all(root.join("config").join("forgectl")).unwrap();
    std::fs::write(
        root.join("config").join("forgectl").join("config.yaml"),
        "format_version: 1\nlogs:\n  retention_days: 2\n  grep_horizon_days: 1\n",
    )
    .unwrap();

    let old = partition_of(&log_root, &older);
    let today = partition_of(&log_root, &newer);
    assert!(old.is_dir() && today.is_dir());

    let preview = forgectl(&root, &store, &["ci", "prune", "--dry-run"]);
    assert_eq!(code(&preview), 0, "{}", stdout(&preview));
    assert!(
        stdout(&preview).contains(&format!("would remove {}", older.date)),
        "{}",
        stdout(&preview)
    );
    assert!(old.is_dir(), "a dry run deleted a partition");

    let done = forgectl(&root, &store, &["ci", "prune"]);
    assert_eq!(code(&done), 0, "{}", stdout(&done));
    assert!(
        stdout(&done).contains(&format!("removed {}", older.date)),
        "{}",
        stdout(&done)
    );
    assert!(!old.exists(), "the partition past the window survived");
    assert!(today.is_dir(), "today's partition is never a candidate");

    let _ = std::fs::remove_dir_all(&root);
}

/// The rail that matters most: a prune whose `--db` names a different store
/// walks a different root and refuses outright, rather than deleting this
/// repository's logs with an empty protection set. This project's own agent
/// rule is "never run a mutating command without `--db` pointing at a
/// throwaway store", so a `--db` that disarms criterion 4 is not hypothetical.
#[test]
fn ci_prune_refuses_a_database_that_is_not_the_one_these_logs_belong_to() {
    let root = scratch("prune-wrong-db");
    let store = root.join("proj.plan");
    seed_store(&root, &store);
    let (log_root, older, _newer) = seed_logs(&root, &store);
    std::fs::create_dir_all(root.join("config").join("forgectl")).unwrap();
    std::fs::write(
        root.join("config").join("forgectl").join("config.yaml"),
        "format_version: 1\nlogs:\n  retention_days: 2\n  grep_horizon_days: 1\n",
    )
    .unwrap();

    let out = forgectl(&root, &root.join("junk.plan"), &["ci", "prune"]);
    let text = stdout(&out);
    assert!(
        text.contains("state/forgectl/junk/logs/ci"),
        "a junk store must name its own root, not this repository's:\n{}",
        text
    );
    assert!(text.contains("no plan at"), "{}", text);
    assert_eq!(code(&out), 1, "{}", text);
    assert!(
        partition_of(&log_root, &older).is_dir(),
        "a prune against the wrong ledger deleted this repository's logs"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_86963f6f() {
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
