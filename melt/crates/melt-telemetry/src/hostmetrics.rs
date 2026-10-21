//! Host hardware metrics for the collector: CPU, memory, swap, load, disk space, disk I/O and network.
//!
//! The sampler runs as an ordinary user. It reads `/proc/stat`, `/proc/meminfo`, `/proc/loadavg`,
//! `/proc/diskstats` and `/proc/net/dev`, lists `/sys/block` to tell whole disks from partitions, and calls
//! `statvfs` on the data directory. It runs no tool and needs no capability. A tree that is missing a file
//! produces no points for that file, and the rest still come out.
//!
//! Every series carries `host.name` and nothing else, plus `tenant.id` only when the operator names a tenant
//! (a read is tenant scoped, so a host with no tenant is read by no one). See `docs/design/telemetry.md`.
//! There are no GPU metrics: no vendor tool is read.

use anomaly::conventions::{HOST_NAME, TENANT_ID};
use anomaly::model::{MetricKind, MetricRow};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// `/proc/stat` counts CPU time in ticks of 1/`USER_HZ` s. Linux fixes `USER_HZ` at 100 on every architecture
/// it runs on, so it is not read from `sysconf`.
const USER_HZ: f64 = 100.0;
/// `/proc/diskstats` counts sectors of 512 bytes whatever the device sector size.
const SECTOR_BYTES: f64 = 512.0;

/// Free and total space of the filesystem at a path: `(block_size, blocks, blocks_available, files, files_free)`.
pub type StatVfs = fn(&Path) -> Option<Fs>;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fs {
    pub total_bytes: f64,
    /// Space an ordinary user may still use.
    pub available_bytes: f64,
    pub inodes: f64,
    pub inodes_free: f64,
}

/// `statvfs(3)` on `path`.
pub fn statvfs(path: &Path) -> Option<Fs> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut s = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: `c` is a NUL terminated path and `s` is a buffer of the size `statvfs` writes.
    if unsafe { libc::statvfs(c.as_ptr(), s.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: the call succeeded, so the buffer is filled.
    let s = unsafe { s.assume_init() };
    let block = s.f_frsize as f64;
    Some(Fs {
        total_bytes: s.f_blocks as f64 * block,
        available_bytes: s.f_bavail as f64 * block,
        inodes: s.f_files as f64,
        inodes_free: s.f_ffree as f64,
    })
}

/// CPU time in seconds, from the first line of `/proc/stat`: `(busy, idle)`.
fn parse_cpu(stat: &str) -> Option<(f64, f64)> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let n: Vec<f64> = line
        .split_whitespace()
        .skip(1)
        .map(|f| f.parse::<f64>())
        .collect::<Result<_, _>>()
        .ok()?;
    // user nice system idle iowait irq softirq steal. Guest time is already inside user and nice.
    if n.len() < 8 {
        return None;
    }
    let idle = n[3] + n[4];
    let busy = n[0] + n[1] + n[2] + n[5] + n[6] + n[7];
    Some((busy / USER_HZ, idle / USER_HZ))
}

/// `/proc/meminfo` as kilobyte fields converted to bytes.
fn meminfo(text: &str, key: &str) -> Option<f64> {
    let rest = text
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?;
    let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
    Some(kb * 1024.0)
}

/// `(1m, 5m, 15m)` from `/proc/loadavg`.
fn parse_load(text: &str) -> Option<(f64, f64, f64)> {
    let mut f = text.split_whitespace().map(|v| v.parse::<f64>());
    Some((f.next()?.ok()?, f.next()?.ok()?, f.next()?.ok()?))
}

/// Cumulative `(read_ops, read_bytes, write_ops, write_bytes)` over whole disks. `is_disk` says whether a
/// device name is a whole disk.
fn parse_diskstats(text: &str, is_disk: impl Fn(&str) -> bool) -> (f64, f64, f64, f64) {
    let mut t = (0.0, 0.0, 0.0, 0.0);
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        // major minor name reads merged sectors_read ms writes merged sectors_written ...
        if f.len() < 10 || !is_disk(f[2]) {
            continue;
        }
        let num = |i: usize| f[i].parse::<f64>().unwrap_or(0.0);
        t.0 += num(3);
        t.1 += num(5) * SECTOR_BYTES;
        t.2 += num(7);
        t.3 += num(9) * SECTOR_BYTES;
    }
    t
}

/// Cumulative `(rx_bytes, tx_bytes, rx_errors, tx_errors)` over every interface but loopback.
fn parse_net(text: &str) -> (f64, f64, f64, f64) {
    let mut t = (0.0, 0.0, 0.0, 0.0);
    for line in text.lines() {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        if name.trim() == "lo" {
            continue;
        }
        let f: Vec<f64> = rest
            .split_whitespace()
            .map(|v| v.parse().unwrap_or(0.0))
            .collect();
        // rx: bytes packets errs drop fifo frame compressed multicast, tx: bytes packets errs ...
        if f.len() < 11 {
            continue;
        }
        t.0 += f[0];
        t.1 += f[8];
        t.2 += f[2];
        t.3 += f[10];
    }
    t
}

/// A virtual device that has no hardware behind it.
fn virtual_device(name: &str) -> bool {
    ["loop", "ram", "zram", "fd"]
        .iter()
        .any(|p| name.starts_with(p))
}

pub struct Sampler {
    root: PathBuf,
    data_dir: PathBuf,
    labels: Value,
    statvfs: StatVfs,
    /// The last `(busy, idle)` CPU seconds, for the utilization over the interval.
    last_cpu: Option<(f64, f64)>,
    start_unix_nano: i64,
}

