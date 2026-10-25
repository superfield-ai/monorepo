//! What one CI run measured about itself
//! (`ci-loop-measures-queue-wait-cpu-and-token-cost`).
//!
//! Two facts the run log lacked:
//!
//! - **Queue wait.** `run_start` carried only the moment the run began, so the
//!   time a submitted run spent waiting for a slot was unknown. A submission
//!   now leaves an enqueue stamp ([`stamp_enqueue`]) before it asks for a slot.
//!   A submission refused with `capacity busy (waiting)` is submitted again
//!   later, and the stamp keeps the first attempt's time. `run_start` carries
//!   it as `enqueued_at`. Queue wait is `run_start.ts - enqueued_at`. A run
//!   with no `enqueued_at`, such as every run logged before this feature, has
//!   an unknown wait and never a zero one.
//! - **CPU time.** `run_end` carries `cpu_time_usec`, the container's
//!   cumulative `cpu.stat` `usage_usec` as the watcher last read it. `null`
//!   means it could not be read. It is never `0`.

use std::path::{Path, PathBuf};

/// A stamp older than this is a submission that never became a run, so the
/// next submission starts a new wait.
pub const STAMP_MAX_AGE_SECS: u64 = 3600;

fn stamp_path(node_root: &Path, feature: &str) -> PathBuf {
    let safe: String = feature
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    node_root.join("enqueue").join(format!("{safe}.stamp"))
}

/// The time this feature at this sha was first submitted, writing `now` when
/// there is no usable stamp. `None` when the stamp cannot be stored: the wait
/// is then unknown rather than invented.
pub fn stamp_enqueue(node_root: &Path, feature: &str, sha: &str, now: u64) -> Option<u64> {
    let path = stamp_path(node_root, feature);
    if let Ok(text) = std::fs::read_to_string(&path) {
        let mut parts = text.split_whitespace();
        if let (Some(stamped_sha), Some(at)) = (parts.next(), parts.next()) {
            if let Ok(at) = at.parse::<u64>() {
                if stamped_sha == sha && at <= now && now - at <= STAMP_MAX_AGE_SECS {
                    return Some(at);
                }
            }
        }
    }
    std::fs::create_dir_all(path.parent()?).ok()?;
    std::fs::write(&path, format!("{sha} {now}\n")).ok()?;
    Some(now)
}

/// Drop the stamp once the run has started.
pub fn clear_enqueue(node_root: &Path, feature: &str) {
    let _ = std::fs::remove_file(stamp_path(node_root, feature));
}

/// The numbers one run's log gives.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunMeasures {
    pub enqueued_at: Option<u64>,
    pub started_at: Option<u64>,
    /// `started_at - enqueued_at`. `None` when either is missing.
    pub queue_wait_secs: Option<u64>,
    pub cpu_time_usec: Option<u64>,
    pub duration_secs: Option<u64>,
}

impl RunMeasures {
    /// Average cores busy: cpu seconds over wall seconds.
    pub fn cpu_cores(&self) -> Option<f64> {
        let cpu = self.cpu_time_usec? as f64 / 1e6;
        let wall = self.duration_secs.filter(|d| *d > 0)? as f64;
        Some(cpu / wall)
    }

    /// The lines `forgectl show-feature` prints.
    pub fn lines(&self) -> Vec<String> {
        let wait = match self.queue_wait_secs {
            Some(s) => format!("{s}s"),
            None => "unknown (no enqueue record)".to_string(),
        };
        let cpu = match (self.cpu_time_usec, self.cpu_cores()) {
            (Some(us), Some(cores)) => format!(
                "{:.0} cpu-s over {}s wall, {:.2} cores busy on average",
                us as f64 / 1e6,
                self.duration_secs.unwrap_or(0),
                cores
            ),
            (Some(us), None) => format!("{:.0} cpu-s", us as f64 / 1e6),
            (None, _) => "unknown (cpu.stat unreadable or not recorded)".to_string(),
        };
        vec![
            format!("  CI queue wait: {wait}"),
            format!("  CI cpu: {cpu}"),
        ]
    }
}

