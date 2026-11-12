//! The live view of a CI run (`forgectl-ci-shows-progress-cheapest-first`).
//!
//! The job runs in a container that flowd starts, and flowd returns the job's
//! output only when the job ends. A run that took 17 minutes wrote 630 bytes
//! to its log for the first 10. This module is the part of forgectl that looks
//! at the container while it runs, through the docker CLI, and does three
//! things with what it sees:
//!
//! - It finds the container by the `forgectl.run` label the run put on it, and
//!   keeps a note beside the run's slot (`slots::live_path`) with the feature,
//!   the live gate and the container name. `forgectl peers` prints that note.
//! - It reads the gate marker lines (`crate::gates`) from `docker logs` and
//!   writes a `gate_start` or `gate_end` record to the run's jsonl the moment
//!   each one appears.
//! - It samples the container's memory use and keeps the peak, which the run's
//!   `run_end` record carries, flagged when it passes 80 percent of the limit.
//! - It reads the container's cumulative cpu time from its own `cpu.stat`
//!   (`usage_usec`), through `docker exec`, and keeps the last reading of each
//!   container. A run of several commands has one container per command, so the
//!   readings of the finished ones are added to the live one. A container whose
//!   `cpu.stat` cannot be read leaves the figure `None`, never `0`. The last
//!   reading is the cpu spent up to the final poll, so a container that exits
//!   between two polls loses the cpu of that gap: the figure is a lower bound.
//!
//! Docker is reached through [`Docker`], so the tests drive the loop with a
//! scripted one.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use forge_core::config::MemoryFlagBasis;

use crate::gates::{self, Tracker};
use crate::log::RunLog;

/// The label every CI container carries with the run id.
pub const RUN_LABEL: &str = "forgectl.run";
/// The label every CI container carries with the feature id.
pub const FEATURE_LABEL: &str = "forgectl.feature";
/// A run above this share of its memory limit is flagged on `run_end`.
pub const MEMORY_FLAG_PERCENT: u64 = 80;

/// The docker CLI, as far as the watcher uses it.
pub trait Docker: Send + Sync {
    /// The command's output (stdout then stderr) when it exits 0.
    fn run(&self, args: &[String]) -> Option<String>;
}

/// The real docker CLI.
pub struct CliDocker;

impl Docker for CliDocker {
    fn run(&self, args: &[String]) -> Option<String> {
        let out = std::process::Command::new("docker")
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        Some(text)
    }
}

/// The name a run's container is given: stable, readable, unique to the run.
pub fn container_name(run_id: &str) -> String {
    let safe: String = run_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("forgectl-ci-{safe}")
}

/// The name a run's job container is actually given on the daemon:
/// [`container_name`] plus a token unique to this process and moment.
///
/// A run id is unique only within one state directory's log folder: it is
/// the second the run started and the feature id. The docker daemon is shared
/// by every project, plan store and test on the host, so two runs of a
/// feature with the same id in the same second would ask for one name, and
/// the second `docker run` fails with `Conflict. The container name ... is
/// already in use`. The labels still carry the bare run id, and every lookup
/// (`docker ps --filter label=...`) goes through them, never through the name.
pub fn job_container_name(run_id: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let token = format!(
        "{:x}{:08x}{:x}",
        std::process::id(),
        nanos,
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    format!("{}-{}", container_name(run_id), token)
}

/// The docker arguments that give a CI container its labels.
pub fn label_args(feature: &str, run_id: &str) -> Vec<String> {
    vec![
        "--label".to_string(),
        format!("{FEATURE_LABEL}={feature}"),
        "--label".to_string(),
        format!("{RUN_LABEL}={run_id}"),
    ]
}

/// The docker arguments that name a CI container and label it.
pub fn identity_args(feature: &str, run_id: &str) -> Vec<String> {
    let mut args = vec!["--name".to_string(), container_name(run_id)];
    args.extend(label_args(feature, run_id));
    args
}

/// Bytes in a size docker prints (`6.3GiB`, `512MiB`, `8g`, `100kB`).
pub fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: f64 = number.parse().ok()?;
    let factor: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" => 1e3,
        "kib" => 1024.0,
        "m" | "mb" => 1e6,
        "mib" => 1024.0 * 1024.0,
        "g" | "gb" => 1e9,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" => 1e12,
        "tib" => 1024.0_f64.powi(4),
        _ => return None,
    };
    Some((number * factor) as u64)
}

