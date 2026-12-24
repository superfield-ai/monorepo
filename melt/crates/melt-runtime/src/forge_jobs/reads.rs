//! The files a job's step read, recorded on the host and kept by incarnation. No type here names fastenv.
//!
//! Order for a caller: [`StepReads::begin`] before the job starts, [`StepReads::finish`] after its exit was
//! observed, [`StepReadRecords::save`], and later [`StepReadRecords::same_inputs`], which refuses a record that names
//! anything it did not see. [`StepReads::begin`] never gives a complete record. [`StepReads::begin_planned`] can, for a
//! step a person declared deterministic.

use std::io::Write;
use std::path::{Path, PathBuf};

use fastenv::forge_ci::{StepEnd, StepInputs, StepReadRecorder, StepReadSet};

use super::{complete_paths, refusal, ForgeJobRefusal, PlannedForgeJob};
use crate::native_job::{JobObservation, JobPhase, JobSpec};

/// A running record of one step.
pub struct StepReads {
    recorder: StepReadRecorder,
    had_network: bool,
}

/// The host folders of a planned job's mounts, as their registrations named them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountDirs {
    /// The folder of the job's source volume.
    pub source: PathBuf,
    /// The folder of the compile store. A store that holds anything leaves the record incomplete.
    pub store: PathBuf,
    /// The folder of the job's own build volume. It must be empty when the job starts.
    pub build: PathBuf,
    /// The folder of the job's output volume, when it has one. It must be empty too.
    pub output: Option<PathBuf>,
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

    /// Start a record that can be complete. `declared_deterministic` is a person's word that the step needs no clock,
    /// no random number and no other ambient input: no code can find that out. Call it before
    /// [`super::ForgeJobs::submit`].
    pub fn begin_planned(
        dirs: &MountDirs,
        step_id: &str,
        planned: &PlannedForgeJob,
        declared_deterministic: bool,
    ) -> Result<Self, ForgeJobRefusal> {
        let job = planned.job();
        // An output mount whose folder the caller does not name was not seen to be empty.
        let named = job.output_mount.is_some() == dirs.output.is_some();
        let inputs = StepInputs {
            outside: planned
                .outside_inputs()
                .filter(|_| named && job.source_mount.is_some()),
            empty_at_start: std::iter::once(dirs.build.clone())
                .chain(dirs.output.clone())
                .collect(),
            empty_throughout: vec![dirs.store.clone()],
            declared_deterministic,
        };
        let recorder = StepReadRecorder::begin_with(&dirs.source, step_id, inputs)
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

    /// Drop the record of one step. One that is not there is dropped already.
    pub fn forget(&self, incarnation: &str, step_id: &str) -> Result<(), ForgeJobRefusal> {
        let path = self.file(incarnation, step_id)?;
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(not_kept(format!("{}: {e}", path.display())))
            }
            _ => Ok(()),
        }
    }

    /// The files of one step, only when its record saw everything. A missing or unreadable record is a refusal.
    pub fn complete(
        &self,
        incarnation: &str,
        step_id: &str,
    ) -> Result<Vec<String>, ForgeJobRefusal> {
        complete_paths(self.load(incarnation, step_id)?)
    }

    /// Whether the step would see the same inputs in the checkout at `source` when it runs as `planned`. `Err` when the
    /// record is missing or saw less than everything. A `true` is advisory: it only says that the inputs are the same.
    pub fn same_inputs(
        &self,
        incarnation: &str,
        step_id: &str,
        source: &Path,
        planned: &PlannedForgeJob,
    ) -> Result<bool, ForgeJobRefusal> {
        let set = self.load(incarnation, step_id)?;
        let outside = planned.outside_inputs().ok_or_else(|| ForgeJobRefusal {
            code: "step-inputs-not-pinned",
            message: format!("the job of step {step_id} can see something no digest names"),
        })?;
        set.same_inputs(source, &outside)
            .map_err(|e| refusal("step-reads-incomplete", e))
    }

    fn load(&self, incarnation: &str, step_id: &str) -> Result<StepReadSet, ForgeJobRefusal> {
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
        Ok(set)
    }
}

fn not_kept(message: String) -> ForgeJobRefusal {
    ForgeJobRefusal {
        code: "step-reads-not-recorded",
        message,
    }
}
