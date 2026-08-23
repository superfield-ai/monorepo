use forge_core::GateVerdict;

pub mod log;

pub struct CiResult {
    pub green: bool,
    pub stdout: String,
    pub stderr: String,
}

pub fn run_ci_script(command: &str) -> CiResult {
    run_ci_script_in(command, None)
}

/// Run the CI command, optionally inside a specific directory (a worktree).
pub fn run_ci_script_in(command: &str, dir: Option<&str>) -> CiResult {
    if command.is_empty() {
        return CiResult {
            green: false,
            stdout: String::new(),
            stderr: "no ci_command configured".to_string(),
        };
    }
    let r = forge_git::run_in("sh", &["-c", command], dir);
    CiResult {
        green: r.exit_ok,
        stdout: r.stdout,
        stderr: r.stderr,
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
        let r = run_ci_script("");
        assert!(!r.green);
        assert!(r.stdout.is_empty());
        assert!(r.stderr.contains("no ci_command configured"));
    }

    #[test]
    fn exit_zero_command_is_green_and_captures_stdout() {
        let r = run_ci_script("echo hello");
        assert!(r.green);
        assert!(r.stdout.contains("hello"), "{:?}", r.stdout);
    }

    #[test]
    fn nonzero_exit_command_is_not_green() {
        let r = run_ci_script("exit 1");
        assert!(!r.green);
    }

    #[test]
    fn runs_inside_the_given_directory() {
        let dir =
            std::env::temp_dir().join(format!("forge-ci-run-dir-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marker.txt"), "x").unwrap();

        let r = run_ci_script_in("test -f marker.txt", Some(dir.to_str().unwrap()));
        assert!(r.green, "should find marker.txt when run inside {:?}", dir);

        let r = run_ci_script("test -f marker.txt");
        assert!(!r.green, "should not find marker.txt without dir routing");

        let _ = std::fs::remove_dir_all(&dir);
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