/// Bytes in a `docker run --memory` value (`12g`, `12GiB`, `512m`,
/// `12884901888`). docker reads every unit of the flag as binary, with or
/// without `i` and `b`, so `12g` is 12 GiB. [`parse_size`] keeps the printed
/// units of a `docker stats` figure, where `kB` and `GiB` differ.
pub fn parse_memory_flag(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: f64 = number.parse().ok()?;
    let unit = unit.trim().to_ascii_lowercase();
    let unit = unit.strip_suffix('b').unwrap_or(&unit);
    let unit = unit.strip_suffix('i').unwrap_or(unit);
    let power = match unit {
        "" => 0,
        "k" => 1,
        "m" => 2,
        "g" => 3,
        "t" => 4,
        "p" => 5,
        _ => return None,
    };
    Some((number * 1024.0_f64.powi(power)) as u64)
}

/// `(used, limit)` from a `docker stats` memory column, `6.3GiB / 8GiB`.
pub fn parse_mem_usage(text: &str) -> Option<(u64, u64)> {
    let (used, limit) = text.trim().split_once('/')?;
    Some((parse_size(used)?, parse_size(limit)?))
}

/// What the watcher saw over the run.
#[derive(Debug, Clone, Default)]
pub struct Summary {
    /// The `docker stats` peak: usage minus inactive file. It counts active
    /// page cache, so it is the figure the alert threshold is defined on.
    pub peak_memory_bytes: Option<u64>,
    /// The working set peak: `anon` plus `shmem` from the container's cgroup
    /// `memory.stat`. Beside `peak_memory_bytes` because page cache is
    /// reclaimable and the processes' own memory is not
    /// (`ci-run-records-oom-kill-as-infrastructure-failure`).
    pub peak_working_set_bytes: Option<u64>,
    /// `oom_kill` from the container's cgroup `memory.events`, the largest
    /// reading across the containers behind one run name. `None` when no
    /// reading ever succeeded.
    pub oom_kill: Option<u64>,
    pub memory_limit_bytes: Option<u64>,
    /// Which peak [`Summary::memory_high`] compares with the limit
    /// (`ci.memory_flag_basis`).
    pub memory_flag_basis: MemoryFlagBasis,
    /// Cpu time of the run's containers in microseconds, from `cpu.stat`.
    /// `None` when no reading ever succeeded.
    pub cpu_time_usec: Option<u64>,
    pub container: Option<String>,
    /// The gate markers already written, so the caller can write the rest of
    /// the finished output without repeating them.
    pub seen: Tracker,
    pub gate_records_written: usize,
}

impl Summary {
    /// The peak the flag is defined on: the `docker stats` one, or the
    /// working set when the project chose that basis.
    pub fn flagged_peak_bytes(&self) -> Option<u64> {
        match self.memory_flag_basis {
            MemoryFlagBasis::DockerStats => self.peak_memory_bytes,
            MemoryFlagBasis::WorkingSet => self.peak_working_set_bytes,
        }
    }

    /// Whether the basis's peak passed [`MEMORY_FLAG_PERCENT`] of the limit.
    pub fn memory_high(&self) -> bool {
        match (self.flagged_peak_bytes(), self.memory_limit_bytes) {
            (Some(peak), Some(limit)) if limit > 0 => {
                peak.saturating_mul(100) > limit.saturating_mul(MEMORY_FLAG_PERCENT)
            }
            _ => false,
        }
    }

