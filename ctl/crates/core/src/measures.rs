//! What one feature cost the agent loop (`ci-loop-measures-queue-wait-cpu-and-token-cost`).
//!
//! The agentic development proposal orders its plan on numbers that were never
//! logged. workctl writes three facts here as it drives a feature, and
//! `forgectl show-feature` reads them back:
//!
//! - `work_start`: when workctl claimed the feature to drive it.
//! - `first_commit`: when the agent's first commit on the branch was made.
//! - `round`: one agent round, with the vendor's reported cost and tokens.
//!
//! Layout, beside the plan store like the reply sidecar:
//! `<store>.measures/<feature>.jsonl`, one JSON object per line, append only.
//!
//! A cost the vendor did not report is `null`, never `0`. The vendor adapters
//! hand workctl `0.0` and `0` when the vendor reported nothing, and no real
//! round costs nothing, so a round that reports both as zero is stored as
//! unknown. The summary counts those rounds apart from the ones it summed.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The directory that holds every feature's measures.
pub fn root(db_path: &Path) -> PathBuf {
    let mut name = db_path.as_os_str().to_os_string();
    name.push(".measures");
    PathBuf::from(name)
}

fn segment(text: &str) -> String {
    let safe: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    match safe.trim_start_matches('.') {
        "" => "_".to_string(),
        s => s.to_string(),
    }
}

fn file(db_path: &Path, feature: &str) -> PathBuf {
    root(db_path).join(format!("{}.jsonl", segment(feature)))
}

/// One line of a feature's measures file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Record {
    WorkStart {
        ts: u64,
    },
    FirstCommit {
        ts: u64,
    },
    Round {
        ts: u64,
        exec: String,
        step: String,
        visit: u32,
        /// `None` when the vendor reported no cost.
        cost_usd: Option<f64>,
        /// `None` when the vendor reported no tokens.
        tokens: Option<u64>,
        duration_ms: u64,
    },
}

fn append(db_path: &Path, feature: &str, record: &Record) -> Result<(), String> {
    let path = file(db_path, feature);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("could not create {}: {}", dir.display(), e))?;
    }
    let mut line = serde_json::to_string(record).map_err(|e| e.to_string())?;
    line.push('\n');
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("could not open {}: {}", path.display(), e))?;
    out.write_all(line.as_bytes())
        .map_err(|e| format!("could not write {}: {}", path.display(), e))
}

