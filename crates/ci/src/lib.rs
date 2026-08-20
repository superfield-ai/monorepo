use forge_core::GateVerdict;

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

pub fn run_compliance_script(command: &str) -> GateVerdict {
    run_compliance_script_in(command, None)
}

/// Run the compliance command, optionally inside a specific directory.
pub fn run_compliance_script_in(command: &str, dir: Option<&str>) -> GateVerdict {
    if command.is_empty() {
        return GateVerdict::None;
    }
    let r = forge_git::run_in("sh", &["-c", command], dir);
    if r.exit_ok { GateVerdict::Pass } else { GateVerdict::Fail }
}

pub fn run_review(tests_executed: u32, tests_collected: u32, status: forge_core::FeatureStatus) -> GateVerdict {
    let tests_ok = tests_executed > 0 || status == forge_core::FeatureStatus::Proposed;
    let coverage_ok = if tests_collected > 0 {
        tests_executed as f64 / tests_collected as f64 >= 0.8
    } else {
        true
    };

    if tests_ok && coverage_ok {
        GateVerdict::Pass
    } else if tests_ok {
        GateVerdict::Advisory
    } else {
        GateVerdict::Fail
    }
}
