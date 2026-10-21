//! The host sampler against a fixture `/proc` and `/sys` tree: the points, their values, their labels, and the
//! failure paths (a missing file, a garbled file). No Postgres and no real `/proc` is read.

use anomaly::conventions::METRIC_LABELS;
use anomaly::model::{MetricKind, MetricRow};
use melt_telemetry::hostmetrics::{Fs, Sampler};
use std::path::{Path, PathBuf};

const STAT_1: &str = "cpu  1000 0 500 8000 500 0 0 0 0 0\ncpu0 1000 0 500 8000 500 0 0 0 0 0\n";
const STAT_2: &str = "cpu  1300 0 700 8400 600 0 0 0 0 0\n";
const MEMINFO: &str = "MemTotal:       16000000 kB\nMemFree:         1000000 kB\nMemAvailable:    4000000 kB\nSwapTotal:       2000000 kB\nSwapFree:        1500000 kB\n";
const LOADAVG: &str = "0.50 1.25 2.00 1/300 12345\n";
const DISKSTATS: &str = "   8       0 sda 100 0 2000 0 50 0 1000 0 0 0 0\n   8       1 sda1 90 0 1900 0 40 0 900 0 0 0 0\n   7       0 loop0 5 0 50 0 0 0 0 0 0 0 0\n 259       0 nvme0n1 10 0 400 0 20 0 600 0 0 0 0\n";
const NETDEV: &str = "Inter-|   Rx                                                |  Tx\n face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    lo: 9999 10 0 0 0 0 0 0 9999 10 0 0 0 0 0 0\n  eth0: 5000 50 3 0 0 0 0 0 7000 70 4 0 0 0 0 0\n  eth1: 100 1 1 0 0 0 0 0 200 2 2 0 0 0 0 0\n";

fn tree(name: &str, stat: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("melt-hostmetrics-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for d in [
        "proc/net",
        "sys/block/sda",
        "sys/block/nvme0n1",
        "sys/block/loop0",
    ] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    for (f, body) in [
        ("proc/stat", stat),
        ("proc/meminfo", MEMINFO),
        ("proc/loadavg", LOADAVG),
        ("proc/diskstats", DISKSTATS),
        ("proc/net/dev", NETDEV),
    ] {
        std::fs::write(root.join(f), body).unwrap();
    }
    root
}

fn fs(_: &Path) -> Option<Fs> {
    Some(Fs {
        total_bytes: 1000.0,
        available_bytes: 100.0,
        inodes: 200.0,
        inodes_free: 50.0,
    })
}

fn sampler(root: &Path) -> Sampler {
    Sampler::new(root, Path::new("/data"), "node-7", None).with_statvfs(fs)
}

fn get<'a>(rows: &'a [MetricRow], name: &str) -> &'a MetricRow {
    rows.iter()
        .find(|r| r.name == name)
        .unwrap_or_else(|| panic!("no point named {name}"))
}

fn near(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-9, "{a} != {b}");
}

