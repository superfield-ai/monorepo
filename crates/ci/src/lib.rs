use ps_core::GateVerdict;

pub struct CiResult {
    pub green: bool,
    pub tests_collected: u32,
    pub tests_executed: u32,
}

pub fn run_ci_suite() -> CiResult {
    let check = ps_git::run("cargo", &["check"]);
    let tests_collected = if check.exit_ok {
        let test_r = ps_git::run("cargo", &["test", "--", "--list"]);
        if test_r.exit_ok {
            test_r.stdout.lines().filter(|l| l.contains("test result:"))
                .filter_map(|l| l.split_whitespace().find(|w| w.chars().all(|c| c.is_ascii_digit())))
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0)
        } else {
            0
        }
    } else {
        0
    };

    let test_r = ps_git::run("cargo", &["test"]);
    let tests_executed: u32 = if test_r.exit_ok {
        test_r.stdout.lines()
            .filter(|l| l.contains("test result:"))
            .filter_map(|l| l.split_whitespace().find(|w| w.chars().all(|c| c.is_ascii_digit())))
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    } else {
        0
    };

    let clippy = ps_git::run("cargo", &["clippy"]);
    let fmt = ps_git::run("cargo", &["fmt", "--", "--check"]);

    CiResult {
        green: check.exit_ok && clippy.exit_ok && fmt.exit_ok && test_r.exit_ok,
        tests_collected,
        tests_executed,
    }
}

pub fn run_compliance() -> GateVerdict {
    let check = ps_git::run("cargo", &["check"]);
    let clippy = ps_git::run("cargo", &["clippy", "--", "-D", "warnings"]);
    let fmt = ps_git::run("cargo", &["fmt", "--", "--check"]);

    if check.exit_ok && clippy.exit_ok && fmt.exit_ok {
        GateVerdict::Pass
    } else {
        GateVerdict::Fail
    }
}

pub fn run_review(tests_executed: u32, tests_collected: u32, status: ps_core::FeatureStatus) -> GateVerdict {
    let tests_ok = tests_executed > 0 || status == ps_core::FeatureStatus::Proposed;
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