    /// Did the kernel OOM-kill a process in this run's container?
    pub fn memory_exhausted(&self) -> bool {
        self.oom_kill.unwrap_or(0) > 0
    }

    /// The fields the run's `run_end` record carries.
    pub fn run_end_fields(&self) -> serde_json::Value {
        serde_json::json!({
            "peak_memory_bytes": self.peak_memory_bytes,
            "peak_memory_metric_basis": "docker stats MemUsage (usage minus inactive file)",
            "peak_working_set_bytes": self.peak_working_set_bytes,
            "peak_working_set_metric_basis": "cgroup memory.stat anon + shmem",
            "memory_events_oom_kill": self.oom_kill,
            "memory_limit_bytes": self.memory_limit_bytes,
            "memory_high": self.memory_high(),
            "memory_flag_percent": MEMORY_FLAG_PERCENT,
            "memory_flag_basis": self.memory_flag_basis.as_str(),
            "cpu_time_usec": self.cpu_time_usec,
        })
    }
}

/// What a watcher needs to know about its run.
pub struct Config {
    pub feature: String,
    pub run_id: String,
    pub log: Option<RunLog>,
    /// Where the live note goes (`slots::live_path`).
    pub note: Option<PathBuf>,
    /// The memory limit the run asked for, used until docker reports one.
    pub limit_hint: Option<u64>,
    /// Which peak the memory flag compares with the limit.
    pub memory_flag_basis: MemoryFlagBasis,
    pub interval: Duration,
}

struct State {
    summary: Summary,
    since: u64,
    gate_since: Option<u64>,
    /// Cpu of the containers that have finished.
    cpu_banked: u64,
    /// Last reading of the container that is up now.
    cpu_live: Option<u64>,
    /// Which container the last reading came from (its init process's start
    /// time), so two containers behind one name are never merged.
    cpu_identity: Option<String>,
}

impl State {
    fn new(summary: Summary, since: u64) -> State {
        State {
            summary,
            since,
            gate_since: None,
            cpu_banked: 0,
            cpu_live: None,
            cpu_identity: None,
        }
    }

    /// Take a reading of the live container's cumulative cpu. A new identity,
    /// or a reading below the last one, is a new container behind the same
    /// name: the last one's final reading is banked.
    fn cpu_reading(&mut self, usec: u64, identity: Option<String>) {
        if let Some(last) = self.cpu_live {
            let other = matches!((&self.cpu_identity, &identity), (Some(a), Some(b)) if a != b);
            if usec < last || other {
                self.cpu_banked += last;
            }
        }
        self.cpu_identity = identity;
        self.cpu_live = Some(usec);
        self.summary.cpu_time_usec = Some(self.cpu_banked + usec);
    }

    /// The live container is gone: its last reading is final.
    fn cpu_container_gone(&mut self) {
        if let Some(last) = self.cpu_live.take() {
            self.cpu_banked += last;
            self.cpu_identity = None;
            self.summary.cpu_time_usec = Some(self.cpu_banked);
        }
    }
}

/// The `pid1_start` token the exec command prints.
fn parse_identity(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix("pid1_start "))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// `usage_usec` out of a cgroup v2 `cpu.stat`, or cgroup v1 `cpuacct.usage`
/// (nanoseconds, a single number).
pub fn parse_cpu_usec(text: &str) -> Option<u64> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("usage_usec") {
            return parts.next()?.parse().ok();
        }
    }
    let mut lines = text
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with("pid1_start"));
    let only = lines.next()?;
    if lines.next().is_none() && only.trim().bytes().all(|b| b.is_ascii_digit()) {
        return only.trim().parse::<u64>().ok().map(|ns| ns / 1000);
    }
    None
}