#[test]
fn a_fixture_tree_gives_the_expected_points() {
    let root = tree("points", STAT_1);
    let rows = sampler(&root).sample(1_000);
    let v = |n: &str| get(&rows, n).value;
    near(v("system.cpu.time.busy"), 15.0);
    near(v("system.cpu.time.idle"), 85.0);
    near(v("system.memory.limit"), 16_000_000.0 * 1024.0);
    near(v("system.memory.usage"), 12_000_000.0 * 1024.0);
    near(v("system.memory.available"), 4_000_000.0 * 1024.0);
    near(v("system.memory.utilization"), 0.75);
    near(v("system.paging.usage"), 500_000.0 * 1024.0);
    near(v("system.paging.utilization"), 0.25);
    near(v("system.cpu.load_average.1m"), 0.5);
    near(v("system.cpu.load_average.5m"), 1.25);
    near(v("system.cpu.load_average.15m"), 2.0);
    near(v("system.filesystem.usage"), 900.0);
    near(v("system.filesystem.utilization"), 0.9);
    near(v("system.filesystem.inodes.free"), 50.0);
    near(v("system.filesystem.inodes.utilization"), 0.75);
    // Whole disks only: sda and nvme0n1, not the partition sda1 and not loop0.
    near(v("system.disk.operations.read"), 110.0);
    near(v("system.disk.io.read"), 2400.0 * 512.0);
    near(v("system.disk.operations.write"), 70.0);
    near(v("system.disk.io.write"), 1600.0 * 512.0);
    // Every interface but loopback.
    near(v("system.network.io.receive"), 5100.0);
    near(v("system.network.io.transmit"), 7200.0);
    near(v("system.network.errors.receive"), 4.0);
    near(v("system.network.errors.transmit"), 6.0);
    // One reading has no interval to take a CPU utilization over.
    assert!(rows.iter().all(|r| r.name != "system.cpu.utilization"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn kinds_follow_the_data_model() {
    let root = tree("kinds", STAT_1);
    let rows = sampler(&root).sample(1_000);
    let io = get(&rows, "system.network.io.receive");
    assert_eq!(io.kind, MetricKind::Sum);
    assert!(io.monotonic);
    assert_eq!(io.temporality, 2);
    assert_eq!(io.unit, "By");
    let mem = get(&rows, "system.memory.utilization");
    assert_eq!(mem.kind, MetricKind::Gauge);
    assert!(!mem.monotonic);
    assert_eq!(mem.time_unix_nano, 1_000);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn cpu_utilization_comes_from_the_second_reading() {
    let root = tree("cpu", STAT_1);
    let mut s = sampler(&root);
    s.sample(1_000);
    std::fs::write(root.join("proc/stat"), STAT_2).unwrap();
    let rows = s.sample(2_000);
    // busy +500 ticks, idle +500 ticks.
    near(get(&rows, "system.cpu.utilization").value, 0.5);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn every_series_passes_the_conventions() {
    let root = tree("conv", STAT_1);
    let mut s = Sampler::new(&root, Path::new("/data"), "node-7", Some("acme")).with_statvfs(fs);
    s.sample(1);
    std::fs::write(root.join("proc/stat"), STAT_2).unwrap();
    let rows = s.sample(2);
    assert!(rows.len() > 20);
    for r in &rows {
        r.validate().unwrap_or_else(|e| panic!("{}: {e:?}", r.name));
        let labels = r.labels.as_object().unwrap();
        assert_eq!(labels["host.name"], "node-7");
        assert!(labels.keys().all(|k| METRIC_LABELS.contains(&k.as_str())));
        assert_eq!(labels.len(), 2, "{}: host.name and the tenant only", r.name);
    }
    let bare = sampler(&root).sample(3);
    for r in &bare {
        let labels = r.labels.as_object().unwrap();
        assert_eq!(labels.len(), 1, "{}: host.name and nothing else", r.name);
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_missing_or_garbled_file_drops_only_its_own_points() {
    let root = tree("bad", STAT_1);
    std::fs::remove_file(root.join("proc/meminfo")).unwrap();
    std::fs::write(root.join("proc/loadavg"), "not numbers\n").unwrap();
    std::fs::write(root.join("proc/stat"), "cpu  1 2\n").unwrap();
    let rows = sampler(&root).sample(1);
    assert!(rows.iter().all(|r| !r.name.starts_with("system.memory")));
    assert!(rows.iter().all(|r| !r.name.starts_with("system.paging")));
    assert!(rows.iter().all(|r| !r.name.contains("load_average")));
    assert!(rows.iter().all(|r| !r.name.starts_with("system.cpu.time")));
    near(get(&rows, "system.network.io.receive").value, 5100.0);
    near(get(&rows, "system.filesystem.utilization").value, 0.9);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_empty_root_gives_no_points_and_no_panic() {
    let root = std::env::temp_dir().join(format!("melt-hostmetrics-empty-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let rows = Sampler::new(&root, Path::new("/nowhere"), "n", None)
        .with_statvfs(|_| None)
        .sample(1);
    assert!(rows.is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_real_statvfs_reads_a_directory() {
    let fs = melt_telemetry::hostmetrics::statvfs(Path::new(".")).unwrap();
    assert!(fs.total_bytes > 0.0 && fs.available_bytes <= fs.total_bytes);
    assert!(melt_telemetry::hostmetrics::statvfs(Path::new("/no/such/dir")).is_none());
}
