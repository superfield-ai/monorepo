//! The runner: every (arm, task, run) once, appended to a JSONL results file.
//!
//! The results file is append-only: one line per finished run, written and
//! synced before the next run starts. A restart reads the file, skips every
//! key already present and runs only the rest. A kill in the middle of a write
//! can leave one torn last line (no trailing newline): it is dropped on the
//! next start, because a run is finished only once its whole line landed.

use crate::executor::{ArmExecutor, ExecError};
use crate::manifest::Manifest;
use crate::record::{Outcome, RawRecord, RunObservation};
use std::collections::BTreeSet;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

#[derive(Debug, Default, Clone)]
pub struct RunOptions {
    /// Stop after this many executed runs, as a kill would. Used by tests and
    /// by `workctl eval run --stop-after`.
    pub stop_after: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    /// Runs executed by this call.
    pub executed: usize,
    /// Runs skipped because the results file already had them.
    pub skipped: usize,
    /// True when `stop_after` ended the call early.
    pub interrupted: bool,
}

#[derive(Debug)]
pub enum RunnerError {
    Manifest(Vec<String>),
    Io(String),
    /// A results line that is not a record, or a record outside the manifest.
    BadResults(String),
    /// The executor could not run. Nothing was recorded for that run.
    Executor(ExecError),
}

impl fmt::Display for RunnerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunnerError::Manifest(lines) => write!(f, "manifest refused:\n{}", lines.join("\n")),
            RunnerError::Io(m) => write!(f, "io error: {m}"),
            RunnerError::BadResults(m) => write!(f, "results file is not usable: {m}"),
            RunnerError::Executor(e) => write!(f, "{e}"),
        }
    }
}

/// Read a results file into records. A missing file is no records. A torn
/// last line is truncated away on disk when `repair` is set.
pub fn read_results(path: &Path, repair: bool) -> Result<Vec<RawRecord>, RunnerError> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(RunnerError::Io(format!("{}: {e}", path.display()))),
    };
    let keep = match bytes.last() {
        None | Some(b'\n') => bytes.len(),
        Some(_) => bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1),
    };
    if keep != bytes.len() && repair {
        let f = OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|e| RunnerError::Io(format!("{}: {e}", path.display())))?;
        f.set_len(keep as u64)
            .map_err(|e| RunnerError::Io(format!("{}: {e}", path.display())))?;
    }
    let text = std::str::from_utf8(&bytes[..keep])
        .map_err(|e| RunnerError::BadResults(format!("not utf-8: {e}")))?;
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let rec: RawRecord = serde_json::from_str(line)
            .map_err(|e| RunnerError::BadResults(format!("line {}: {e}", i + 1)))?;
        out.push(rec);
    }
    Ok(out)
}

/// Run every unfinished (arm, task, run) of a valid manifest.
pub fn run_all(
    manifest: &Manifest,
    executor: &dyn ArmExecutor,
    results: &Path,
    options: &RunOptions,
) -> Result<RunSummary, RunnerError> {
    let issues = manifest.validate();
    if !issues.is_empty() {
        return Err(RunnerError::Manifest(
            issues.iter().map(|i| i.to_string()).collect(),
        ));
    }
    let plan = manifest.plan();
    let planned: BTreeSet<_> = plan.iter().cloned().collect();
    let mut done = BTreeSet::new();
    for rec in read_results(results, true)? {
        let key = rec.key();
        if !planned.contains(&key) {
            return Err(RunnerError::BadResults(format!(
                "record for arm {:?} task {:?} run {} is not in the manifest",
                key.0, key.1, key.2
            )));
        }
        if !done.insert(key.clone()) {
            return Err(RunnerError::BadResults(format!(
                "arm {:?} task {:?} run {} appears twice",
                key.0, key.1, key.2
            )));
        }
    }
    if let Some(parent) = results.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| RunnerError::Io(format!("{}: {e}", parent.display())))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(results)
        .map_err(|e| RunnerError::Io(format!("{}: {e}", results.display())))?;

    let mut summary = RunSummary {
        executed: 0,
        skipped: 0,
        interrupted: false,
    };
    for (arm_id, task_id, run) in plan {
        if done.contains(&(arm_id.clone(), task_id.clone(), run)) {
            summary.skipped += 1;
            continue;
        }
        if options.stop_after == Some(summary.executed) {
            summary.interrupted = true;
            break;
        }
        let arm = manifest
            .arms
            .iter()
            .find(|a| a.id == arm_id)
            .expect("planned arm");
        let task = manifest
            .tasks
            .iter()
            .find(|t| t.id == task_id)
            .expect("planned task");
        let observation = match executor.execute(arm, task, run) {
            Ok(o) => o,
            Err(ExecError::RunFailed(msg)) => {
                let mut o = RunObservation::unmeasured(Outcome::Failed);
                o.note = Some(msg);
                o
            }
            Err(e @ ExecError::Unavailable(_)) => return Err(RunnerError::Executor(e)),
        };
        let mut line = RawRecord::new(&arm_id, &task_id, run, observation).to_line();
        line.push('\n');
        file.write_all(line.as_bytes())
            .and_then(|_| file.sync_data())
            .map_err(|e| RunnerError::Io(format!("{}: {e}", results.display())))?;
        summary.executed += 1;
    }
    Ok(summary)
}
