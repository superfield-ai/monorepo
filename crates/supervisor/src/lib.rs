//! Superfield auto-supervisor: manages the forge auto-loop as a supervised daemon.
//!
//! Spawns the vendor binary (by default `forgectl auto-loop`) as a subprocess and
//! monitors it, restarting on crash with exponential backoff up to a cap. A run
//! that exceeds `tick_timeout_secs` is killed and treated as a crash.
//!
//! Deliberately built on `std` alone — no signal-handling or process crates — so
//! the binary stays free of system dependencies. See `Supervisor::run` for the
//! limits that follow from that.

use serde::{Deserialize, Serialize};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How often the supervisor polls a running child for exit.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Configuration for the supervisor daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorConfig {
    /// How many times to restart the vendor before giving up.
    pub max_restarts: u32,
    /// Initial backoff in seconds; doubles after each restart.
    pub initial_backoff_secs: u64,
    /// Maximum backoff cap in seconds.
    pub max_backoff_secs: u64,
    /// Wall-clock timeout for each tick iteration (seconds). Zero disables it.
    pub tick_timeout_secs: u64,
    /// Maximum memory budget for the supervised process (bytes).
    ///
    /// Not currently enforced — capping RSS needs `setrlimit`/cgroups, which
    /// would mean a `libc` dependency. Recorded so callers can round-trip it.
    pub memory_limit_bytes: Option<u64>,
    /// The vendor binary to run (default: "forgectl").
    pub vendor_binary: String,
    /// Arguments to pass to the vendor binary (default: ["auto-loop", "--max", "0"]).
    pub vendor_args: Vec<String>,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            max_restarts: 5,
            initial_backoff_secs: 2,
            max_backoff_secs: 300,
            tick_timeout_secs: 600,
            memory_limit_bytes: None,
            vendor_binary: "forgectl".to_string(),
            vendor_args: vec![
                "auto-loop".to_string(),
                "--max".to_string(),
                "0".to_string(),
            ],
        }
    }
}

/// Status of the supervised process.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorStatus {
    pub running: bool,
    pub restart_count: u32,
    pub current_backoff_secs: u64,
    pub uptime_secs: u64,
}

/// Why a supervised run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorOutcome {
    /// The vendor exited successfully; nothing to restart.
    Completed,
    /// The vendor kept failing and the restart budget ran out.
    RestartsExhausted { restarts: u32 },
}

/// What happened to a single vendor run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Success,
    Failed { code: Option<i32> },
    TimedOut,
}

/// Progress reports emitted as the supervisor works, so the caller owns all output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorEvent {
    /// A vendor process is now running. `pid` lets the caller track or kill it;
    /// it changes on every restart.
    Started {
        attempt: u32,
        pid: u32,
    },
    Exited {
        outcome: RunOutcome,
        ran_for: Duration,
    },
    Restarting {
        attempt: u32,
        backoff: Duration,
    },
    GaveUp {
        restarts: u32,
    },
}

pub struct Supervisor {
    config: SupervisorConfig,
    restart_count: u32,
    current_backoff_secs: u64,
}

impl Supervisor {
    pub fn new(config: SupervisorConfig) -> Self {
        let current_backoff_secs = config.initial_backoff_secs;
        Self {
            config,
            restart_count: 0,
            current_backoff_secs,
        }
    }

    pub fn status(&self, running: bool, uptime_secs: u64) -> SupervisorStatus {
        SupervisorStatus {
            running,
            restart_count: self.restart_count,
            current_backoff_secs: self.current_backoff_secs,
            uptime_secs,
        }
    }

    /// Supervise the vendor binary until it succeeds or the restart budget runs out.
    ///
    /// Blocks until then, reporting progress through `on_event`. Sleeps between
    /// restarts are real wall-clock waits.
    ///
    /// Signal handling is intentionally absent: with no signal crate available,
    /// the supervisor relies on the child sharing its process group, so a Ctrl+C
    /// in an interactive shell reaches both. A supervisor killed outright leaves
    /// its child running.
    pub fn run<F: FnMut(SupervisorEvent)>(
        &mut self,
        mut on_event: F,
    ) -> Result<SupervisorOutcome, String> {
        loop {
            let started = Instant::now();
            let mut child = self.spawn()?;
            on_event(SupervisorEvent::Started {
                attempt: self.restart_count,
                pid: child.id(),
            });
            let outcome = self.wait_for(&mut child)?;
            let ran_for = started.elapsed();

            on_event(SupervisorEvent::Exited {
                outcome: outcome.clone(),
                ran_for,
            });

            if outcome == RunOutcome::Success {
                return Ok(SupervisorOutcome::Completed);
            }

            if self.restart_count >= self.config.max_restarts {
                on_event(SupervisorEvent::GaveUp {
                    restarts: self.restart_count,
                });
                return Ok(SupervisorOutcome::RestartsExhausted {
                    restarts: self.restart_count,
                });
            }

            self.restart_count += 1;
            let backoff = Duration::from_secs(self.current_backoff_secs);
            on_event(SupervisorEvent::Restarting {
                attempt: self.restart_count,
                backoff,
            });
            std::thread::sleep(backoff);
            self.current_backoff_secs =
                (self.current_backoff_secs.saturating_mul(2)).min(self.config.max_backoff_secs);
        }
    }

