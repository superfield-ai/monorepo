//! `run-ci`'s v1 command walk, on the one engine (`control-flow-design.md`,
//! step 13).
//!
//! A node with no flowd v2 listener runs the gate's commands itself. That walk
//! is a one-job fan-out: each command is a `run` step of one chain, and the
//! forge-flow driver issues them, one at a time and in order, through a run
//! port. This module is that port and the call that builds the chain. It holds
//! no loop and no rule about which command runs next.
//!
//! The walk stops at the first command that is not green. `--no-fail-fast`
//! does not change that: it reaches the commands as an environment variable
//! (`NO_FAIL_FAST_ENV`), so a command that runs many gates keeps going inside
//! itself, and `run-ci` still stops walking commands once one is red.

use forge_core::FlowStep;
use forge_flow::{MemLog, PortCall, PortReply, RunPort};

/// The commands as the chain the driver walks. Each id is the command's
/// position, so two equal commands stay two steps.
pub(crate) fn command_steps(commands: &[String]) -> Vec<FlowStep> {
    commands
        .iter()
        .enumerate()
        .map(|(at, command)| FlowStep {
            id: at.to_string(),
            run: vec![command.clone()],
            ..FlowStep::default()
        })
        .collect()
}

/// The run port of the walk: it runs one command and folds its result into the
/// run's `CiResult`, exactly as the loop it replaced did.
pub(crate) struct V1Commands<'a> {
    pub ci: &'a mut forge_ci::CiResult,
    /// A scoped run prints a header before each command's output.
    pub scoped: bool,
    pub run_one: &'a mut dyn FnMut(&str) -> forge_ci::CiResult,
}

impl RunPort for V1Commands<'_> {
    fn run(&mut self, call: &PortCall<'_>) -> PortReply {
        let command = call.step.run.first().map_or("", String::as_str);
        let one = (self.run_one)(command);
        if self.scoped {
            self.ci.stdout.push_str(&format!("== {} ==\n", command));
        }
        let green = one.green;
        crate::absorb_command_result(self.ci, one);
        if green {
            PortReply::Finished {
                reply: String::new(),
                spend: Default::default(),
                node: None,
            }
        } else {
            PortReply::Failed {
                reason: format!("command failed: {command}"),
            }
        }
    }
}

/// Walk `commands` through `port`. With `fail_fast` the walk ends at the first
/// command that fails. The run's own call passes `true`.
pub(crate) fn walk_commands(
    commands: &[String],
    fail_fast: bool,
    port: &mut dyn RunPort,
) -> Result<(), String> {
    let steps = command_steps(commands);
    let mut log = MemLog::default();
    forge_flow::run_commands("run-ci", &steps, fail_fast, port, &mut log)
        .map(|_| ())
        .map_err(|e| e.to_string())
}