/// Read the measures out of a run's log lines. `None` when the log holds no
/// `run_start`. Lines of other kinds are skipped without being parsed.
pub fn from_lines<'a>(lines: impl Iterator<Item = &'a str>) -> Option<RunMeasures> {
    let mut m = RunMeasures::default();
    let mut seen_start = false;
    let mut cost_cpu: Option<u64> = None;
    for line in lines {
        let kind = [
            ("\"kind\":\"run_start\"", 0),
            ("\"kind\":\"run_end\"", 1),
            ("\"kind\":\"ci_cost\"", 2),
        ]
        .iter()
        .find(|(needle, _)| line.contains(needle))
        .map(|(_, k)| *k);
        let Some(kind) = kind else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        // A stdout line can quote a record; only a record of that kind counts.
        let want = ["run_start", "run_end", "ci_cost"][kind];
        if v["kind"] != want {
            continue;
        }
        match kind {
            0 => {
                seen_start = true;
                m.started_at = v["ts"].as_u64();
                m.enqueued_at = v["enqueued_at"].as_u64();
            }
            1 => {
                m.duration_secs = v["duration_secs"].as_u64();
                m.cpu_time_usec = v["cpu_time_usec"].as_u64();
            }
            _ => cost_cpu = v["cost"]["cpu_time_usec"].as_u64(),
        }
    }
    if !seen_start {
        return None;
    }
    if m.cpu_time_usec.is_none() {
        m.cpu_time_usec = cost_cpu;
    }
    m.queue_wait_secs = match (m.enqueued_at, m.started_at) {
        (Some(e), Some(s)) if e <= s => Some(s - e),
        _ => None,
    };
    Some(m)
}

/// The measures of the run named `run_id` under `log_root`.
pub fn read(log_root: &Path, run_id: &str) -> Option<RunMeasures> {
    let (y, mo, d) = crate::log::run_day(run_id).ok()?;
    let path = log_root
        .join(format!("{y:04}"))
        .join(format!("{mo:02}"))
        .join(format!("{d:02}"))
        .join(format!("{run_id}.jsonl"));
    let text = std::fs::read_to_string(path).ok()?;
    from_lines(text.lines())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("forge-run-measures-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_second_submission_keeps_the_first_time_and_a_new_sha_starts_over() {
        let dir = scratch("stamp");
        assert_eq!(stamp_enqueue(&dir, "f", "aaa", 100), Some(100));
        assert_eq!(stamp_enqueue(&dir, "f", "aaa", 160), Some(100));
        assert_eq!(stamp_enqueue(&dir, "f", "bbb", 170), Some(170));
        assert_eq!(
            stamp_enqueue(&dir, "f", "bbb", 170 + STAMP_MAX_AGE_SECS + 1),
            Some(170 + STAMP_MAX_AGE_SECS + 1),
            "an old stamp is a submission that never ran"
        );
        clear_enqueue(&dir, "f");
        assert_eq!(stamp_enqueue(&dir, "f", "bbb", 9000), Some(9000));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn queue_wait_is_run_start_minus_enqueue() {
        let log = [
            r#"{"kind":"run_start","ts":1030,"enqueued_at":1000}"#,
            r#"{"kind":"stdout","line":"{\"kind\":\"run_start\",\"ts\":5}"}"#,
            r#"{"kind":"run_end","ts":1130,"duration_secs":100,"cpu_time_usec":250000000}"#,
        ];
        let m = from_lines(log.iter().copied()).unwrap();
        assert_eq!(m.queue_wait_secs, Some(30));
        assert_eq!(m.cpu_time_usec, Some(250_000_000));
        assert_eq!(m.cpu_cores(), Some(2.5));
        assert_eq!(
            m.lines(),
            [
                "  CI queue wait: 30s",
                "  CI cpu: 250 cpu-s over 100s wall, 2.50 cores busy on average"
            ]
        );
    }

    #[test]
    fn a_run_with_no_enqueue_record_has_an_unknown_wait() {
        let log = [
            r#"{"kind":"run_start","ts":1030}"#,
            r#"{"kind":"run_end","ts":1130,"duration_secs":100,"cpu_time_usec":null}"#,
        ];
        let m = from_lines(log.iter().copied()).unwrap();
        assert_eq!(m.queue_wait_secs, None);
        assert_eq!(m.cpu_time_usec, None);
        let text = m.lines().join("\n");
        assert!(text.contains("queue wait: unknown"), "{text}");
        assert!(text.contains("cpu: unknown"), "{text}");
    }

    #[test]
    fn a_log_with_no_run_start_has_no_measures() {
        assert_eq!(from_lines([r#"{"kind":"run_end"}"#].iter().copied()), None);
    }
}