/// Every record of a feature, oldest first. A file that does not exist is an
/// empty list. A line that does not parse is skipped.
pub fn read(db_path: &Path, feature: &str) -> Vec<Record> {
    let Ok(text) = std::fs::read_to_string(file(db_path, feature)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Record that workctl began driving `feature` at `ts`. Only the earliest
/// start is kept, because a later claim is a retry of the same feature.
pub fn record_work_start(db_path: &Path, feature: &str, ts: u64) -> Result<(), String> {
    if read(db_path, feature)
        .iter()
        .any(|r| matches!(r, Record::WorkStart { .. }))
    {
        return Ok(());
    }
    append(db_path, feature, &Record::WorkStart { ts })
}

/// Record the time of the agent's first commit on the branch. Only the first
/// is kept.
pub fn record_first_commit(db_path: &Path, feature: &str, ts: u64) -> Result<(), String> {
    if read(db_path, feature)
        .iter()
        .any(|r| matches!(r, Record::FirstCommit { .. }))
    {
        return Ok(());
    }
    append(db_path, feature, &Record::FirstCommit { ts })
}

/// One agent round as the vendor adapter reported it.
#[derive(Debug, Clone, Copy)]
pub struct NewRound<'a> {
    pub ts: u64,
    pub exec: &'a str,
    pub step: &'a str,
    pub visit: u32,
    pub cost_usd: f64,
    pub tokens: u64,
    pub duration_ms: u64,
}

/// Record one agent round. `cost_usd` and `tokens` are what the vendor
/// adapter returned: both zero means the vendor reported nothing, and is
/// stored as unknown.
pub fn record_round(db_path: &Path, feature: &str, round: NewRound) -> Result<(), String> {
    // A reply recovered from the invocation record after a restart is the same
    // round as the one it came from, so a round is stored once per visit.
    let seen = read(db_path, feature).iter().any(|r| {
        matches!(r, Record::Round { exec, step, visit, .. }
            if exec == round.exec && step == round.step && *visit == round.visit)
    });
    if seen {
        return Ok(());
    }
    let unreported = round.cost_usd <= 0.0 && round.tokens == 0;
    append(
        db_path,
        feature,
        &Record::Round {
            ts: round.ts,
            exec: round.exec.to_string(),
            step: round.step.to_string(),
            visit: round.visit,
            cost_usd: (!unreported && round.cost_usd > 0.0).then_some(round.cost_usd),
            tokens: (!unreported && round.tokens > 0).then_some(round.tokens),
            duration_ms: round.duration_ms,
        },
    )
}

/// Record the round the step `exec` is on now, looked up the way the reply
/// store does, so a caller holding the database needs no step id.
#[allow(clippy::too_many_arguments)]
pub fn record_current_round(
    db: &crate::Database,
    db_path: &Path,
    feature: &str,
    exec: &str,
    cost_usd: f64,
    tokens: u64,
    duration_ms: u64,
    ts: u64,
) -> Result<(), String> {
    let (step, visit) = db
        .flow_executions
        .get(exec)
        .map(|e| {
            (
                e.state.current_step.clone(),
                e.state.executed.len() as u32 + 1,
            )
        })
        .unwrap_or_else(|| ("step".to_string(), 0));
    record_round(
        db_path,
        feature,
        NewRound {
            ts,
            exec,
            step: &step,
            visit,
            cost_usd,
            tokens,
            duration_ms,
        },
    )
}

/// A feature's measures, summed.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Summary {
    pub rounds: usize,
    /// Rounds whose cost the vendor did not report.
    pub unreported_rounds: usize,
    /// Sum over the rounds that reported a cost. `None` when none did.
    pub cost_usd: Option<f64>,
    /// Sum over the rounds that reported tokens. `None` when none did.
    pub tokens: Option<u64>,
    pub agent_ms: u64,
    pub work_start: Option<u64>,
    pub first_commit: Option<u64>,
}

impl Summary {
    /// Seconds from the claim to the first commit. `None` when either is
    /// unknown, or the commit predates the claim.
    pub fn claim_to_first_commit_secs(&self) -> Option<u64> {
        self.first_commit?.checked_sub(self.work_start?)
    }

    /// Whether anything was recorded.
    pub fn is_empty(&self) -> bool {
        self.rounds == 0 && self.work_start.is_none() && self.first_commit.is_none()
    }

    /// The lines `forgectl show-feature` prints. Empty when nothing was
    /// recorded.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.rounds > 0 {
            let cost = self
                .cost_usd
                .map(|c| format!("${:.2}", c))
                .unwrap_or_else(|| "unknown".to_string());
            let tokens = self
                .tokens
                .map(|t| t.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            let unreported = if self.unreported_rounds > 0 {
                format!(" ({} round(s) reported none)", self.unreported_rounds)
            } else {
                String::new()
            };
            out.push(format!(
                "  Agent cost: {} round(s), {}, {} tokens, {}s agent time{}",
                self.rounds,
                cost,
                tokens,
                self.agent_ms / 1000,
                unreported
            ));
        }
        if self.work_start.is_some() || self.first_commit.is_some() {
            out.push(format!(
                "  Claim to first commit: {}",
                self.claim_to_first_commit_secs()
                    .map(|s| format!("{}s", s))
                    .unwrap_or_else(|| "unknown".to_string())
            ));
        }
        out
    }
}

