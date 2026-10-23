//! `ci-cache-target-sweep`: fixtures are small fake cargo target trees under
//! the test's own temp root; no real cache is touched.

use super::*;
use std::time::{Duration, SystemTime};

const DAY: u64 = 86_400;

fn root(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "forge-target-sweep-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn now_pair() -> (u64, SystemTime) {
    let t = SystemTime::now();
    (
        t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
        t,
    )
}

/// A file of `kb` KiB last read `read_ago` and last written `write_ago`.
fn file(p: &Path, kb: usize, read_ago: u64, write_ago: u64, t: SystemTime) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, vec![5u8; kb * 1024]).unwrap();
    let f = std::fs::File::options().write(true).open(p).unwrap();
    f.set_times(
        std::fs::FileTimes::new()
            .set_accessed(t - Duration::from_secs(read_ago))
            .set_modified(t - Duration::from_secs(write_ago)),
    )
    .unwrap();
}

/// One cargo unit, in every place cargo files one, all with the same times.
fn unit(profile: &Path, name: &str, hash: &str, read_ago: u64, write_ago: u64, t: SystemTime) {
    let u = format!("{name}-{hash}");
    file(
        &profile.join(format!("deps/lib{u}.rlib")),
        64,
        read_ago,
        write_ago,
        t,
    );
    file(
        &profile.join(format!("deps/lib{u}.rmeta")),
        8,
        read_ago,
        write_ago,
        t,
    );
    file(
        &profile.join(format!("deps/{u}.d")),
        1,
        read_ago,
        write_ago,
        t,
    );
    file(
        &profile.join(format!(".fingerprint/{u}/lib-{name}")),
        1,
        read_ago,
        write_ago,
        t,
    );
    file(
        &profile.join(format!("build/{u}/output")),
        4,
        read_ago,
        write_ago,
        t,
    );
    file(
        &profile.join(format!("incremental/{u}/s-x/dep-graph.bin")),
        32,
        read_ago,
        write_ago,
        t,
    );
}

fn unit_present(profile: &Path, name: &str, hash: &str) -> bool {
    let u = format!("{name}-{hash}");
    [
        profile.join(format!("deps/lib{u}.rlib")),
        profile.join(format!(".fingerprint/{u}")),
        profile.join(format!("build/{u}")),
        profile.join(format!("incremental/{u}")),
    ]
    .iter()
    .all(|p| p.exists())
}

fn unit_gone(profile: &Path, name: &str, hash: &str) -> bool {
    let u = format!("{name}-{hash}");
    [
        profile.join(format!("deps/lib{u}.rlib")),
        profile.join(format!("deps/lib{u}.rmeta")),
        profile.join(format!("deps/{u}.d")),
        profile.join(format!(".fingerprint/{u}")),
        profile.join(format!("build/{u}")),
        profile.join(format!("incremental/{u}")),
    ]
    .iter()
    .all(|p| !p.exists())
}

const NEEDED: [(&str, &str); 2] = [
    ("serde", "0a1b2c3d4e5f6071"),
    ("midcrate", "1111222233334444"),
];
const STALE: (&str, &str) = ("oldcrate", "9999888877776666");

/// A persistent target mount with three recorded runs (20, 15 and 12 days
/// ago) and three units:
/// - `serde`, written a month ago and read by the last run: the current
///   lockfile needs it;
/// - `midcrate`, idle ten days (past the idle rule) but read by one of the
///   last three runs: the lockfile still names it;
/// - `oldcrate`, untouched for a month, before any recorded run: a crate the
///   lockfile dropped.
fn fixture(cache: &Path, t: SystemTime, now: u64) -> (PathBuf, PathBuf) {
    let mount = cache.join("proj/unprofiled-nosecrets/ci/target/_");
    let profile = mount.join("p0/debug");
    for ago in [20 * DAY, 15 * DAY, 12 * DAY] {
        stamp_run(&mount, now - ago).unwrap();
    }
    unit(&profile, NEEDED[0].0, NEEDED[0].1, 3600, 30 * DAY, t);
    unit(&profile, NEEDED[1].0, NEEDED[1].1, 10 * DAY, 25 * DAY, t);
    unit(&profile, STALE.0, STALE.1, 30 * DAY, 30 * DAY, t);
    // Something cargo writes that is not a unit is never touched.
    file(&profile.join(".cargo-lock"), 0, 40 * DAY, 40 * DAY, t);
    (mount, profile)
}

