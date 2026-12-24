//! Command steps of a flow as forge jobs. Hero Pass code (`docs/prototypes/forge-hero-pass/README.md`): compile only,
//! untested.
//!
//! [`ForgeCommandJobs`] is a [`CommandJobs`] over [`ForgeJobs`]. A host installs it with
//! `FlowHandler::with_command_jobs(jobs.source())`. No host does: no program in this repository hosts `melt-flow`. So a
//! `run` step is still refused everywhere.
//!
//! What it keeps:
//! - One execution, step and attempt is one job name. A repeat finds the job the provider holds and starts nothing,
//!   also after this process died and the job ended.
//! - Every run is advisory ([`ForgeStanding::Advisory`]). Nothing here makes a required check green.
//! - A shell, an image or a time limit the operator did not allow is refused by name, before any volume is made.
//! - The job holds no credential and no network. The step's log is its one output.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use melt_flow::run_port::{
    CommandJobError, CommandJobState, CommandJobs, CommandJobsSource, CommandRequest,
};
use melt_runtime::forge_jobs::{
    ForgeJobRefusal, ForgeJobRequest, ForgeJobRole, ForgeJobVolumes, ForgeJobs, ForgeStanding,
    MountDirs, PlannedForgeJob, StepReadRecords, StepReads,
};
use melt_runtime::native_job::{
    ImageIds, JobError, JobExit, JobHost, JobPhase, JobSpec, NativeJobs, SourceMount,
};
use sha2::{Digest, Sha256};

mod operator;

pub use operator::{OperatorRooms, StoreVolume};

// Plan: melt-flow-command-step-run-port, fastenv-step-read-record (forge plan §4.2, §4.6, §5)
// Intent: a registered workflow whose step is a command runs that command as one bounded job on the rootless runtime.
// Approach: `JobRooms` gives each job its connection and its volumes, and `OperatorRooms` is the one over a FastEnv
//           operator socket. The job is planned and submitted through `ForgeJobs`. A read record starts before the
//           submit and is kept after the exit, when the operator gave a folder for records.
// Status: implemented, compile only, untested. No host installs it. The step cannot name a secret, a cache, a runner or
//         a capability: `melt_flow::run_port` refuses those first. A `wait` step is refused there too.

/// An image a step may name in `container`, pinned by digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedImage {
    pub repository: String,
    /// `sha256:` and 64 hex characters.
    pub digest: String,
    /// The non-root identity the image runs as. `None` runs it as the host user.
    pub user: Option<ImageIds>,
}

/// What the operator fixes for every command step. A flow changes none of it.
#[derive(Debug, Clone, PartialEq)]
pub struct StepPolicy {
    /// [`ForgeJobRole::TrunkWarm`] is refused: a step's command never writes the compile store.
    pub role: ForgeJobRole,
    /// The start of every job name: exactly the `job_prefix` of this principal's controller record on the FastEnv
    /// server, at most 28 characters. The operator socket admits no other name than that prefix and 36 characters more.
    pub job_prefix: String,
    /// The image of a step that names none.
    pub image: PinnedImage,
    /// The images a step may name, by the name it uses.
    pub containers: BTreeMap<String, PinnedImage>,
    /// Shells a step may name, each with its absolute path in the image. A step that names none gets `/bin/sh`.
    pub shells: BTreeMap<String, String>,
    /// Where a step starts. A step's own relative folder is under it.
    pub working_directory: String,
    /// Variables of every step. A step's own variable of the same name wins.
    pub env: BTreeMap<String, String>,
    pub profile: String,
    pub memory_bytes: u64,
    pub cpus: Option<f64>,
    pub pids: Option<u64>,
    pub disk_bytes: u64,
    /// The time limit of a step that states none.
    pub default_minutes: u64,
    /// The longest a step may ask for.
    pub max_minutes: u64,
}

/// The volumes one job gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRoom {
    pub volumes: ForgeJobVolumes,
    /// The job's source, mounted read-only.
    pub source: Option<SourceMount>,
    /// The host folders of the mounts, for a read record. `None` keeps none.
    pub dirs: Option<MountDirs>,
}

/// Gives each job its connection and its volumes. Every call may come again for the same job, also in another process.
pub trait JobRooms: Send + Sync {
    /// A connection that may look at `job`. `volumes` are the exact names it may also mount. Empty for a look only.
    fn connect(&self, job: &str, volumes: &[String]) -> Result<Arc<NativeJobs>, CommandJobError>;
    /// Make the volumes of `job`, or give the ones it already holds.
    fn open(&self, job: &str) -> Result<JobRoom, CommandJobError>;
    /// The job ended and its output was read. Free what only it used. A failure loses space and nothing else.
    fn close(&self, job: &str);
}

