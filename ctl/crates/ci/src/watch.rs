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
//!
//! Docker is reached through [`Docker`], so the tests drive the loop with a
//! scripted one.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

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

/// `(used, limit)` from a `docker stats` memory column, `6.3GiB / 8GiB`.
pub fn parse_mem_usage(text: &str) -> Option<(u64, u64)> {
    let (used, limit) = text.trim().split_once('/')?;
    Some((parse_size(used)?, parse_size(limit)?))
}

/// What the watcher saw over the run.
#[derive(Debug, Clone, Default)]
pub struct Summary {
    pub peak_memory_bytes: Option<u64>,
    pub memory_limit_bytes: Option<u64>,
    pub container: Option<String>,
    /// The gate markers already written, so the caller can write the rest of
    /// the finished output without repeating them.
    pub seen: Tracker,
    pub gate_records_written: usize,
}

impl Summary {
    /// Whether the peak passed [`MEMORY_FLAG_PERCENT`] of the limit.
    pub fn memory_high(&self) -> bool {
        match (self.peak_memory_bytes, self.memory_limit_bytes) {
            (Some(peak), Some(limit)) if limit > 0 => {
                peak.saturating_mul(100) > limit.saturating_mul(MEMORY_FLAG_PERCENT)
            }
            _ => false,
        }
    }

    /// The fields the run's `run_end` record carries.
    pub fn run_end_fields(&self) -> serde_json::Value {
        serde_json::json!({
            "peak_memory_bytes": self.peak_memory_bytes,
            "memory_limit_bytes": self.memory_limit_bytes,
            "memory_high": self.memory_high(),
            "memory_flag_percent": MEMORY_FLAG_PERCENT,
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
    pub interval: Duration,
}

struct State {
    summary: Summary,
    since: u64,
    gate_since: Option<u64>,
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
        let mut state = State {
            summary: Summary {
                memory_limit_bytes: config.limit_hint,
                ..Summary::default()
            },
            since: now_secs().saturating_sub(2),
            gate_since: None,
        };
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
        let mut state = State {
            summary: Summary::default(),
            since: 0,
            gate_since: None,
        };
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
        let mut state = State {
            summary: Summary::default(),
            since: 0,
            gate_since: None,
        };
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

    #[test]
    fn a_container_that_is_gone_is_looked_for_again() {
        let dir = scratch("gone");
        let (config, _log) = config(&dir);
        let mut state = State {
            summary: Summary::default(),
            since: 0,
            gate_since: None,
        };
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