impl Sampler {
    /// `root` is `/` on a host. A test points it at a fixture tree with `proc/` and `sys/block/`.
    pub fn new(root: &Path, data_dir: &Path, host: &str, tenant: Option<&str>) -> Sampler {
        let mut labels = Map::new();
        if let Some(t) = tenant.filter(|t| !t.is_empty()) {
            labels.insert(TENANT_ID.into(), json!(t));
        }
        labels.insert(HOST_NAME.into(), json!(host));
        Sampler {
            root: root.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            labels: Value::Object(labels),
            statvfs,
            last_cpu: None,
            start_unix_nano: now_unix_nano(),
        }
    }

    /// Replace the `statvfs` call, so a test does not depend on the disk it runs on.
    pub fn with_statvfs(mut self, f: StatVfs) -> Sampler {
        self.statvfs = f;
        self
    }

    fn read(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join(rel)).ok()
    }

    fn is_whole_disk(&self, name: &str) -> bool {
        !virtual_device(name) && self.root.join("sys/block").join(name).exists()
    }

    /// One reading of every metric at `time_unix_nano`. Utilization of the CPU needs two readings, so the
    /// first call leaves it out.
    pub fn sample(&mut self, time_unix_nano: i64) -> Vec<MetricRow> {
        let mut gauges: Vec<(&str, &str, f64)> = Vec::new();
        let mut gauge = |name, unit, value| gauges.push((name, unit, value));
        let mut sums: Vec<(&str, &str, f64)> = Vec::new();

        if let Some(cpu) = self.read("proc/stat").as_deref().and_then(parse_cpu) {
            sums.push(("system.cpu.time.busy", "s", cpu.0));
            sums.push(("system.cpu.time.idle", "s", cpu.1));
            if let Some(last) = self.last_cpu.replace(cpu) {
                let (busy, idle) = (cpu.0 - last.0, cpu.1 - last.1);
                if busy >= 0.0 && idle >= 0.0 && busy + idle > 0.0 {
                    gauge("system.cpu.utilization", "1", busy / (busy + idle));
                }
            }
        }
        if let Some(m) = self.read("proc/meminfo") {
            if let (Some(total), Some(avail)) =
                (meminfo(&m, "MemTotal"), meminfo(&m, "MemAvailable"))
            {
                gauge("system.memory.limit", "By", total);
                gauge("system.memory.usage", "By", total - avail);
                gauge("system.memory.available", "By", avail);
                if total > 0.0 {
                    gauge("system.memory.utilization", "1", (total - avail) / total);
                }
            }
            if let (Some(total), Some(free)) = (meminfo(&m, "SwapTotal"), meminfo(&m, "SwapFree")) {
                gauge("system.paging.limit", "By", total);
                gauge("system.paging.usage", "By", total - free);
                if total > 0.0 {
                    gauge("system.paging.utilization", "1", (total - free) / total);
                }
            }
        }
        if let Some((a, b, c)) = self.read("proc/loadavg").as_deref().and_then(parse_load) {
            gauge("system.cpu.load_average.1m", "1", a);
            gauge("system.cpu.load_average.5m", "1", b);
            gauge("system.cpu.load_average.15m", "1", c);
        }
        if let Some(fs) = (self.statvfs)(&self.data_dir) {
            gauge("system.filesystem.limit", "By", fs.total_bytes);
            gauge("system.filesystem.available", "By", fs.available_bytes);
            gauge(
                "system.filesystem.usage",
                "By",
                fs.total_bytes - fs.available_bytes,
            );
            if fs.total_bytes > 0.0 {
                gauge(
                    "system.filesystem.utilization",
                    "1",
                    (fs.total_bytes - fs.available_bytes) / fs.total_bytes,
                );
            }
            gauge("system.filesystem.inodes.free", "{inode}", fs.inodes_free);
            if fs.inodes > 0.0 {
                gauge(
                    "system.filesystem.inodes.utilization",
                    "1",
                    (fs.inodes - fs.inodes_free) / fs.inodes,
                );
            }
        }
        if let Some(d) = self.read("proc/diskstats") {
            let (ro, rb, wo, wb) = parse_diskstats(&d, |n| self.is_whole_disk(n));
            sums.push(("system.disk.operations.read", "{operation}", ro));
            sums.push(("system.disk.io.read", "By", rb));
            sums.push(("system.disk.operations.write", "{operation}", wo));
            sums.push(("system.disk.io.write", "By", wb));
        }
        if let Some(n) = self.read("proc/net/dev") {
            let (rx, tx, rxe, txe) = parse_net(&n);
            sums.push(("system.network.io.receive", "By", rx));
            sums.push(("system.network.io.transmit", "By", tx));
            sums.push(("system.network.errors.receive", "{error}", rxe));
            sums.push(("system.network.errors.transmit", "{error}", txe));
        }
        let gauges = gauges
            .into_iter()
            .map(|(n, u, v)| self.row(n, u, MetricKind::Gauge, false, v, time_unix_nano));
        let sums = sums
            .into_iter()
            .map(|(n, u, v)| self.row(n, u, MetricKind::Sum, true, v, time_unix_nano));
        gauges.chain(sums).collect()
    }

    fn row(
        &self,
        name: &str,
        unit: &str,
        kind: MetricKind,
        monotonic: bool,
        value: f64,
        time_unix_nano: i64,
    ) -> MetricRow {
        MetricRow {
            name: name.into(),
            unit: unit.into(),
            kind,
            monotonic,
            // A gauge has no temporality. A sum is cumulative since the sampler started.
            temporality: if kind == MetricKind::Sum { 2 } else { 0 },
            start_unix_nano: if kind == MetricKind::Sum {
                self.start_unix_nano
            } else {
                0
            },
            time_unix_nano,
            value,
            histogram: Value::Null,
            labels: self.labels.clone(),
            exemplars: Vec::new(),
        }
    }
}

pub fn now_unix_nano() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
