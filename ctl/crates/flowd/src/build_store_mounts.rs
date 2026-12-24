//! The organization's store of compiled crates in every step of the prototype step runtime.
//!
//! Plan: forge prototype plan §4.7 items 1, 2 and 4; forge build checklist, "Next, in order", item 3.
//! Intent: a job borrows what trunk compiled and writes only a store of its own. Ticket code never writes the
//!         shared store ("a build script in a ticket could forge an entry for any key").
//! Approach: `step_runtime.build_store` names a root. `<root>/<owner>/store` is the owner's trunk-only store, made
//!           and filled by a host program outside every job (Platform, through `forge-rustc-cache`). `<owner>` is
//!           the folder that holds the project's registered repository. flowd binds that store read-only into each
//!           step, binds a store of the attempt's own read-write, binds the wrapper read-only, and puts the
//!           wrapper's settings in front of the step's command. The bind is the protection: the kernel refuses a
//!           write to a read-only mount, whatever the job's environment says.
//!           The attempt's own store is `<root>/<owner>/flowd-jobs/<execution>/store`, with `job.json` beside it,
//!           which says what ran and when the last step ended. The host program reads its counts and removes it.
//!           One attempt may fill a store that the host program opened for a build of trunk: the program writes
//!           `<root>/<owner>/warm/<commit>.json`, and the first attempt of that commit and that workflow version
//!           takes it. Every attempt of one commit and one workflow version runs the same commands on the same
//!           tree, so it does not matter who asked for it.
//! Status: prototype only, for `step_runtime: {kind: fastenv_exec}`. Compile only, untested. Off by default.
//!         Not covered: nothing here bounds the shared store, the host program does. The attempt's own store is
//!         bounded by the wrapper's budget, which the job could raise. The step's disk has no hard bound on this
//!         runtime at all (`fastenv exec`).

use std::io::Write;
use std::path::{Path, PathBuf};

use forge_flowd_protocol::{AttemptRecord, RegisteredProject};
use serde::{Deserialize, Serialize};

/// Where the shared store appears in a job. Platform's `STORE_PATH`.
pub const STORE_PATH: &str = "/cache/rustc-store";
/// Where the attempt's own store appears in a job.
pub const JOB_STORE_PATH: &str = "/cache/rustc-job";
/// Where the wrapper appears in a job.
pub const WRAPPER_PATH: &str = "/usr/local/bin/forge-rustc-cache";
/// The file of the trunk-only store that makes it one (`forge_rustc_cache::warm::TRUNK_FILE`).
const TRUNK_FILE: &str = "trunk-only.json";

/// `step_runtime.build_store` in flowd's config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildStoreMounts {
    /// The folder that holds one folder per owner.
    pub root: PathBuf,
    /// `forge-rustc-cache`, built for the bases the steps run in.
    pub wrapper: PathBuf,
    /// The size limit of an attempt's own store, in bytes.
    #[serde(default = "default_job_budget")]
    pub job_budget_bytes: u64,
}

fn default_job_budget() -> u64 {
    1 << 30
}

/// What the host program wrote for a build of trunk that waits for its job.
#[derive(Debug, Deserialize)]
struct WarmSlot {
    workflow_version: String,
    /// A folder under `<root>/<owner>/`, made by the host program.
    job_store: String,
}

/// What flowd writes beside an attempt's own store, outside the job.
#[derive(Debug, Serialize, Deserialize)]
struct JobFile {
    execution_id: String,
    project_id: String,
    commit: String,
    workflow_version: String,
    /// The warm slot this attempt took, by its commit. `None` for every other attempt.
    warm: Option<String>,
    step_running: bool,
    last_step_ended_at: Option<u64>,
    steps_run: u64,
}

/// One step's part of the store: the mounts, and what goes in front of its command.
pub struct StepStore {
    pub mounts: Vec<String>,
    pub exports: String,
    job_file: PathBuf,
}

fn plain(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn write_job(path: &Path, job: &JobFile) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(job).unwrap_or_default())
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

impl BuildStoreMounts {
    /// The owner's folder: the one named like the folder that holds the project's registered repository.
    fn owner_dir(&self, project: &RegisteredProject) -> Option<PathBuf> {
        let owner = Path::new(&project.repository)
            .parent()?
            .file_name()?
            .to_str()?;
        plain(owner).then(|| self.root.join(owner))
    }

