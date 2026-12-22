//! A run port for command steps. Hero Pass scaffold (`docs/prototypes/forge-hero-pass/README.md`).
//!
//! [`crate::host::FlowHandler`] does not install it. A flow with a `run` or `wait` step is still refused by
//! step id before any step starts, exactly as before. This module only names the seam a command step would
//! go through.

use forge_flow::{PortCall, PortReply, RunPort};

// Plan: docs/prototypes/forge-prototype-plan.md §5 Melt row 1 (a flow that can run a command step through
//       FastEnv); §4.2
// Intent: a registered workflow whose step is a command runs that command as one bounded job.
// Approach: the host owns a `CommandJobs`, which starts a step's commands as a job and reads its exit. The
//           port answers `Pending` with the job's incarnation as the handle, and `Finished` or `Failed` when
//           the job ends. melt-flow links no runtime crate (`tests/boundary.rs`), so the implementation of
//           `CommandJobs` over `melt_runtime::native_job::JobHost` belongs to the crate that links both.
// Status: proposed scaffold; not yet implemented. Nothing implements `CommandJobs`. `JobRunPort` declines
//         every call by name and starts nothing. A `wait` step has no design here.
/// Why a command step did not become a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandJobError {
    /// The host cannot run it, and says what is missing.
    Unsupported(String),
    /// The host may or may not have started it. Never retried as new work.
    Unknown(String),
}

/// What became of a started command step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandJobState {
    Running,
    Exited { code: i32, output: String },
    /// The exit was not observed. Never success.
    Unobserved,
}

/// Starts the commands of one `run` step as one bounded job, and observes it.
pub trait CommandJobs {
    /// Start the step's commands. `key` is the attempt's idempotency key, so a repeat starts nothing new.
    /// Returns the job's incarnation.
    fn start(&mut self, key: &str, step_id: &str, commands: &[String]) -> Result<String, CommandJobError>;
    fn observe(&mut self, incarnation: &str) -> Result<CommandJobState, CommandJobError>;
}

/// The run port a command-step host would install. It declines every call.
#[derive(Debug, Default, Clone, Copy)]
pub struct JobRunPort;

/// The reason [`JobRunPort`] gives. It is a conclusion, so the driver never retries the step.
pub const RUN_PORT_NOT_BUILT: &str =
    "a command step through FastEnv is not built (docs/prototypes/forge-prototype-plan.md, section 5, Melt)";

impl RunPort for JobRunPort {
    fn run(&mut self, call: &PortCall<'_>) -> PortReply {
        PortReply::Refused {
            reason: format!("step {}: {RUN_PORT_NOT_BUILT}", call.step.id),
        }
    }
}
