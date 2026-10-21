//! The capture: what a real harness run recorded for one `(arm, task, run)`.
//!
//! This crate runs no harness, spawns no process and opens no socket
//! (`tests/boundary.rs` holds it to that), so a real-workload arm cannot be
//! the thing that drives a model. The division is: the operator-run step
//! drives the real harness over the real repository, and writes one capture
//! per finished run; the arm here reads that capture back, checks it is the
//! run it was asked for, and hands the observation to the runner. That keeps
//! the expensive half resumable — a capture already on disk is never re-run —
//! and keeps the scoring half pure, so the same captures replay to the same
//! report on any host, with no budget spent.
//!
//! One file per run, at `<root>/<arm>/<task>/<run>.json`. Beside the
//! observation a capture carries the provenance a reader needs to know what
//! actually answered: the harness and its version, the model, and the
//! repository and commit the run worked in. [`CaptureSet::read`] refuses a
//! capture that names another run, another model than the arm is registered
//! to, or another commit than the task's snapshot, rather than reporting over
//! it.

use crate::executor::ExecError;
use crate::manifest::{Arm, Task};
use crate::record::RunObservation;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The only capture schema this build reads.
pub const CAPTURE_SCHEMA_VERSION: u32 = 1;

/// One finished real run, as the operator-run harness step recorded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capture {
    pub schema_version: u32,
    pub arm: String,
    pub task: String,
    pub run: u32,
    /// The harness that produced the run, and the version of it.
    pub harness: String,
    pub harness_version: String,
    /// The model that answered. Must be the model the arm is registered to.
    pub model: String,
    /// The repository the run worked in. Never the working repository: the
    /// external arm refuses a capture that overlaps it.
    pub repository: String,
    /// The commit the run worked at. Must be the task's snapshot.
    pub snapshot: String,
    /// Whatever else the operator-run step recorded about the run: the
    /// question it put, the answer the arm gave back, what an independent
    /// check expected. This crate stores and returns it and interprets none
    /// of it — a profile scores its own run with it, and a committed capture
    /// is then enough to re-derive that score with no model and no network.
    #[serde(default)]
    pub detail: BTreeMap<String, String>,
    #[serde(flatten)]
    pub observation: RunObservation,
}

impl Capture {
    /// A capture of `observation`, with nothing checked yet.
    pub fn new(
        arm: &str,
        task: &str,
        run: u32,
        harness: (&str, &str),
        model: &str,
        repository: (&str, &str),
        observation: RunObservation,
    ) -> Capture {
        Capture {
            schema_version: CAPTURE_SCHEMA_VERSION,
            arm: arm.into(),
            task: task.into(),
            run,
            harness: harness.0.into(),
            harness_version: harness.1.into(),
            model: model.into(),
            repository: repository.0.into(),
            snapshot: repository.1.into(),
            detail: BTreeMap::new(),
            observation,
        }
    }

    /// Record one uninterpreted detail of the run.
    pub fn with_detail(mut self, key: &str, value: impl Into<String>) -> Capture {
        self.detail.insert(key.into(), value.into());
        self
    }

    /// The one JSON text for this capture, with a trailing newline so a
    /// committed capture is a well-formed text file.
    pub fn to_text(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).expect("a capture always serializes");
        text.push('\n');
        text
    }
}

/// A directory of captures. Reading is all it does.
#[derive(Debug, Clone)]
pub struct CaptureSet {
    root: PathBuf,
}

impl CaptureSet {
    /// Open a capture directory. A root that is not a readable directory is
    /// refused here rather than becoming a missing capture per run.
    pub fn open(root: &Path) -> Result<CaptureSet, String> {
        let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
        if !root.is_dir() {
            return Err("not a directory".into());
        }
        Ok(CaptureSet { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where the capture of one run lives.
    pub fn path_for(&self, arm: &str, task: &str, run: u32) -> PathBuf {
        self.root.join(arm).join(task).join(format!("{run}.json"))
    }

    /// Read one capture and check it belongs to this arm, task and run.
    ///
    /// Every refusal is [`ExecError::Unavailable`]: a capture that is absent,
    /// unreadable or about another run means this run has not been recorded,
    /// which is not the same as a run that happened and failed. The runner
    /// stops and records nothing, so an unfinished real run can never read as
    /// a finished one.
    pub fn read(&self, arm: &Arm, task: &Task, run: u32) -> Result<Capture, ExecError> {
        let path = self.path_for(&arm.id, &task.id, run);
        let no = |reason: String| ExecError::Unavailable(format!("{}: {reason}", path.display()));
        let text = std::fs::read_to_string(&path).map_err(|e| {
            no(match e.kind() {
                std::io::ErrorKind::NotFound => format!(
                    "no capture for arm {:?} task {:?} run {run}: the real run has not recorded it",
                    arm.id, task.id
                ),
                _ => format!("cannot be read: {e}"),
            })
        })?;
        let capture: Capture =
            serde_json::from_str(&text).map_err(|e| no(format!("is not a capture: {e}")))?;
        if capture.schema_version != CAPTURE_SCHEMA_VERSION {
            return Err(no(format!(
                "unsupported schema_version {}: this build reads {CAPTURE_SCHEMA_VERSION}",
                capture.schema_version
            )));
        }
        if (capture.arm.as_str(), capture.task.as_str(), capture.run)
            != (arm.id.as_str(), task.id.as_str(), run)
        {
            return Err(no(format!(
                "records arm {:?} task {:?} run {}, not arm {:?} task {:?} run {run}",
                capture.arm, capture.task, capture.run, arm.id, task.id
            )));
        }
        if capture.model != arm.model {
            return Err(no(format!(
                "ran model {:?} but arm {:?} is registered to {:?}",
                capture.model, arm.id, arm.model
            )));
        }
        if capture.snapshot != task.snapshot {
            return Err(no(format!(
                "ran at {} but task {:?} is at snapshot {}",
                capture.snapshot, task.id, task.snapshot
            )));
        }
        Ok(capture)
    }
}