    /// The mounts and settings of one step, or `None` when the owner has no store: then the step runs as before.
    pub fn for_step(
        &self,
        project: &RegisteredProject,
        record: &AttemptRecord,
    ) -> Result<Option<StepStore>, String> {
        let Some(owner) = self.owner_dir(project) else {
            return Ok(None);
        };
        let shared = owner.join("store");
        if !shared.join(TRUNK_FILE).is_file() {
            return Ok(None);
        }
        let execution = record.execution_id.to_string();
        let commit = record.manifest.source_oid.clone();
        let version = record.manifest.workflow_version.clone();
        let job_dir = owner.join("flowd-jobs").join(&execution);
        let job_file = job_dir.join("job.json");
        let mut job = match std::fs::read(&job_file) {
            Ok(bytes) => serde_json::from_slice::<JobFile>(&bytes)
                .map_err(|e| format!("{} is not readable: {e}", job_file.display()))?,
            Err(_) => {
                std::fs::create_dir_all(&job_dir)
                    .map_err(|e| format!("cannot make {}: {e}", job_dir.display()))?;
                JobFile {
                    execution_id: execution.clone(),
                    project_id: record.project_id.clone(),
                    warm: self.take_warm_slot(&owner, &commit, &version, &execution),
                    commit: commit.clone(),
                    workflow_version: version,
                    step_running: false,
                    last_step_ended_at: None,
                    steps_run: 0,
                }
            }
        };
        let own = match &job.warm {
            Some(folder) => owner.join(folder),
            None => job_dir.join("store"),
        };
        std::fs::create_dir_all(&own).map_err(|e| format!("cannot make {}: {e}", own.display()))?;
        job.step_running = true;
        write_job(&job_file, &job)?;
        let bind = |from: &Path, to: &str, mode: &str| {
            ["-v".to_string(), format!("{}:{to}:{mode}", from.display())]
        };
        let mut mounts = Vec::new();
        mounts.extend(bind(&shared, STORE_PATH, "ro"));
        mounts.extend(bind(&own, JOB_STORE_PATH, "rw"));
        mounts.extend(bind(&self.wrapper, WRAPPER_PATH, "ro"));
        // The wrapper restores by copy: the two stores and the build folder are three mounts, so no link crosses.
        let exports = format!(
            "export RUSTC_WRAPPER={WRAPPER_PATH} FORGE_RUSTC_CACHE_DIR={JOB_STORE_PATH} \
             FORGE_RUSTC_CACHE_READ_ONLY_DIR={STORE_PATH} FORGE_RUSTC_CACHE_COMMIT={commit} \
             FORGE_RUSTC_CACHE_BUDGET={} CARGO_INCREMENTAL=0 CARGO_TERM_COLOR=never; ",
            self.job_budget_bytes
        );
        Ok(Some(StepStore {
            mounts,
            exports,
            job_file,
        }))
    }

    /// Take the warm slot of `commit`, once: the first attempt of that commit and that workflow version has it.
    fn take_warm_slot(
        &self,
        owner: &Path,
        commit: &str,
        version: &str,
        execution: &str,
    ) -> Option<String> {
        if !plain(commit) {
            return None;
        }
        let warm = owner.join("warm");
        let slot: WarmSlot =
            serde_json::from_slice(&std::fs::read(warm.join(format!("{commit}.json"))).ok()?)
                .ok()?;
        let folder = Path::new(&slot.job_store);
        let inside = folder
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
        if slot.workflow_version != version || !inside || !owner.join(folder).is_dir() {
            return None;
        }
        // Made with O_EXCL, so two attempts never write one store.
        let mut claim = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(warm.join(format!("{commit}.claimed")))
            .ok()?;
        let _ = claim.write_all(execution.as_bytes());
        Some(slot.job_store)
    }
}

impl StepStore {
    /// Say that the step ended. The host program takes an attempt's store only after that.
    pub fn step_ended(&self) {
        let Ok(bytes) = std::fs::read(&self.job_file) else {
            return;
        };
        let Ok(mut job) = serde_json::from_slice::<JobFile>(&bytes) else {
            return;
        };
        job.step_running = false;
        job.last_step_ended_at = Some(now());
        job.steps_run = job.steps_run.saturating_add(1);
        if let Err(why) = write_job(&self.job_file, &job) {
            eprintln!("flowd: warning: {why}");
        }
    }
}