/// Records of the files each step read. Off without it.
pub struct StepRecording {
    pub records: StepReadRecords,
    /// Steps a person declared to need no clock, no random number and no other ambient input. The record of any other
    /// step is never complete.
    pub deterministic_steps: Vec<String>,
}

/// The most records that run at once. Each watches a whole source folder. A step past it gets no record.
const MAX_RECORDERS: usize = 8;

/// Runs the command steps of flows as advisory forge jobs.
pub struct ForgeCommandJobs {
    policy: StepPolicy,
    rooms: Arc<dyn JobRooms>,
    recording: Option<StepRecording>,
    /// The records of running jobs, by job name. A restart loses them, and then there is no record: the check runs again.
    running: Mutex<HashMap<String, StepReads>>,
}

impl ForgeCommandJobs {
    pub fn new(policy: StepPolicy, rooms: Arc<dyn JobRooms>) -> Result<Self, String> {
        if policy.role.writes_store() {
            return Err("a command step never writes the compile store".to_string());
        }
        if policy.job_prefix.len() > MAX_JOB_NAME - JOB_ID_CHARS {
            return Err(format!(
                "the job prefix is over {} characters",
                MAX_JOB_NAME - JOB_ID_CHARS
            ));
        }
        if policy.default_minutes == 0 || policy.default_minutes > policy.max_minutes {
            return Err(
                "the default time limit must be from one minute to the longest".to_string(),
            );
        }
        let absolute = |p: &String| p.starts_with('/');
        if !absolute(&policy.working_directory) || !policy.shells.values().all(absolute) {
            return Err("the working folder and every shell need an absolute path".to_string());
        }
        Ok(Self {
            policy,
            rooms,
            recording: None,
            running: Mutex::new(HashMap::new()),
        })
    }

    /// Keep a record of the files each step reads. Off without this call.
    pub fn with_recording(mut self, recording: StepRecording) -> Self {
        self.recording = Some(recording);
        self
    }

    /// The source a host hands to `FlowHandler::with_command_jobs`.
    pub fn source(self) -> Arc<CommandJobsSource> {
        let jobs = Arc::new(self);
        Arc::new(move |_task| {
            Ok(Box::new(TaskJobs {
                jobs: Arc::clone(&jobs),
                connections: HashMap::new(),
            }) as Box<dyn CommandJobs>)
        })
    }

    fn running(&self) -> MutexGuard<'_, HashMap<String, StepReads>> {
        self.running.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The job of one attempt, with no volume in it. Everything the policy does not allow is refused here.
    fn spec(&self, job: &str, request: &CommandRequest<'_>) -> Result<JobSpec, CommandJobError> {
        let refuse = |why: String| {
            Err(CommandJobError::Unsupported(format!(
                "step {}: {why}",
                request.step_id
            )))
        };
        let p = &self.policy;
        if request.commands.is_empty() {
            return refuse("it has no command".to_string());
        }
        let image = match request.container {
            None => &p.image,
            Some(name) => match p.containers.get(name) {
                Some(image) => image,
                None => return refuse(format!("no digest is known for the image {name:?}")),
            },
        };
        let shell = match request.shell {
            None => "/bin/sh",
            Some(name) => match p.shells.get(name) {
                Some(path) => path,
                None => {
                    return refuse(format!("the shell {name:?} is not one the operator allows"))
                }
            },
        };
        let minutes = request.timeout_minutes.unwrap_or(p.default_minutes);
        if minutes == 0 || minutes > p.max_minutes {
            return refuse(format!(
                "its time limit of {minutes} minutes is not from 1 to {}",
                p.max_minutes
            ));
        }
        let folder = match request.working_directory {
            None => p.working_directory.clone(),
            Some(d) if d.starts_with('/') => d.to_string(),
            Some(d) => format!("{}/{d}", p.working_directory.trim_end_matches('/')),
        };
        let mut env = p.env.clone();
        env.extend(request.env.clone());
        let mut command: Vec<String> = [
            "/bin/sh",
            "-c",
            RUN_IN_ORDER,
            "step",
            folder.as_str(),
            shell,
        ]
        .map(str::to_string)
        .to_vec();
        command.extend_from_slice(request.commands);
        Ok(JobSpec {
            id: job.to_string(),
            image_repository: image.repository.clone(),
            image_digest: image.digest.clone(),
            command,
            env,
            profile: p.profile.clone(),
            credentials_mode: "none".to_string(),
            egress: Vec::new(),
            memory_bytes: p.memory_bytes,
            cpus: p.cpus,
            pids: p.pids,
            disk_bytes: Some(p.disk_bytes),
            wall_clock_secs: minutes.saturating_mul(60),
            source_mount: None,
            output_mount: None,
            broker_mount: None,
            image_user: image.user,
        })
    }