    fn spawn(&self) -> Result<Child, String> {
        Command::new(&self.config.vendor_binary)
            .args(&self.config.vendor_args)
            .stdin(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {}", self.config.vendor_binary, e))
    }

    /// Poll the child until it exits, or kill it once the tick timeout elapses.
    fn wait_for(&self, child: &mut Child) -> Result<RunOutcome, String> {
        let deadline = if self.config.tick_timeout_secs == 0 {
            None
        } else {
            Some(Instant::now() + Duration::from_secs(self.config.tick_timeout_secs))
        };

        loop {
            match child
                .try_wait()
                .map_err(|e| format!("failed to poll child: {}", e))?
            {
                Some(status) if status.success() => return Ok(RunOutcome::Success),
                Some(status) => {
                    return Ok(RunOutcome::Failed {
                        code: status.code(),
                    })
                }
                None => {}
            }

            if let Some(deadline) = deadline {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Ok(RunOutcome::TimedOut);
                }
            }

            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Config that runs a shell snippet instead of the real vendor binary, with
    /// no backoff so tests don't sleep.
    fn sh_config(script: &str) -> SupervisorConfig {
        SupervisorConfig {
            max_restarts: 2,
            initial_backoff_secs: 0,
            max_backoff_secs: 0,
            tick_timeout_secs: 10,
            memory_limit_bytes: None,
            vendor_binary: "sh".to_string(),
            vendor_args: vec!["-c".to_string(), script.to_string()],
        }
    }

    fn run_collecting(
        config: SupervisorConfig,
    ) -> (Result<SupervisorOutcome, String>, Vec<SupervisorEvent>) {
        let mut events = Vec::new();
        let mut sup = Supervisor::new(config);
        let result = sup.run(|e| events.push(e));
        (result, events)
    }

    #[test]
    fn successful_vendor_run_completes_without_restarting() {
        let (result, events) = run_collecting(sh_config("exit 0"));
        assert_eq!(result.unwrap(), SupervisorOutcome::Completed);
        assert!(!events
            .iter()
            .any(|e| matches!(e, SupervisorEvent::Restarting { .. })));
    }

    #[test]
    fn failing_vendor_exhausts_restart_budget() {
        let (result, events) = run_collecting(sh_config("exit 3"));
        assert_eq!(
            result.unwrap(),
            SupervisorOutcome::RestartsExhausted { restarts: 2 }
        );

        // Initial attempt plus one per restart.
        let starts = events
            .iter()
            .filter(|e| matches!(e, SupervisorEvent::Started { .. }))
            .count();
        assert_eq!(starts, 3);
        assert!(events
            .iter()
            .any(|e| matches!(e, SupervisorEvent::GaveUp { restarts: 2 })));
        assert!(events.iter().any(|e| {
            matches!(
                e,
                SupervisorEvent::Exited {
                    outcome: RunOutcome::Failed { code: Some(3) },
                    ..
                }
            )
        }));
    }

    #[test]
    fn vendor_that_recovers_stops_restarting() {
        // Fails once, then succeeds, using a marker file to carry state across runs.
        let marker = std::env::temp_dir().join("forge-supervisor-recover-test");
        let _ = std::fs::remove_file(&marker);
        let script = format!(
            "if [ -f {m} ]; then exit 0; else touch {m}; exit 1; fi",
            m = marker.display()
        );
        let (result, events) = run_collecting(sh_config(&script));
        assert_eq!(result.unwrap(), SupervisorOutcome::Completed);
        let restarts = events
            .iter()
            .filter(|e| matches!(e, SupervisorEvent::Restarting { .. }))
            .count();
        assert_eq!(restarts, 1);
        let _ = std::fs::remove_file(&marker);
    }

    #[test]
    fn hanging_vendor_is_killed_at_the_tick_timeout() {
        let mut config = sh_config("sleep 30");
        config.tick_timeout_secs = 1;
        config.max_restarts = 0;
        let started = Instant::now();
        let (result, events) = run_collecting(config);
        assert_eq!(
            result.unwrap(),
            SupervisorOutcome::RestartsExhausted { restarts: 0 }
        );
        assert!(events.iter().any(|e| {
            matches!(
                e,
                SupervisorEvent::Exited {
                    outcome: RunOutcome::TimedOut,
                    ..
                }
            )
        }));
        // Killed at the timeout rather than running the full 30s.
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn backoff_doubles_and_stops_at_the_cap() {
        let mut config = sh_config("exit 1");
        config.initial_backoff_secs = 1;
        config.max_backoff_secs = 2;
        config.max_restarts = 3;

        let mut sup = Supervisor::new(config);
        // Drive the backoff schedule directly to avoid sleeping through a real run.
        let mut seen = vec![sup.current_backoff_secs];
        for _ in 0..3 {
            sup.current_backoff_secs =
                (sup.current_backoff_secs.saturating_mul(2)).min(sup.config.max_backoff_secs);
            seen.push(sup.current_backoff_secs);
        }
        assert_eq!(seen, vec![1, 2, 2, 2]);
    }

    #[test]
    fn missing_vendor_binary_is_an_error() {
        let config = sh_config("exit 0");
        let config = SupervisorConfig {
            vendor_binary: "forge-no-such-binary-xyz".to_string(),
            ..config
        };
        let (result, _) = run_collecting(config);
        assert!(result.unwrap_err().contains("failed to spawn"));
    }
}
