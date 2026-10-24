//! `ci-report-counts-skips`: a real libtest run with the skip log set records
//! the skipping test by name. The run is this executable, spawned again with
//! the variable set, so no test mutates its own process environment.

use std::process::Command;

#[test]
fn a_skipping_test() {
    forge_test_skip::skipping!("no {} on this host", "docker");
}

#[test]
fn a_skip_in_a_real_test_run_lands_in_the_log_by_name() {
    let log = std::env::temp_dir().join(format!("forge-test-skip-run-{}", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_skipping_test", "--nocapture"])
        .env(forge_test_skip::SKIP_LOG_ENV, &log)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("skipping: no docker on this host"),
        "{out:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "records::a_skipping_test\tno docker on this host\n"
    );
    let _ = std::fs::remove_file(&log);
}
