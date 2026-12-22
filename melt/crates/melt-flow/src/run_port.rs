//! The run port for command steps: one `run` step is one bounded job. Hero Pass code
//! (`docs/prototypes/forge-hero-pass/README.md`): compile only, untested.
//!
//! [`crate::host::FlowHandler`] installs it only when its caller supplies a [`CommandJobsSource`]
//! ([`FlowHandler::with_command_jobs`](crate::host::FlowHandler::with_command_jobs)). Without one, a flow with a `run`
//! step is refused by step id before any step starts, exactly as before. A `wait` step is refused in both cases.

use std::collections::BTreeMap;

use forge_flow::{PortCall, PortReply, RunPort};
use forge_flow_model::spend::Spend;
use forge_flow_model::types::{FlowStep, StepKind};
use melt_worker::Task;
use serde::{Deserialize, Serialize};

// Plan: melt-flow-command-step-run-port (forge plan §5 Melt, §4.2)
// Intent: a registered workflow whose step is a command runs that command as one bounded job.
// Approach: the caller owns a `CommandJobs`, which starts a step's commands as a job and reads its exit. The port
//           answers `Pending` with the job's incarnation as the handle, and `Finished` or `Failed` when the job ends.
//           melt-flow links no runtime crate (`tests/boundary.rs`), so the implementation of `CommandJobs` over
//           `melt_runtime::forge_jobs::ForgeJobs` is `melt_flow_jobs::ForgeCommandJobs`, which links both.
// Status: the port, the host's hook and that implementation are implemented, compile only, untested. No host installs a
//         `CommandJobsSource`, so every host still refuses a `run` step. A `wait` step has no design here.

/// The commands of one attempt of one `run` step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest<'a> {
    /// The execution, the step and the attempt name the work. The same three are the same job.
    pub exec_id: &'a str,
    pub step_id: &'a str,
    pub attempt: u32,
    /// Shell commands, run in order. The first that fails ends the step.
    pub commands: &'a [String],
    pub env: &'a BTreeMap<String, String>,
    pub working_directory: Option<&'a str>,
    /// `None` is the implementation's own default shell.
    pub shell: Option<&'a str>,
    /// `None` when the flow states none. The implementation must still bound the job.
    pub timeout_minutes: Option<u64>,
    /// The image the step names. An implementation that cannot resolve it to a digest answers `Unsupported`.
    pub container: Option<&'a str>,
}

/// Why a command step did not become a job, or could not be observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandJobError {
    /// The host cannot run it, and says what is missing. The flow ends as refused.
    Unsupported(String),
    /// The host may or may not have started it. It is asked again under the same attempt, never as new work.
    Unknown(String),
    /// The host was not reached, and nothing was sent.
    Unavailable(String),
}

/// What became of a started command step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandJobState {
    Running,
    /// The job exited with `code`. `output` is its log, both streams together.
    Exited {
        code: i32,
        output: String,
    },
    /// The job was killed by a signal, such as at its deadline.
    Killed {
        signal: i32,
    },
    /// The exit was not observed. Never success.
    Unobserved,
}

/// Starts the commands of one `run` step as one bounded job, and observes it.
pub trait CommandJobs {
    /// Start the step's job and return its incarnation. A repeat with the same execution, step and attempt starts
    /// nothing new and returns the same incarnation: the port repeats it when a crash lost the first answer.
    fn start(&mut self, request: &CommandRequest<'_>) -> Result<String, CommandJobError>;
    fn observe(&mut self, incarnation: &str) -> Result<CommandJobState, CommandJobError>;
}

/// Gives the job host for one task. Asked only for a flow that holds a `run` step.
pub type CommandJobsSource =
    dyn Fn(&Task) -> Result<Box<dyn CommandJobs>, CommandJobError> + Send + Sync;

/// The most output one reply keeps. The end is kept, because a failure is reported there.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// The logged name of a started job.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Handle {
    command_job: String,
}

/// The reply of a finished step. Routing reads `success`, as it does for ctl's run steps.
#[derive(Debug, Serialize)]
struct Reply<'a> {
    success: bool,
    exit_code: i32,
    output: &'a str,
    /// True when the start of the output was cut.
    output_truncated: bool,
}

