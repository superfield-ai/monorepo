//! workctl's side of the per-feature loop measures
//! (`ci-loop-measures-queue-wait-cpu-and-token-cost`).
//!
//! The record format and the reader live in `forge_core::measures`, so
//! `forgectl show-feature` prints what workctl writes here. Every write is
//! best effort: a measure that cannot be stored is reported on stderr and
//! never stops the round that produced it.

use crate::round_outcome::RoundOutcome;
use forge_core::measures;
use forge_core::Database;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn warn(what: &str, result: Result<(), String>) {
    if let Err(why) = result {
        eprintln!("could not record {what}: {why}");
    }
}

/// Record one finished agent round: the cost and tokens the vendor reported,
/// and how long the round took.
pub fn record_round(
    db: &Database,
    db_path: &Path,
    feature: &str,
    exec_id: &str,
    cost_usd: f64,
    tokens: u64,
    duration: Duration,
) {
    warn(
        "the round's cost",
        measures::record_current_round(
            db,
            db_path,
            feature,
            exec_id,
            cost_usd,
            tokens,
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            now_secs(),
        ),
    );
}

/// Record that workctl claimed `feature` to drive it.
pub fn note_work_start(db_path: &Path, feature: &str) {
    warn(
        "the work start",
        measures::record_work_start(db_path, feature, now_secs()),
    );
}

/// The commit time of the oldest commit in `from..to`, in seconds.
pub fn earliest_commit_ts(dir: Option<&Path>, from: &str, to: &str) -> Option<u64> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir.unwrap_or(Path::new(".")))
        .args(["log", "--format=%ct", &format!("{from}..{to}")])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<u64>().ok())
        .min()
}

/// When a round added commits, record the time of the first one. A round that
/// added none records nothing, and a commit time git cannot read records the
/// time the round was judged, which is later than the commit and so never
/// understates the wait.
pub fn note_first_commit(
    db_path: &Path,
    feature: &str,
    dir: Option<&Path>,
    outcome: &RoundOutcome,
) {
    let RoundOutcome::NewCommit { from, to } = outcome else {
        return;
    };
    let ts = earliest_commit_ts(dir, from, to).unwrap_or_else(now_secs);
    warn(
        "the first commit",
        measures::record_first_commit(db_path, feature, ts),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str], date: &str) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .env("GIT_COMMITTER_DATE", date)
            .env("GIT_AUTHOR_DATE", date)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn the_first_commit_is_the_oldest_in_the_round_and_a_round_without_one_records_none() {
        let base = std::env::var_os("TMPDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!("workctl-measures-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"], "1000000000 +0000");
        git(
            &dir,
            &["commit", "-q", "--allow-empty", "-m", "base"],
            "1000000000 +0000",
        );
        let from = branch(&dir);
        git(
            &dir,
            &["commit", "-q", "--allow-empty", "-m", "one"],
            "1000000100 +0000",
        );
        git(
            &dir,
            &["commit", "-q", "--allow-empty", "-m", "two"],
            "1000000500 +0000",
        );
        let to = branch(&dir);
        assert_eq!(
            earliest_commit_ts(Some(&dir), &from, &to),
            Some(1_000_000_100)
        );

        let db = dir.join("repo.plan");
        measures::record_work_start(&db, "f", 1_000_000_040).unwrap();
        note_first_commit(
            &db,
            "f",
            Some(&dir),
            &RoundOutcome::NewCommit {
                from: from.clone(),
                to,
            },
        );
        note_first_commit(
            &db,
            "f",
            Some(&dir),
            &RoundOutcome::NoNewCommit {
                head: from,
                done: true,
            },
        );
        assert_eq!(
            measures::summary(&db, "f").claim_to_first_commit_secs(),
            Some(60)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn branch(dir: &Path) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
}