/// `anon` + `shmem` from a cgroup `memory.stat`: the working set, memory the
/// processes hold rather than reclaimable page cache. `None` when either key
/// is absent (a cgroup v1 file), so unreadable stays unknown, never zero.
pub fn parse_working_set(text: &str) -> Option<u64> {
    let mut anon: Option<u64> = None;
    let mut shmem: Option<u64> = None;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let key = match parts.next() {
            Some(key) => key,
            None => continue,
        };
        let value = match parts.next() {
            Some(value) => value,
            None => continue,
        };
        match key {
            "anon" => anon = value.parse().ok(),
            "shmem" => shmem = value.parse().ok(),
            _ => {}
        }
    }
    Some(anon? + shmem?)
}

/// `oom_kill` from a cgroup `memory.events`.
pub fn parse_oom_kill(text: &str) -> Option<u64> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("oom_kill") {
            return parts.next()?.parse().ok();
        }
    }
    None
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn write_note(config: &Config, state: &State) {
    let Some(path) = &config.note else { return };
    let note = serde_json::json!({
        "feature": config.feature,
        "run": config.run_id,
        "container": state.summary.container,
        "gate": state.summary.seen.live(),
        "gate_since": state.gate_since,
    });
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, note.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|p| p.to_string()).collect()
}

/// One look at the run. Public for the tests.
fn poll(config: &Config, state: &mut State, docker: &dyn Docker) {
    if state.summary.container.is_none() {
        let filter = format!("label={RUN_LABEL}={}", config.run_id);
        state.summary.container = docker
            .run(&args(&[
                "ps",
                "--filter",
                &filter,
                "--format",
                "{{.Names}}",
            ]))
            .and_then(|out| out.lines().next().map(|l| l.trim().to_string()))
            .filter(|name| !name.is_empty());
    }
    let Some(name) = state.summary.container.clone() else {
        write_note(config, state);
        return;
    };
    let polled_at = now_secs();
    let mut reachable = false;
    if let Some(out) = docker.run(&args(&[
        "stats",
        "--no-stream",
        "--format",
        "{{.MemUsage}}",
        &name,
    ])) {
        reachable = true;
        if let Some((used, limit)) = parse_mem_usage(&out) {
            let peak = state.summary.peak_memory_bytes.unwrap_or(0).max(used);
            state.summary.peak_memory_bytes = Some(peak);
            // A container with no limit reports the host's memory as its
            // limit. A limit the run asked for is the better figure.
            state.summary.memory_limit_bytes = match config.limit_hint {
                Some(hint) => Some(hint),
                None => Some(limit),
            };
        }
    }
    // `sh -c` so one exec reads whichever cgroup file this host has.
    if let Some(out) = docker.run(&args(&[
        "exec",
        &name,
        "sh",
        "-c",
        "cat /sys/fs/cgroup/cpu.stat 2>/dev/null || cat /sys/fs/cgroup/cpuacct/cpuacct.usage 2>/dev/null; \
         cat /sys/fs/cgroup/memory.stat 2>/dev/null || cat /sys/fs/cgroup/memory/memory.stat 2>/dev/null; \
         cat /sys/fs/cgroup/memory.events 2>/dev/null || cat /sys/fs/cgroup/memory/memory.events 2>/dev/null; \
         echo \"pid1_start $(cut -d' ' -f22 /proc/1/stat 2>/dev/null)\"",
    ])) {
        if let Some(usec) = parse_cpu_usec(&out) {
            state.cpu_reading(usec, parse_identity(&out));
        }
        if let Some(working_set) = parse_working_set(&out) {
            let peak = state
                .summary
                .peak_working_set_bytes
                .unwrap_or(0)
                .max(working_set);
            state.summary.peak_working_set_bytes = Some(peak);
        }
        if let Some(oom) = parse_oom_kill(&out) {
            let seen = state.summary.oom_kill.unwrap_or(0).max(oom);
            state.summary.oom_kill = Some(seen);
        }
    }
    let since = state.since.to_string();
    if let Some(text) = docker.run(&args(&["logs", "--since", &since, &name])) {
        reachable = true;
        for event in state.summary.seen.absorb(&text) {
            if let Some(log) = &config.log {
                let _ = log.event(event.kind(), event.at(), event.fields());
            }
            state.summary.gate_records_written += 1;
            match &event {
                gates::GateEvent::Start { at, .. } => state.gate_since = Some(*at),
                gates::GateEvent::End { .. } => state.gate_since = None,
            }
        }
        // Two seconds of overlap: the tracker drops the repeats.
        state.since = polled_at.saturating_sub(2);
    }
    if !reachable {
        // The command's container ended. The next command's has a new id.
        state.summary.container = None;
        state.cpu_container_gone();
    }
    write_note(config, state);
}