/// The run port over a supplied [`CommandJobs`].
pub struct JobRunPort {
    jobs: Box<dyn CommandJobs>,
}

impl JobRunPort {
    pub fn new(jobs: Box<dyn CommandJobs>) -> Self {
        Self { jobs }
    }

    fn start(&mut self, call: &PortCall<'_>) -> PortReply {
        let step = call.step;
        let request = CommandRequest {
            exec_id: &call.key.exec_id,
            step_id: &call.key.step_id,
            attempt: call.key.attempt,
            commands: &step.run,
            env: &step.env,
            working_directory: step.working_directory.as_deref(),
            shell: step.shell.as_deref(),
            timeout_minutes: step.timeout_minutes,
            container: step.container.as_deref(),
        };
        match self.jobs.start(&request) {
            Ok(command_job) => match serde_json::to_string(&Handle { command_job }) {
                Ok(handle) => PortReply::Pending { handle },
                Err(e) => PortReply::Aborted {
                    reason: format!("the job's handle cannot be written: {e}"),
                },
            },
            Err(e) => not_run(e),
        }
    }

    fn observe(&mut self, handle: &str) -> PortReply {
        let job = match serde_json::from_str::<Handle>(handle) {
            Ok(h) => h.command_job,
            // The logged work is not a job of this port, so nothing may start in its place.
            Err(e) => {
                return PortReply::Aborted {
                    reason: format!("the logged handle names no command job: {e}"),
                }
            }
        };
        match self.jobs.observe(&job) {
            Ok(CommandJobState::Running) => PortReply::Pending {
                handle: handle.to_string(),
            },
            Ok(CommandJobState::Exited { code, output }) => exited(code, &output),
            Ok(CommandJobState::Killed { signal }) => PortReply::Failed {
                reason: format!("job {job} was killed by signal {signal}"),
            },
            Ok(CommandJobState::Unobserved) => PortReply::Failed {
                reason: format!("the exit of job {job} was not observed"),
            },
            Err(e) => not_run(e),
        }
    }
}

impl RunPort for JobRunPort {
    fn run(&mut self, call: &PortCall<'_>) -> PortReply {
        if let Some(why) = unserved(call.step) {
            return PortReply::Refused { reason: why };
        }
        match call.handle {
            None => self.start(call),
            Some(handle) => self.observe(handle),
        }
    }
}

fn not_run(e: CommandJobError) -> PortReply {
    match e {
        CommandJobError::Unsupported(reason) => PortReply::Refused { reason },
        CommandJobError::Unknown(m) => PortReply::Aborted {
            reason: format!("the job's state is unknown: {m}"),
        },
        CommandJobError::Unavailable(m) => PortReply::Aborted {
            reason: format!("the job host was not reached: {m}"),
        },
    }
}

/// A command that exits non-zero is an answer, and the flow routes on it.
fn exited(code: i32, output: &str) -> PortReply {
    let mut cut = output.len().saturating_sub(MAX_OUTPUT_BYTES);
    while !output.is_char_boundary(cut) {
        cut += 1;
    }
    let reply = Reply {
        success: code == 0,
        exit_code: code,
        output: &output[cut..],
        output_truncated: cut > 0,
    };
    match serde_json::to_string(&reply) {
        Ok(reply) => PortReply::Finished {
            reply,
            spend: Spend::default(),
            node: None,
        },
        Err(e) => PortReply::Aborted {
            reason: format!("the job's reply cannot be written: {e}"),
        },
    }
}

/// What this port cannot give `step`, as a refusal that names it. Each of these is a grant or a placement that a
/// product worker has no source for, so none is dropped in silence.
pub(crate) fn unserved(step: &FlowStep) -> Option<String> {
    let id = &step.id;
    if step.kind() != StepKind::Run {
        return Some(format!("step {id} is not a run step"));
    }
    let asked = [
        ("capabilities", !step.capabilities.is_empty()),
        ("secrets", !step.secrets.is_empty()),
        ("cache", !step.cache.is_empty()),
        ("runs-on", !step.runs_on.is_empty()),
    ];
    let (field, _) = asked.into_iter().find(|(_, asked)| *asked)?;
    Some(format!(
        "step {id} asks for {field}, which a command step of a product worker cannot have"
    ))
}
