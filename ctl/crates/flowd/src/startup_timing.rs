//! `flowd-start-tail-latency`: flowd's log names how long each startup step
//! took, so a slow start says which step was slow (`docs/technical/daemon.md`,
//! "Daemon startup and self-check budget").
//!
//! One line per step, written to stderr (the spawn log of a lazily started
//! flowd): `flowd: startup step <name> took <secs>s (at <secs>s)`. "took" is
//! the step's own time. "at" is the time since `main` began.

use std::time::Instant;

/// The steps of a start, in the order `main` runs them. A start that refuses
/// or loses the bind race stops early, so a log may hold only a prefix.
pub const STEPS: &[&str] = &[
    "config",
    "docker_api_reconcile",
    "oci_registry",
    "self_check",
    "profile_qualification",
    "execution_profiles",
    "durable_probe",
    "docker_probe",
    "egress_network",
    "socket_bind",
    "orphan_reconcile",
    "cache_sweep",
    "egress_proxy",
    "receipt_key",
    "durable_store",
    "v2_authority",
];

/// Times the steps of one start.
pub struct StartupClock {
    start: Instant,
    last: Instant,
}

impl StartupClock {
    /// A clock whose time zero is `start`, the instant `main` began.
    pub fn starting_at(start: Instant) -> Self {
        StartupClock { start, last: start }
    }

    /// Ends the step `name` now and returns its log line.
    pub fn step(&mut self, name: &str) -> String {
        let now = Instant::now();
        let line = step_line(
            name,
            now.duration_since(self.last).as_secs_f64(),
            now.duration_since(self.start).as_secs_f64(),
        );
        self.last = now;
        line
    }
}

/// The log line for one step.
pub fn step_line(name: &str, took_secs: f64, at_secs: f64) -> String {
    format!("flowd: startup step {name} took {took_secs:.4}s (at {at_secs:.4}s)")
}

/// Reads a step line back: `(name, took, at)`. `None` for any other line.
pub fn parse_step_line(line: &str) -> Option<(&str, f64, f64)> {
    let rest = line.trim_end().strip_prefix("flowd: startup step ")?;
    let (name, rest) = rest.split_once(" took ")?;
    let (took, rest) = rest.split_once("s (at ")?;
    let at = rest.strip_suffix("s)")?;
    Some((name, took.parse().ok()?, at.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_line_parses_back_to_its_name_and_times() {
        let line = step_line("docker_probe", 0.0123, 0.4567);
        assert_eq!(
            line,
            "flowd: startup step docker_probe took 0.0123s (at 0.4567s)"
        );
        assert_eq!(
            parse_step_line(&line),
            Some(("docker_probe", 0.0123, 0.4567))
        );
        assert_eq!(parse_step_line("flowd: startup completed in 0.1s"), None);
    }

    #[test]
    fn each_step_is_timed_from_the_end_of_the_one_before() {
        let start = Instant::now();
        let mut clock = StartupClock::starting_at(start);
        let (_, first_took, first_at) = parse_step_line(&clock.step("config"))
            .map(|(n, t, a)| (n.to_string(), t, a))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let second = clock.step("socket_bind");
        let (name, took, at) = parse_step_line(&second).unwrap();
        assert_eq!(name, "socket_bind");
        assert!(took >= 0.02, "{second}");
        assert!(at >= first_at + took - 0.0001, "{second}");
        assert!(first_took <= first_at + 0.0001);
    }
}