/// A running watcher. [`Watch::finish`] stops it and returns what it saw.
pub struct Watch {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<Summary>>,
}

impl Drop for Watch {
    /// A run that returns early still stops its watcher.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Start watching the run described by `config`.
pub fn start(config: Config, docker: Arc<dyn Docker>) -> Watch {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let mut state = State::new(
            Summary {
                memory_limit_bytes: config.limit_hint,
                memory_flag_basis: config.memory_flag_basis,
                ..Summary::default()
            },
            now_secs().saturating_sub(2),
        );
        write_note(&config, &state);
        let tick = Duration::from_millis(100);
        let mut last: Option<std::time::Instant> = None;
        while !flag.load(Ordering::SeqCst) {
            if last.is_none_or(|at| at.elapsed() >= config.interval) {
                poll(&config, &mut state, docker.as_ref());
                last = Some(std::time::Instant::now());
            }
            std::thread::sleep(tick);
        }
        state.summary
    });
    Watch {
        stop,
        handle: Some(handle),
    }
}

impl Watch {
    pub fn finish(mut self) -> Summary {
        self.stop.store(true, Ordering::SeqCst);
        match self.handle.take() {
            Some(handle) => handle.join().unwrap_or_default(),
            None => Summary::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Answers by the docker subcommand, and counts what it was asked.
    struct Scripted {
        replies: Mutex<Vec<(String, Option<String>)>>,
        asked: Mutex<Vec<String>>,
    }

    impl Scripted {
        fn new(replies: &[(&str, Option<&str>)]) -> Scripted {
            Scripted {
                replies: Mutex::new(
                    replies
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.map(str::to_string)))
                        .collect(),
                ),
                asked: Mutex::new(Vec::new()),
            }
        }
    }

    impl Docker for Scripted {
        fn run(&self, args: &[String]) -> Option<String> {
            self.asked.lock().unwrap().push(args.join(" "));
            let replies = self.replies.lock().unwrap();
            replies
                .iter()
                .find(|(k, _)| k == &args[0])
                .and_then(|(_, v)| v.clone())
        }
    }

    fn config(dir: &std::path::Path) -> (Config, RunLog) {
        let log = RunLog::open(&dir.join("logs"), "feat", 1_700_000_000).unwrap();
        (
            Config {
                feature: "feat".into(),
                run_id: log.run_id().to_string(),
                log: Some(log.clone()),
                note: Some(dir.join("live").join("slot-0.json")),
                limit_hint: None,
                memory_flag_basis: MemoryFlagBasis::DockerStats,
                interval: Duration::from_millis(100),
            },
            log,
        )
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("forge-watch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn docker_sizes_parse() {
        assert_eq!(parse_size("8g"), Some(8_000_000_000));
        assert_eq!(parse_size("1GiB"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_size("512MiB"), Some(512 * 1024 * 1024));
        assert_eq!(parse_size("0B"), Some(0));
        assert_eq!(parse_size("lots"), None);
        let (used, limit) = parse_mem_usage("6GiB / 8GiB\n").unwrap();
        assert_eq!(used * 8, limit * 6);
    }

    #[test]
    fn the_name_and_labels_carry_the_feature_and_the_run() {
        let args = identity_args("my-feature", "20261023T010203Z-my-feature");
        assert_eq!(args[0], "--name");
        assert_eq!(args[1], "forgectl-ci-20261023T010203Z-my-feature");
        assert!(args.contains(&"forgectl.feature=my-feature".to_string()));
        assert!(args.contains(&"forgectl.run=20261023T010203Z-my-feature".to_string()));
        // A run id with a character docker refuses in a name still names.
        assert_eq!(container_name("a/b c"), "forgectl-ci-a-b-c");
    }

    #[test]
    fn two_job_names_for_one_run_id_differ_and_keep_the_readable_prefix() {
        let a = job_container_name("20261104T034531Z-x");
        let b = job_container_name("20261104T034531Z-x");
        assert_ne!(a, b, "one run id asked twice must not name one container");
        assert!(a.starts_with("forgectl-ci-20261104T034531Z-x-"), "{a}");
        assert!(
            a.chars()
                .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)),
            "{a}"
        );
    }