/// Sum a feature's records.
pub fn summarize(records: &[Record]) -> Summary {
    let mut s = Summary::default();
    for r in records {
        match r {
            Record::WorkStart { ts } => {
                s.work_start = Some(s.work_start.map_or(*ts, |t| t.min(*ts)));
            }
            Record::FirstCommit { ts } => {
                s.first_commit = Some(s.first_commit.map_or(*ts, |t| t.min(*ts)));
            }
            Record::Round {
                cost_usd,
                tokens,
                duration_ms,
                ..
            } => {
                s.rounds += 1;
                s.agent_ms += duration_ms;
                if cost_usd.is_none() && tokens.is_none() {
                    s.unreported_rounds += 1;
                }
                if let Some(c) = cost_usd {
                    s.cost_usd = Some(s.cost_usd.unwrap_or(0.0) + c);
                }
                if let Some(t) = tokens {
                    s.tokens = Some(s.tokens.unwrap_or(0) + t);
                }
            }
        }
    }
    s
}

/// A feature's summary, read from disk.
pub fn summary(db_path: &Path, feature: &str) -> Summary {
    summarize(&read(db_path, feature))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let base = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("forge-measures-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("repo.plan")
    }

    #[allow(clippy::too_many_arguments)]
    fn rr(
        db: &Path,
        f: &str,
        ts: u64,
        exec: &str,
        step: &str,
        visit: u32,
        cost: f64,
        tokens: u64,
        ms: u64,
    ) -> Result<(), String> {
        record_round(
            db,
            f,
            NewRound {
                ts,
                exec,
                step,
                visit,
                cost_usd: cost,
                tokens,
                duration_ms: ms,
            },
        )
    }

    #[test]
    fn rounds_sum_per_feature_and_a_missing_cost_is_not_zero() {
        let db = scratch("sum");
        rr(&db, "feat/a", 10, "e1", "build", 1, 0.5, 1000, 4000).unwrap();
        rr(&db, "feat/a", 20, "e1", "build", 2, 0.25, 500, 2000).unwrap();
        rr(&db, "feat/a", 30, "e1", "review", 1, 0.0, 0, 1000).unwrap();
        rr(&db, "feat/b", 40, "e2", "build", 1, 9.0, 9, 1).unwrap();
        let s = summary(&db, "feat/a");
        assert_eq!(s.rounds, 3);
        assert_eq!(s.unreported_rounds, 1);
        assert_eq!(s.tokens, Some(1500));
        assert!((s.cost_usd.unwrap() - 0.75).abs() < 1e-9);
        assert_eq!(s.agent_ms, 7000);
        let lines = s.lines().join("\n");
        assert!(lines.contains("3 round(s), $0.75, 1500 tokens, 7s agent time"));
        assert!(lines.contains("1 round(s) reported none"));
        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn a_recovered_round_is_not_counted_twice() {
        let db = scratch("dedupe");
        rr(&db, "f", 1, "e", "s", 1, 0.5, 10, 100).unwrap();
        rr(&db, "f", 2, "e", "s", 1, 0.5, 10, 0).unwrap();
        rr(&db, "f", 3, "e", "s", 2, 0.5, 10, 100).unwrap();
        assert_eq!(summary(&db, "f").rounds, 2);
        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn a_feature_whose_vendor_reported_nothing_is_unknown_not_free() {
        let db = scratch("unknown");
        rr(&db, "f", 1, "e", "s", 1, 0.0, 0, 10).unwrap();
        let s = summary(&db, "f");
        assert_eq!(s.cost_usd, None);
        assert_eq!(s.tokens, None);
        assert!(s.lines()[0].contains("unknown, unknown tokens"));
        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn claim_to_first_commit_keeps_the_earliest_of_each() {
        let db = scratch("commit");
        record_work_start(&db, "f", 100).unwrap();
        record_work_start(&db, "f", 500).unwrap();
        record_first_commit(&db, "f", 190).unwrap();
        record_first_commit(&db, "f", 900).unwrap();
        let s = summary(&db, "f");
        assert_eq!(s.claim_to_first_commit_secs(), Some(90));
        assert_eq!(s.lines(), ["  Claim to first commit: 90s"]);
        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn a_claim_with_no_commit_yet_says_unknown_and_nothing_recorded_says_nothing() {
        let db = scratch("none");
        assert!(summary(&db, "f").is_empty());
        assert!(summary(&db, "f").lines().is_empty());
        record_work_start(&db, "f", 100).unwrap();
        assert_eq!(
            summary(&db, "f").lines(),
            ["  Claim to first commit: unknown"]
        );
        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }
}