    /// Start to record, where the operator asked for it. A record that cannot start is no reason not to run the step.
    fn record(
        &self,
        step_id: &str,
        room: &JobRoom,
        planned: &PlannedForgeJob,
    ) -> Option<StepReads> {
        let (recording, dirs) = (self.recording.as_ref()?, room.dirs.as_ref()?);
        if self.running().len() >= MAX_RECORDERS {
            return None;
        }
        let declared = recording.deterministic_steps.iter().any(|s| s == step_id);
        StepReads::begin_planned(dirs, step_id, planned, declared).ok()
    }
}

/// Runs each command in a shell of its own and stops at the first that fails, with its exit code. The arguments are
/// the folder, the shell and the commands, so no command is ever pasted into a script.
const RUN_IN_ORDER: &str =
    r#"cd -- "$1" || exit 1; s=$2; shift 2; for c in "$@"; do "$s" -c "$c" || exit "$?"; done"#;

/// The longest job name FastEnv takes.
const MAX_JOB_NAME: usize = 64;
/// The length of a UUID with its hyphens. FastEnv's `grant-job` takes no job name but its recorded prefix and one.
const JOB_ID_CHARS: usize = 36;

/// The one name of an attempt's job: the prefix and a UUID made from the attempt, so a repeat gives the same name. Each
/// part is hashed with its length, so two attempts never share one.
fn job_name(prefix: &str, request: &CommandRequest<'_>) -> String {
    let mut hash = Sha256::new();
    for part in [request.exec_id, request.step_id] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.update(request.attempt.to_le_bytes());
    let mut id = [0u8; 16];
    id.copy_from_slice(&hash.finalize()[..16]);
    // RFC 9562 version 8 is the form for an id of one's own making.
    id[6] = (id[6] & 0x0f) | 0x80;
    id[8] = (id[8] & 0x3f) | 0x80;
    let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{prefix}{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// The jobs of one claimed task.
struct TaskJobs {
    jobs: Arc<ForgeCommandJobs>,
    /// The connection of each job, so one task asks for each token once.
    connections: HashMap<String, Arc<NativeJobs>>,
}

/// What the flow's log keeps: the job's name and its incarnation. A job name holds no colon.
fn handle(job: &str, incarnation: &str) -> String {
    format!("{job}:{incarnation}")
}

impl TaskJobs {
    fn look(&mut self, job: &str) -> Result<Arc<NativeJobs>, CommandJobError> {
        if let Some(c) = self.connections.get(job) {
            return Ok(Arc::clone(c));
        }
        let c = self.jobs.rooms.connect(job, &[])?;
        self.connections.insert(job.to_string(), Arc::clone(&c));
        Ok(c)
    }

    /// The job ended. Keep its record, and free its room.
    fn ended(&self, job: &str, incarnation: &str, seen: &melt_runtime::native_job::JobObservation) {
        let reads = self.jobs.running().remove(job);
        if let (Some(reads), Some(recording)) = (reads, &self.jobs.recording) {
            // A record that is not kept is a missing record, and the check then runs again.
            let _ = recording.records.save(incarnation, &reads.finish(seen));
        }
        self.jobs.rooms.close(job);
    }
}

impl CommandJobs for TaskJobs {
    fn start(&mut self, request: &CommandRequest<'_>) -> Result<String, CommandJobError> {
        let job = job_name(&self.jobs.policy.job_prefix, request);
        let mut spec = self.jobs.spec(&job, request)?;
        // The provider starts an ended job of one name again. This attempt must not run twice, so it looks first.
        let host = self.look(&job)?;
        let seen = host.observe(&job).map_err(from_job)?;
        match (seen.phase, &seen.incarnation) {
            // Not there, or a start that a lost reply cut short. The same requests go on where it stopped, because the
            // session, the name and the body are the same.
            (JobPhase::Absent | JobPhase::Starting, _) => {}
            (_, Some(incarnation)) => return Ok(handle(&job, incarnation)),
            (_, None) => {
                return Err(CommandJobError::Unsupported(format!(
                    "the provider holds job {job} and never started it: {}",
                    seen.note.unwrap_or_default()
                )))
            }
        }
        let room = self.jobs.rooms.open(&job)?;
        spec.source_mount = room.source.clone();
        let mut volumes = vec![
            room.volumes.store.volume.clone(),
            room.volumes.build.volume.clone(),
        ];
        volumes.extend(room.source.iter().map(|m| m.volume.clone()));
        let host = self.jobs.rooms.connect(&job, &volumes)?;
        self.connections.insert(job.clone(), Arc::clone(&host));
        let forge = ForgeJobs::new(&host);
        let planned = match forge.plan(&ForgeJobRequest {
            role: self.jobs.policy.role,
            standing: ForgeStanding::Advisory,
            job: spec,
            volumes: room.volumes.clone(),
        }) {
            Ok(planned) => planned,
            Err(refusals) => {
                self.jobs.rooms.close(&job);
                return Err(from_refusals(&refusals));
            }
        };
        let reads = self.jobs.record(request.step_id, &room, &planned);
        match forge.submit(&planned) {
            Ok(started) => {
                if let Some(reads) = reads {
                    self.jobs.running().insert(job.clone(), reads);
                }
                Ok(handle(&job, &started.incarnation))
            }
            Err(e) => {
                if matches!(e, JobError::Unsupported { .. } | JobError::Unavailable(_)) {
                    // Nothing holds the volumes. The server refuses to delete one that is held.
                    self.jobs.rooms.close(&job);
                }
                Err(from_job(e))
            }
        }
    }

    fn observe(&mut self, logged: &str) -> Result<CommandJobState, CommandJobError> {
        let Some((job, incarnation)) = logged.split_once(':') else {
            return Err(CommandJobError::Unknown(format!(
                "{logged:?} names no job of this host"
            )));
        };
        let host = self.look(job)?;
        let seen = host.observe(job).map_err(from_job)?;
        if seen.phase == JobPhase::Absent || seen.incarnation.as_deref() != Some(incarnation) {
            self.jobs.running().remove(job);
            return Ok(CommandJobState::Unobserved);
        }
        let state = match seen.phase {
            JobPhase::Starting | JobPhase::Running | JobPhase::Stopping => {
                return Ok(CommandJobState::Running)
            }
            JobPhase::Uncertain => {
                return Err(CommandJobError::Unknown(seen.note.unwrap_or_else(|| {
                    format!("the provider cannot say what became of job {job}")
                })))
            }
            JobPhase::Exited | JobPhase::Failed | JobPhase::Removed | JobPhase::Absent => {
                match seen.exit {
                    Some(JobExit::Code(code)) => CommandJobState::Exited {
                        code,
                        output: output(&host, incarnation)?,
                    },
                    Some(JobExit::Signal(signal)) => CommandJobState::Killed { signal },
                    Some(JobExit::Unobserved) | None => CommandJobState::Unobserved,
                }
            }
        };
        self.ended(job, incarnation, &seen);
        Ok(state)
    }
}

/// The job's log. A server that keeps no output says so in its place, so an empty log always means no output.
fn output(host: &NativeJobs, incarnation: &str) -> Result<String, CommandJobError> {
    match host.logs(incarnation) {
        Ok(text) => Ok(text),
        Err(JobError::Unsupported { reason, .. }) => {
            Ok(format!("[no output: the server keeps none: {reason}]"))
        }
        Err(e) => Err(from_job(e)),
    }
}

fn from_job(e: JobError) -> CommandJobError {
    match e {
        JobError::Unsupported { .. } => CommandJobError::Unsupported(e.to_string()),
        JobError::Unavailable(m) => CommandJobError::Unavailable(m),
        // A failed request may have left a job. The next call under this attempt looks at what the provider holds.
        JobError::Unknown(m) | JobError::Failed(m) => CommandJobError::Unknown(m),
    }
}

fn from_refusals(refusals: &[ForgeJobRefusal]) -> CommandJobError {
    let text = refusals
        .iter()
        .map(|r| format!("{}: {}", r.code, r.message))
        .collect::<Vec<_>>()
        .join("; ");
    if refusals.iter().any(|r| r.code == "forge-host-not-read") {
        CommandJobError::Unavailable(text)
    } else {
        CommandJobError::Unsupported(text)
    }
}
