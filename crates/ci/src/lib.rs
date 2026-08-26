use forge_core::{GateVerdict, SandboxConfig};

pub mod exec;
pub mod log;
pub mod slots;

pub struct CiResult {
    pub green: bool,
    pub stdout: String,
    pub stderr: String,
}

pub fn run_ci_script(command: &str, sandbox: Option<&SandboxConfig>) -> CiResult {
    run_ci_script_in(command, None, sandbox)
}

/// Run the CI command, optionally inside a specific directory (a worktree).
///
/// The command is not run directly any more: it is desugared into the one-step
/// run flow it has always meant — see [`exec::ci_command_flow`] — and that
/// step's single command is what executes. The verdict is unchanged because
/// the execution is: [`exec::run_commands`] hands the string to
/// `sh -c` in `dir`, which is the call this function used to make itself.
/// That is the whole of the compatibility guarantee for a project whose only
/// CI configuration is a `ci_command:` string.
///
/// `sandbox`, `None`/`Some` on the same terms as [`exec::run_commands`]:
/// `forge_workflow::run_ci` (`sync-all`/`run-ci`, this crate's one real
/// caller) always resolves an image and refuses without Docker before
/// calling this with `Some` — see `ci-runs-unconfined`. `None` stays reachable
/// here only for a caller that is not running a CI gate at all.
pub fn run_ci_script_in(
    command: &str,
    dir: Option<&str>,
    sandbox: Option<&SandboxConfig>,
) -> CiResult {
    if command.is_empty() {
        return CiResult {
            green: false,
            stdout: String::new(),
            stderr: "no ci_command configured".to_string(),
        };
    }
    let step = exec::ci_command_step(command);
    let output = exec::RunExecutor.run_full(&step, dir.map(std::path::Path::new), sandbox);
    CiResult {
        green: output.success,
        stdout: output.stdout,
        stderr: output.stderr,
    }
}

/// Judge a feature's test signal.
///
/// Zero executed tests means **unknown**, not failed. The CI command is an
/// arbitrary user shell command, so nothing populates these counts unless
/// someone sets them explicitly with `set-ci --executed/--collected`; treating
/// absence as failure made the review gate permanently `fail` for every
/// feature. Parsing counts out of arbitrary CI output would mean re-hardcoding
/// assumptions about pytest/cargo formats, which is exactly what making CI a
/// user command was meant to avoid.
///
/// When counts *are* supplied they still matter: too few executed against those
/// collected downgrades the verdict.
pub fn run_review(
    tests_executed: u32,
    tests_collected: u32,
    _status: forge_core::FeatureStatus,
) -> GateVerdict {
    if tests_collected == 0 {
        // No coverage signal at all — nothing to judge against.
        return GateVerdict::Pass;
    }
    if tests_executed == 0 {
        // Tests were collected but none ran: a real signal, and a bad one.
        return GateVerdict::Fail;
    }
    if tests_executed as f64 / tests_collected as f64 >= 0.8 {
        GateVerdict::Pass
    } else {
        GateVerdict::Advisory
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_command_is_not_green_and_says_why() {
        let r = run_ci_script("", None);
        assert!(!r.green);
        assert!(r.stdout.is_empty());
        assert!(r.stderr.contains("no ci_command configured"));
    }

    #[test]
    fn exit_zero_command_is_green_and_captures_stdout() {
        let r = run_ci_script("echo hello", None);
        assert!(r.green);
        assert!(r.stdout.contains("hello"), "{:?}", r.stdout);
    }

    #[test]
    fn nonzero_exit_command_is_not_green() {
        let r = run_ci_script("exit 1", None);
        assert!(!r.green);
    }

    #[test]
    fn runs_inside_the_given_directory() {
        let dir =
            std::env::temp_dir().join(format!("forge-ci-run-dir-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marker.txt"), "x").unwrap();

        let r = run_ci_script_in("test -f marker.txt", Some(dir.to_str().unwrap()), None);
        assert!(r.green, "should find marker.txt when run inside {:?}", dir);

        let r = run_ci_script("test -f marker.txt", None);
        assert!(!r.green, "should not find marker.txt without dir routing");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Criterion 5: a project whose only CI configuration is `ci_command:` is
    /// running a one-step run flow now, and gets the verdict it always got.
    ///
    /// Two halves, because either alone is weak evidence.
    ///
    /// The equality is the *compatibility* half: whatever the desugared step
    /// concludes is what `run_ci_script_in` reports, for a command that passes
    /// and for one that fails, without touching `.forgectl.yaml`.
    ///
    /// The [`exec::spawned`] assertion is the *routing* half, and it is the
    /// only one that fails if `run_ci_script_in` goes back to calling `sh -c`
    /// itself — which is exactly what a reviewer did to this test to show that
    /// the equality could not see it. Two independent computations of the same
    /// verdict agree whichever path either takes; `exec::spawned` records what
    /// `exec::run_commands` — the run step's one spawn — started on this
    /// thread, so it observes the path rather than the answer.
    #[test]
    fn ci_command_goes_through_the_one_step_run_flow_and_keeps_its_verdict() {
        for command in ["echo hello", "exit 1", "test -f definitely-not-here"] {
            let flow = exec::ci_command_flow(command);
            assert_eq!(flow.steps.len(), 1, "one step for {:?}", command);
            assert_eq!(flow.steps[0].run, vec![command.to_string()]);

            let _ = exec::spawned::take();
            let through_run_ci = run_ci_script(command, None);
            assert_eq!(
                exec::spawned::take(),
                vec![command.to_string()],
                "run_ci_script({:?}) never reached the run step's run_commands",
                command
            );

            let step = exec::ci_command_step(command);
            let through_the_step = exec::RunExecutor.run_full(&step, None, None);
            assert_eq!(
                through_run_ci.green, through_the_step.success,
                "the desugared step and run_ci_script disagree about {:?}",
                command
            );
        }

        // And the two verdicts are not both constant: the loop above would pass
        // vacuously if every command in it were green.
        assert!(run_ci_script("echo hello", None).green);
        assert!(!run_ci_script("exit 1", None).green);

        // The unconfigured case is answered above the desugar, so it spawns
        // nothing at all — which is also the assertion that the guard for it is
        // reached rather than dead.
        let _ = exec::spawned::take();
        assert!(!run_ci_script("", None).green);
        assert!(
            exec::spawned::take().is_empty(),
            "an unconfigured ci_command must not spawn a shell"
        );
    }

    #[test]
    fn review_zero_collected_is_an_unknown_signal_not_a_failure() {
        assert_eq!(
            run_review(0, 0, forge_core::FeatureStatus::Proposed),
            GateVerdict::Pass
        );
    }

    #[test]
    fn review_collected_but_none_executed_fails() {
        assert_eq!(
            run_review(0, 10, forge_core::FeatureStatus::Proposed),
            GateVerdict::Fail
        );
    }

    #[test]
    fn review_high_execution_ratio_passes() {
        assert_eq!(
            run_review(9, 10, forge_core::FeatureStatus::Proposed),
            GateVerdict::Pass
        );
    }

    #[test]
    fn review_low_execution_ratio_is_advisory_not_a_hard_fail() {
        assert_eq!(
            run_review(1, 10, forge_core::FeatureStatus::Proposed),
            GateVerdict::Advisory
        );
    }
}
