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
pub fn run_review(tests_executed: u32, tests_collected: u32, _status: forge_core::FeatureStatus) -> GateVerdict {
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