    #[test]
    fn a_poll_writes_gate_records_as_they_appear_and_notes_the_live_gate() {
        let dir = scratch("gates");
        let (config, log) = config(&dir);
        let docker = Scripted::new(&[
            ("ps", Some("forgectl-ci-run\n")),
            ("stats", Some("1GiB / 8GiB\n")),
            (
                "logs",
                Some("::forge-gate:: start 100 fmt\n::forge-gate:: end 103 3 ok fmt\n::forge-gate:: start 103 clippy\n"),
            ),
        ]);
        let mut state = State::new(Summary::default(), 0);
        poll(&config, &mut state, &docker);
        // Read again: the same log tail adds nothing.
        poll(&config, &mut state, &docker);

        let text = std::fs::read_to_string(log.path()).unwrap();
        let kinds: Vec<_> = text
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .map(|v| {
                format!(
                    "{} {}",
                    v["kind"].as_str().unwrap(),
                    v["gate"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(
            kinds,
            ["gate_start fmt", "gate_end fmt", "gate_start clippy"]
        );

        let note: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(config.note.as_ref().unwrap()).unwrap())
                .unwrap();
        assert_eq!(note["feature"], "feat");
        assert_eq!(note["gate"], "clippy");
        assert_eq!(note["container"], "forgectl-ci-run");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_peak_is_the_largest_sample_and_above_eighty_percent_is_flagged() {
        let dir = scratch("memory");
        let (config, _log) = config(&dir);
        let mut state = State::new(Summary::default(), 0);
        for sample in ["2GiB / 8GiB", "6.5GiB / 8GiB", "3GiB / 8GiB"] {
            let docker = Scripted::new(&[
                ("ps", Some("c1\n")),
                ("stats", Some(sample)),
                ("logs", Some("")),
            ]);
            poll(&config, &mut state, &docker);
        }
        let gib = 1024.0 * 1024.0 * 1024.0;
        let peak = state.summary.peak_memory_bytes.unwrap() as f64;
        assert!((peak / gib - 6.5).abs() < 0.01, "{peak}");
        assert!(
            state.summary.memory_high(),
            "6.5 of 8 GiB is above 80 percent"
        );
        let fields = state.summary.run_end_fields();
        assert_eq!(fields["memory_high"], true);

        let mut calm = state.summary.clone();
        calm.peak_memory_bytes = Some(5 * 1024 * 1024 * 1024);
        assert!(!calm.memory_high(), "5 of 8 GiB is not");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `forgectl-ci-memory-limit-binary-units-and-working-set-flag`: docker
    /// reads every unit of `--memory` as binary, so the hint does too. A
    /// `docker stats` figure keeps its printed units.
    #[test]
    fn the_memory_flag_is_parsed_in_binary_units_and_stats_keep_theirs() {
        let twelve_gib = 12 * 1024 * 1024 * 1024;
        for flag in ["12g", "12G", "12gb", "12GiB", "12gib", "12884901888"] {
            assert_eq!(parse_memory_flag(flag), Some(twelve_gib), "{flag}");
        }
        assert_eq!(parse_memory_flag("512m"), Some(512 * 1024 * 1024));
        assert_eq!(parse_memory_flag("100k"), Some(100 * 1024));
        assert_eq!(parse_memory_flag("12x"), None);
        let gib = 1024.0 * 1024.0 * 1024.0;
        let (used, limit) = parse_mem_usage("6.3GiB / 8GiB").unwrap();
        assert_eq!(used, (6.3 * gib) as u64);
        assert_eq!(limit, 8 * 1024 * 1024 * 1024);
        assert_eq!(parse_size("100kB"), Some(100_000));
    }

    /// With the working-set basis, a run whose `docker stats` peak is 90
    /// percent of the limit and whose working set is 30 percent is not
    /// flagged. With the default basis the same run is.
    #[test]
    fn the_working_set_basis_flags_on_the_working_set_peak() {
        let limit: u64 = 10 * 1024 * 1024 * 1024;
        let run = Summary {
            peak_memory_bytes: Some(limit / 10 * 9),
            peak_working_set_bytes: Some(limit / 10 * 3),
            memory_limit_bytes: Some(limit),
            ..Summary::default()
        };
        assert_eq!(run.memory_flag_basis, MemoryFlagBasis::DockerStats);
        assert!(run.memory_high(), "the default basis flags 90 percent");
        assert_eq!(run.run_end_fields()["memory_flag_basis"], "docker_stats");

        let working = Summary {
            memory_flag_basis: MemoryFlagBasis::WorkingSet,
            ..run.clone()
        };
        assert!(!working.memory_high(), "a 30 percent working set is not");
        let fields = working.run_end_fields();
        assert_eq!(fields["memory_high"], false);
        assert_eq!(fields["memory_flag_basis"], "working_set");

        let busy = Summary {
            peak_working_set_bytes: Some(limit / 10 * 9),
            ..working
        };
        assert!(busy.memory_high(), "a 90 percent working set is flagged");
        let unknown = Summary {
            peak_working_set_bytes: None,
            ..busy
        };
        assert!(!unknown.memory_high(), "no working set reading, no flag");
    }

    #[test]
    fn the_working_set_peak_is_anon_plus_shmem_and_oom_kill_is_kept() {
        assert_eq!(
            parse_working_set("anon 100\nfile 900\nshmem 50\n"),
            Some(150)
        );
        assert_eq!(parse_working_set("file 900\n"), None);
        assert_eq!(
            parse_oom_kill("low 0\nhigh 0\nmax 0\noom 0\noom_kill 2\n"),
            Some(2)
        );
        assert_eq!(parse_oom_kill("oom 0\n"), None);

        let dir = scratch("working-set");
        let (config, _log) = config(&dir);
        let mut state = State::new(Summary::default(), 0);
        for (working_set, oom) in [(1_000, 0), (3_000, 2), (2_000, 0)] {
            let exec = format!(
                "anon {working_set}\nshmem 0\nfile 900\noom 0\noom_kill {oom}\npid1_start 1\n"
            );
            let docker = Scripted::new(&[
                ("ps", Some("c1\n")),
                ("stats", Some("8GiB / 8GiB")),
                ("exec", Some(exec.as_str())),
                ("logs", Some("")),
            ]);
            poll(&config, &mut state, &docker);
        }
        assert_eq!(state.summary.peak_working_set_bytes, Some(3_000));
        assert_eq!(state.summary.oom_kill, Some(2));
        assert!(state.summary.memory_exhausted());
        let fields = state.summary.run_end_fields();
        assert_eq!(fields["peak_working_set_bytes"], 3_000);
        assert_eq!(fields["memory_events_oom_kill"], 2);
        assert_eq!(
            fields["peak_working_set_metric_basis"],
            "cgroup memory.stat anon + shmem"
        );
        // The alert threshold stays on the docker-stats peak.
        assert_eq!(fields["memory_high"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    const CPU_STAT: &str =
        "usage_usec 4000000\nuser_usec 3000000\nsystem_usec 1000000\npid1_start 777\n";

    #[test]
    fn cpu_usec_reads_from_cgroup_v2_and_v1_and_otherwise_is_unknown() {
        assert_eq!(parse_cpu_usec(CPU_STAT), Some(4_000_000));
        assert_eq!(
            parse_cpu_usec("9000000000\npid1_start 5\n"),
            Some(9_000_000)
        );
        assert_eq!(parse_cpu_usec("pid1_start 5\n"), None);
        assert_eq!(parse_cpu_usec(""), None);
        assert_eq!(parse_identity(CPU_STAT).as_deref(), Some("777"));
    }

    #[test]
    fn cpu_is_the_last_reading_added_across_containers() {
        let dir = scratch("cpu");
        let (config, _log) = config(&dir);
        let mut state = State::new(Summary::default(), 0);
        let read = |state: &mut State, stat: &str| {
            let docker = Scripted::new(&[
                ("ps", Some("c1\n")),
                ("stats", Some("1GiB / 8GiB")),
                ("exec", Some(stat)),
                ("logs", Some("")),
            ]);
            poll(&config, state, &docker);
        };
        read(&mut state, "usage_usec 1000000\npid1_start 1\n");
        read(&mut state, "usage_usec 3000000\npid1_start 1\n");
        assert_eq!(state.summary.cpu_time_usec, Some(3_000_000));
        // The next command's container: the counter starts over.
        read(&mut state, "usage_usec 500000\npid1_start 2\n");
        assert_eq!(state.summary.cpu_time_usec, Some(3_500_000));
        // A new container whose counter is already higher is still a new one.
        read(&mut state, "usage_usec 9000000\npid1_start 3\n");
        assert_eq!(state.summary.cpu_time_usec, Some(12_500_000));
        assert_eq!(state.summary.run_end_fields()["cpu_time_usec"], 12_500_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn defeat_unreadable_cpu_stat_is_null_never_zero() {
        let dir = scratch("cpu-null");
        let (config, _log) = config(&dir);
        let mut state = State::new(Summary::default(), 0);
        for exec in [None, Some("cat: no such file\npid1_start 4\n")] {
            let docker = Scripted::new(&[
                ("ps", Some("c1\n")),
                ("stats", Some("1GiB / 8GiB")),
                ("exec", exec),
                ("logs", Some("")),
            ]);
            poll(&config, &mut state, &docker);
        }
        assert_eq!(state.summary.cpu_time_usec, None);
        assert!(state.summary.run_end_fields()["cpu_time_usec"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_container_that_is_gone_is_looked_for_again() {
        let dir = scratch("gone");
        let (config, _log) = config(&dir);
        let mut state = State::new(Summary::default(), 0);
        let up = Scripted::new(&[
            ("ps", Some("c1\n")),
            ("stats", Some("1GiB / 8GiB")),
            ("logs", Some("")),
        ]);
        poll(&config, &mut state, &up);
        assert_eq!(state.summary.container.as_deref(), Some("c1"));
        let gone = Scripted::new(&[("ps", None), ("stats", None), ("logs", None)]);
        poll(&config, &mut state, &gone);
        assert_eq!(state.summary.container, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_thread_polls_and_returns_its_summary() {
        let dir = scratch("thread");
        let (config, _log) = config(&dir);
        let docker = Arc::new(Scripted::new(&[
            ("ps", Some("c1\n")),
            ("stats", Some("7GiB / 8GiB")),
            ("logs", Some("::forge-gate:: start 1 a\n")),
        ]));
        let watch = start(config, docker);
        std::thread::sleep(Duration::from_millis(350));
        let summary = watch.finish();
        assert!(summary.memory_high());
        assert_eq!(summary.gate_records_written, 1);
        assert_eq!(summary.seen.live(), Some("a"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