#[test]
fn a_sweep_keeps_what_the_lockfile_needs_and_frees_the_stale_units() {
    let cache = root("keep");
    let (now, t) = now_pair();
    let (_mount, profile) = fixture(&cache, t, now);
    let swept = sweep(&cache, now, Policy::default());
    for (name, hash) in NEEDED {
        assert!(
            unit_present(&profile, name, hash),
            "{name} must survive: {swept:?}"
        );
    }
    assert!(unit_gone(&profile, STALE.0, STALE.1), "{swept:?}");
    assert_eq!(swept.len(), 1, "{swept:?}");
    assert_eq!(swept[0].unit, format!("{}-{}", STALE.0, STALE.1));
    assert!(swept[0].bytes >= 100 * 1024, "{swept:?}");
    assert!(profile.join(".cargo-lock").exists());
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn with_no_recorded_runs_the_idle_rule_alone_decides() {
    let cache = root("no-runs");
    let (now, t) = now_pair();
    let (mount, profile) = fixture(&cache, t, now);
    std::fs::remove_dir_all(mount.join(RUNS_DIR)).unwrap();
    sweep(&cache, now, Policy::default());
    assert!(unit_present(&profile, NEEDED[0].0, NEEDED[0].1));
    assert!(unit_gone(&profile, NEEDED[1].0, NEEDED[1].1));
    assert!(unit_gone(&profile, STALE.0, STALE.1));
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn a_target_a_live_run_holds_is_never_swept_and_a_dead_holder_does_not_count() {
    let cache = root("held");
    let (now, t) = now_pair();
    let (mount, profile) = fixture(&cache, t, now);
    let h = hold(&mount).unwrap();
    assert!(sweep(&cache, now, Policy::default()).is_empty());
    assert!(
        unit_present(&profile, STALE.0, STALE.1),
        "a held target is untouched"
    );
    // The holder's owner is gone (pid 0 never runs): no custody.
    std::fs::write(&h, "0.0").unwrap();
    assert_eq!(sweep(&cache, now, Policy::default()).len(), 1);
    assert!(unit_gone(&profile, STALE.0, STALE.1));
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn a_live_per_run_directory_is_never_swept() {
    let cache = root("run-dir");
    let (now, t) = now_pair();
    let run = cache.join("proj/trust/ci/target/run/run-live");
    let profile = run.join("p0/debug");
    unit(&profile, STALE.0, STALE.1, 30 * DAY, 30 * DAY, t);
    std::fs::write(
        run.join(crate::cache::RUN_MARKER),
        format!("{}\n0\n1\n", std::process::id()),
    )
    .unwrap();
    assert!(sweep(&cache, now, Policy::default()).is_empty());
    assert!(unit_present(&profile, STALE.0, STALE.1));
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn make_room_sweeps_before_refusing_and_reports_the_bytes_in_the_run_record() {
    let cache = root("make-room");
    let (now, t) = now_pair();
    let (_mount, profile) = fixture(&cache, t, now);
    let used = crate::cache_budget::breakdown(&cache, now, 900).total_persistent;
    // Over budget by less than the stale unit: the sweep alone makes room.
    let budget = used - 50 * 1024;
    let out = crate::cache_budget::make_room(
        &cache,
        budget,
        0,
        &|| None,
        now,
        900,
        &|_| false,
        Policy::default(),
    )
    .unwrap();
    assert!(out.evicted.is_empty(), "nothing whole was evicted: {out:?}");
    assert!(out.swept_bytes >= 100 * 1024, "{out:?}");
    assert!(out.used_after <= budget);
    let record = serde_json::to_value(&out).unwrap();
    assert_eq!(record["swept_bytes"].as_u64(), Some(out.swept_bytes));
    assert!(out
        .lines()
        .iter()
        .any(|l| l.contains("swept 1 stale build units")));
    for (name, hash) in NEEDED {
        assert!(unit_present(&profile, name, hash));
    }
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
fn under_budget_make_room_does_not_sweep() {
    let cache = root("under");
    let (now, t) = now_pair();
    let (_mount, profile) = fixture(&cache, t, now);
    let out = crate::cache_budget::make_room(
        &cache,
        u64::MAX,
        0,
        &|| None,
        now,
        900,
        &|_| false,
        Policy::default(),
    )
    .unwrap();
    assert!(out.swept.is_empty());
    assert!(unit_present(&profile, STALE.0, STALE.1));
    let _ = std::fs::remove_dir_all(&cache);
}
