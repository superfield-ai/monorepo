//! `flowd-start-tail-latency`: the real `flowd` binary's log names the time of
//! each startup step, in order, before its "startup completed" line. The test
//! reads the log the way an operator reads a lazy spawn's `<socket>.spawn.log`:
//! stderr goes to a file, and the file is what is checked.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

mod real_flowd_support;

use forge_flowd::startup_timing::{parse_step_line, STEPS};
use std::time::{Duration, Instant};

struct Reaper(std::process::Child);

impl Drop for Reaper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn completed_secs(log: &str) -> Option<f64> {
    log.lines().find_map(|line| {
        line.strip_prefix("flowd: startup completed in ")?
            .split_once('s')?
            .0
            .parse()
            .ok()
    })
}

#[test]
fn the_startup_log_names_the_time_of_every_step_in_order() {
    forge_test_skip::not_run_without!(
        forge_sandbox::docker_available(),
        "a Docker daemon: flowd refuses to start without one"
    );
    let _lock = real_flowd_support::lock_against_concurrent_reconcile_orphans_tests();
    let install = real_flowd_support::build_scratch_install("step-timing");
    let log_path = install.dir.join("flowd.sock.spawn.log");
    let log_file = std::fs::File::create(&log_path).unwrap();

    let child = std::process::Command::new(real_flowd_support::flowd_binary())
        .arg("--config")
        .arg(&install.config_path)
        .stdin(std::process::Stdio::null())
        .stdout(log_file.try_clone().unwrap())
        .stderr(log_file)
        .spawn()
        .expect("spawn the real flowd binary");
    let _reaper = Reaper(child);

    let deadline = Instant::now() + Duration::from_secs(30);
    let log = loop {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        if completed_secs(&log).is_some() {
            break log;
        }
        assert!(
            Instant::now() < deadline,
            "flowd never logged its startup completed line.\nlog:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };

    let steps: Vec<(&str, f64, f64)> = log.lines().filter_map(parse_step_line).collect();
    let names: Vec<&str> = steps.iter().map(|(name, _, _)| *name).collect();
    assert_eq!(
        names, STEPS,
        "the log must name every startup step once, in order.\nlog:\n{log}"
    );
    let mut previous_at = 0.0;
    for (name, took, at) in &steps {
        assert!(
            *took >= 0.0,
            "step {name} took a negative time.\nlog:\n{log}"
        );
        assert!(
            *at >= previous_at && *at + 0.0001 >= previous_at + took,
            "step {name} ends before the step before it plus its own time.\nlog:\n{log}"
        );
        previous_at = *at;
    }
    let total = completed_secs(&log).unwrap();
    assert!(
        previous_at <= total + 0.0001,
        "the last step ends after the startup completed line.\nlog:\n{log}"
    );
}
