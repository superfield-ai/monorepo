//! The files a job's step read, recorded on the host and kept by incarnation. No type here names fastenv.
//!
//! Order for a caller: [`StepReads::begin`] before the job starts, [`StepReads::finish`] after its exit was
//! observed, [`StepReadRecords::save`], and later [`StepReadRecords::complete`]. That last call refuses every record
//! made today, because each one names something it did not see.

use std::io::Write;
use std::path::{Path, PathBuf};

use fastenv::forge_ci::{StepEnd, StepReadRecorder, StepReadSet};

use super::{complete_paths, refusal, ForgeJobRefusal};
use crate::native_job::{JobObservation, JobPhase, JobSpec};

/// A running record of one step.
pub struct StepReads {
    recorder: StepReadRecorder,
    had_network: bool,
}

/// A finished record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepReadRecord {
    set: StepReadSet,
}

impl StepReadRecord {
    /// The files the step was seen to open, relative to the source mount. A listed directory ends in a slash.
    pub fn paths(&self) -> &[String] {
        &self.set.paths
    }

    pub fn is_complete(&self) -> bool {
        self.set.complete && self.set.gaps.is_empty()
    }
}

impl StepReads {
    /// Start to watch `source_dir`, the host directory of the job's source volume.
    pub fn begin(source_dir: &Path, step_id: &str, job: &JobSpec) -> Result<Self, ForgeJobRefusal> {
        let recorder = StepReadRecorder::begin(source_dir, step_id)
            .map_err(|e| refusal("step-reads-not-recorded", e))?;
        Ok(Self {
            recorder,
            had_network: !job.egress.is_empty(),
        })
    }

    /// End the record. `last` is the newest observation of the job. One that shows no exit marks the record.
    pub fn finish(self, last: &JobObservation) -> StepReadRecord {
        StepReadRecord {
            set: self.recorder.finish(StepEnd {
                exited: last.phase == JobPhase::Exited,
                had_network: self.had_network,
            }),
        }
    }
}

/// Records kept in one directory, one file for each incarnation and step.
pub struct StepReadRecords {
    dir: PathBuf,
}

impl StepReadRecords {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// A name that is not plain is refused, so a record never lands outside the directory. A dot is not plain, so
    /// two different pairs never share a file.
    fn file(&self, incarnation: &str, step_id: &str) -> Result<PathBuf, ForgeJobRefusal> {
        for name in [incarnation, step_id] {
            let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
            if name.is_empty() || name.len() > 100 || !name.chars().all(plain) {
                return Err(not_kept(format!("{name:?} cannot name a record")));
            }
        }
        Ok(self.dir.join(format!("{incarnation}.{step_id}.json")))
    }

    /// Keep `record` for `incarnation`. The file appears whole or not at all.
    pub fn save(&self, incarnation: &str, record: &StepReadRecord) -> Result<(), ForgeJobRefusal> {
        let path = self.file(incarnation, &record.set.step_id)?;
        let write = || -> std::io::Result<()> {
            std::fs::create_dir_all(&self.dir)?;
            let part = path.with_extension("part");
            let mut file = std::fs::File::create(&part)?;
            file.write_all(&serde_json::to_vec(&record.set)?)?;
            file.sync_all()?;
            std::fs::rename(&part, &path)
        };
        write().map_err(|e| not_kept(format!("{}: {e}", path.display())))
    }

    /// The files of one step, only when its record saw everything. A missing or unreadable record is a refusal.
    pub fn complete(
        &self,
        incarnation: &str,
        step_id: &str,
    ) -> Result<Vec<String>, ForgeJobRefusal> {
        let path = self.file(incarnation, step_id)?;
        let bytes =
            std::fs::read(&path).map_err(|e| not_kept(format!("{}: {e}", path.display())))?;
        let set: StepReadSet = serde_json::from_slice(&bytes)
            .map_err(|e| not_kept(format!("{}: {e}", path.display())))?;
        if set.step_id != step_id {
            return Err(not_kept(format!(
                "{} is the record of step {}",
                path.display(),
                set.step_id
            )));
        }
        complete_paths(set)
    }
}

fn not_kept(message: String) -> ForgeJobRefusal {
    ForgeJobRefusal {
        code: "step-reads-not-recorded",
        message,
    }
}
