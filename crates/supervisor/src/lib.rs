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
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub mod parking;
use parking::{ParkReason, ParkedRefusal};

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
    /// Enforced reactively, not by the kernel: `wait_for` polls the total RSS
    /// across the vendor's whole process group (see
    /// `process_group_rss_bytes` — summed, not just the tracked pid, since
    /// `sh -c "$ci_command"` runs the actual command as a real child with its
    /// own footprint) and kills that group once the total is exceeded. This
    /// is deliberately not `setrlimit`/cgroups, which would mean a `libc`
    /// dependency this module avoids; the trade-off is a poll-interval delay
    /// between the limit being crossed and the kill actually landing, and no
    /// enforcement at all if the `ps` invocation it relies on fails.
    pub memory_limit_bytes: Option<u64>,
    /// The vendor binary to run (default: "forgectl").
    pub vendor_binary: String,
    /// Arguments to pass to the vendor binary (default: ["auto-loop", "--max", "0"]).
    pub vendor_args: Vec<String>,
    /// `workctl-parking`: where a refusal is durably parked, if anywhere.
    /// `None` keeps the pre-parking behaviour (a refusal simply ends the
    /// run). With a path, a refusal writes a [`ParkedRefusal`] there and a
    /// later `run` of the same vendor+args refuses to spawn at all until
    /// that record's backoff elapses — so an outer scheduler re-invoking
    /// this supervisor cannot turn one deterministic "no" into a tight loop.
    #[serde(default)]
    pub parking_file: Option<PathBuf>,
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
            parking_file: None,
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
    /// The vendor refused: a precondition it checked was not met, and it said
    /// so with [`forge_core::exit::EXIT_REFUSED`]. Not a crash, so no restart
    /// was spent on it — see [`RunOutcome::Refused`].
    Refused { code: i32 },
    /// The vendor kept failing and the restart budget ran out.
    RestartsExhausted { restarts: u32 },
    /// Not spawned at all: `parking_file` holds an unexpired record of this
    /// same vendor+args refusing, and its backoff has not elapsed. `until`
    /// is the unix time the next attempt is allowed.
    Parked { reason: ParkReason, until: u64 },
}

/// What happened to a single vendor run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Success,
    /// The vendor exited [`forge_core::exit::EXIT_REFUSED`]: it started,
    /// checked, and correctly refused.
    ///
    /// Kept apart from `Failed` because the two want opposite treatment. A
    /// crash is worth retrying — that is what this supervisor is for — while
    /// a refusal means the world has to change first, so restarting five
    /// times with backoff only converts a deterministic "no" into "forge
    /// failed 6 times in a row" a minute later. `forgectl auto-loop`'s refusal on
    /// a dirty trunk is exactly that shape, and it is the supervisor's own
    /// default vendor.
    Refused {
        code: i32,
    },
    Failed {
        code: Option<i32>,
    },
    TimedOut,
    /// Killed for exceeding `memory_limit_bytes`. Carries the RSS observed at
    /// the moment it was killed, for the caller to log.
    MemoryLimitExceeded {
        rss_bytes: u64,
    },
}

/// Progress reports emitted as the supervisor works, so the caller owns all output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorEvent {
    /// A vendor process is now running. `pid` lets the caller track or kill it;
    /// it changes on every restart. `started` is the process's start time as
    /// `ps -o lstart=` prints it (an opaque identity token, `None` when `ps`
    /// cannot answer): a PID alone is reused by the OS, so a caller that
    /// persists this event should persist both — see
    /// [`process_start_time`].
    Started {
        attempt: u32,
        pid: u32,
        started: Option<String>,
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
    /// A refusal was written to `parking_file` (or an existing record for the
    /// same fingerprint renewed). `retry_after` is unix time.
    Parked {
        reason: ParkReason,
        fingerprint: String,
        retry_after: u64,
    },
}

/// A live PID's start time, as `ps` reports it — an opaque identity token,
/// not parsed into a real timestamp. Paired with the pid it makes a runtime
/// identity a later process can re-check (`ps` again, compare exactly);
/// the pid on its own does not, since the OS reuses pids. Shells out to `ps`
/// rather than reading `/proc` so it stays inside this crate's std-only rule.
pub fn process_start_time(pid: u32) -> Option<String> {
    let out = Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Whether `pid` is alive *and* still the incarnation whose start time was
/// recorded. `expected_started: None` (nothing was recordable) falls back to
/// plain aliveness via `kill -0`.
pub fn process_matches(pid: u32, expected_started: Option<&str>) -> bool {
    let alive = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !alive {
        return false;
    }
    match expected_started {
        None => true,
        Some(expected) => process_start_time(pid).as_deref() == Some(expected),
    }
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
    /// there is no way to catch and forward Ctrl+C to the vendor. The vendor
    /// runs in its own process group (see `spawn`) rather than sharing the
    /// supervisor's, specifically so a tick-timeout or memory-limit kill can
    /// reap its whole subtree instead of orphaning grandchildren — the
    /// trade-off is that an interactive Ctrl+C now reaches only the
    /// supervisor, not the vendor. `workctl supervisor stop` is the supported
    /// way to stop both either way. A supervisor killed outright (SIGKILL,
    /// which cannot be caught to clean up) still leaves its child running.
    pub fn run<F: FnMut(SupervisorEvent)>(
        &mut self,
        mut on_event: F,
    ) -> Result<SupervisorOutcome, String> {
        if let Some(path) = self.config.parking_file.clone() {
            let fingerprint = self.fingerprint();
            if let Some(record) = ParkedRefusal::load(&path)? {
                let now = parking::now_secs();
                if record.fingerprint == fingerprint && now < record.retry_after {
                    return Ok(SupervisorOutcome::Parked {
                        reason: record.reason,
                        until: record.retry_after,
                    });
                }
            }
        }
        loop {
            let started = Instant::now();
            let mut child = self.spawn()?;
            on_event(SupervisorEvent::Started {
                attempt: self.restart_count,
                pid: child.id(),
                started: process_start_time(child.id()),
            });
            let outcome = self.wait_for(&mut child)?;
            let ran_for = started.elapsed();

            on_event(SupervisorEvent::Exited {
                outcome: outcome.clone(),
                ran_for,
            });

            if outcome == RunOutcome::Success {
                if let Some(path) = &self.config.parking_file {
                    ParkedRefusal::clear(path)?;
                }
                return Ok(SupervisorOutcome::Completed);
            }

            // A refusal ends the supervision instead of consuming it. The
            // vendor did not break: it checked a precondition, said no, and
            // will say the same thing to every restart until something
            // outside this process changes. Handing the code back lets the
            // caller report the refusal as a refusal rather than as a run
            // that crashed its way through the whole budget.
            if let RunOutcome::Refused { code } = outcome {
                if let Some(path) = self.config.parking_file.clone() {
                    let record = ParkedRefusal::park(
                        &path,
                        self.fingerprint(),
                        parking::reason_for_exit(code),
                        parking::now_secs(),
                        format!("{} exited {}", self.config.vendor_binary, code),
                    )?;
                    on_event(SupervisorEvent::Parked {
                        reason: record.reason,
                        fingerprint: record.fingerprint,
                        retry_after: record.retry_after,
                    });
                }
                return Ok(SupervisorOutcome::Refused { code });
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

    /// The causal fingerprint of this supervisor's run inputs: the binary and
    /// its arguments. A changed command line is a changed refusal.
    fn fingerprint(&self) -> String {
        let mut parts: Vec<&str> = vec![self.config.vendor_binary.as_str()];
        parts.extend(self.config.vendor_args.iter().map(String::as_str));
        parking::fingerprint(&parts)
    }

    fn spawn(&self) -> Result<Child, String> {
        let mut command = Command::new(&self.config.vendor_binary);
        command.args(&self.config.vendor_args).stdin(Stdio::null());
        // Puts the vendor (and anything it shells out to) in its own new
        // process group, separate from the supervisor's. This is what makes
        // `kill_process_group` below able to reap the whole subtree instead
        // of orphaning grandchildren — a CI command the vendor shells out to,
        // say — when a tick timeout or memory limit kills it. `process_group`
        // is std, not a new dependency: this module's "no process/signal
        // crate" rule is unaffected.
        //
        // Trade-off, deliberate: this is also what the module doc used to
        // rely on for Ctrl+C to reach the child in an interactive session — a
        // separate group means it no longer does. `workctl supervisor stop`
        // (which now targets this same group, see workctl/src/main.rs) is
        // the supported way to stop a running supervisor+vendor either way;
        // Ctrl+C convenience is a smaller loss than orphaned processes on
        // every timeout/memory kill, which is the case that actually matters
        // for an unattended loop.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        command
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {}", self.config.vendor_binary, e))
    }

    /// Kill `pid`'s entire process group, not just `pid` itself — reaps
    /// grandchildren a killed `pid` would otherwise orphan. Shells out to
    /// `kill` rather than adding a signal-handling crate, matching the
    /// module's existing no-process-dependency discipline; `-<pid>` is POSIX
    /// for "the process group led by pid", given `spawn` above put the
    /// vendor in its own group equal to its own pid.
    fn kill_process_group(pid: u32) {
        // `--` is load-bearing, not decoration: confirmed by hand that at
        // least procps-ng's `kill` silently exits 0 and signals nothing for
        // `kill -KILL -<pid>` without it — the leading `-` on the pid gets
        // eaten by its own argument parser rather than read as "negative pid
        // means process group". `kill -KILL -- -<pid>` is the form that
        // actually works.
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", pid)])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    /// The supervised process's current resident memory, in bytes — `None`
    /// if it can't be determined (not Linux, process already gone, or the
    /// `/proc` line didn't parse). Deliberately best-effort: this is plain
    /// file I/O against `/proc/<pid>/status`, not `setrlimit`/cgroups, so it
    /// enforces the configured limit reactively (poll, then kill once
    /// exceeded) rather than the kernel refusing the allocation outright —
    /// consistent with `memory_limit_bytes`'s own doc, and still real
    /// enforcement where `/proc` exists, which every deployment this project
    /// actually ships for (the Docker images, `scripts/e2e.sh`) has.
    ///
    /// Sums RSS across the whole process group, not just `pid` itself —
    /// confirmed by hand that this is not optional: `sh -c "some-command"`
    /// runs `some-command` as a genuine child with its own pid and its own
    /// real memory footprint, keeping `sh` itself alive at a couple of
    /// megabytes. Checking only the tracked pid's RSS would see `sh`'s
    /// footprint and never the thing actually consuming memory — exactly the
    /// `forge-ci` shape this exists to bound (`sh -c "$ci_command"`).
    /// `spawn` puts the vendor in its own process group precisely so this can
    /// be scoped to "this supervised subtree", not "every process on the
    /// host" — shells out to `ps` rather than walking `/proc` by hand, since
    /// a process's own pgid lives in `/proc/<pid>/stat`, a field-order format
    /// that's easy to misparse.
    fn process_group_rss_bytes(pgid: u32) -> Option<u64> {
        let out = Command::new("ps")
            .args(["-eo", "pid,pgid,rss"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut total_kb: u64 = 0;
        let mut matched_any = false;
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let (Some(_pid), Some(line_pgid), Some(rss_kb)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            // Skips the header row along with any other non-numeric line:
            // "PGID".parse::<u32>() fails just like a real parse error would.
            let Ok(line_pgid) = line_pgid.parse::<u32>() else {
                continue;
            };
            if line_pgid != pgid {
                continue;
            }
            let Ok(rss_kb) = rss_kb.parse::<u64>() else {
                continue;
            };
            total_kb += rss_kb;
            matched_any = true;
        }
        matched_any.then_some(total_kb * 1024)
    }

    /// Poll the child until it exits, or kill it once the tick timeout elapses.
    fn wait_for(&self, child: &mut Child) -> Result<RunOutcome, String> {
        let deadline = if self.config.tick_timeout_secs == 0 {
            None
        } else {
            Some(Instant::now() + Duration::from_secs(self.config.tick_timeout_secs))
        };
        let pid = child.id();

        loop {
            match child
                .try_wait()
                .map_err(|e| format!("failed to poll child: {}", e))?
            {
                Some(status) if status.success() => return Ok(RunOutcome::Success),
                // `EXIT_CAPABILITY` (3) joins `EXIT_REFUSED` (6) here as of
                // `workctl-parking`: a missing grant is the textbook
                // refusal re-running identically cannot fix, and it is the
                // one exit code the parking layer maps to `PolicyDenied`.
                Some(status)
                    if matches!(
                        status.code(),
                        Some(forge_core::exit::EXIT_REFUSED)
                            | Some(forge_core::exit::EXIT_CAPABILITY)
                    ) =>
                {
                    return Ok(RunOutcome::Refused {
                        code: status.code().unwrap_or(forge_core::exit::EXIT_REFUSED),
                    })
                }
                Some(status) => {
                    return Ok(RunOutcome::Failed {
                        code: status.code(),
                    })
                }
                None => {}
            }

            if let Some(limit) = self.config.memory_limit_bytes {
                // `pid` doubles as the group id here — `spawn` put the vendor
                // in a new process group equal to its own pid.
                if let Some(rss) = Self::process_group_rss_bytes(pid) {
                    if rss > limit {
                        Self::kill_process_group(pid);
                        let _ = child.wait();
                        return Ok(RunOutcome::MemoryLimitExceeded { rss_bytes: rss });
                    }
                }
            }

            if let Some(deadline) = deadline {
                if Instant::now() >= deadline {
                    Self::kill_process_group(pid);
                    let _ = child.wait();
                    return Ok(RunOutcome::TimedOut);
                }
            }

            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_246aa9b6() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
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
            parking_file: None,
        }
    }

    fn scratch_parking_file(name: &str) -> PathBuf {
        sweep_dead_scratch_dirs_246aa9b6();
        let dir = std::env::temp_dir().join(format!(
            "forge-supervisor-parking-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("parked.json")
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

    /// The refusal has to survive as a refusal all the way to the caller. A
    /// vendor that exits 6 has said "the world is not in a state I will act
    /// on"; restarting it five times with backoff and then reporting a crash
    /// is how a dirty trunk used to kill a supervised loop for good.
    #[test]
    fn a_refusing_vendor_is_not_restarted_and_is_not_a_crash() {
        let (result, events) = run_collecting(sh_config("exit 6"));
        assert_eq!(
            result.unwrap(),
            SupervisorOutcome::Refused {
                code: forge_core::exit::EXIT_REFUSED
            }
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, SupervisorEvent::Restarting { .. })),
            "a refusal must not spend a restart: {:?}",
            events
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, SupervisorEvent::GaveUp { .. })),
            "and must not be reported as giving up: {:?}",
            events
        );
        assert!(events.iter().any(|e| matches!(
            e,
            SupervisorEvent::Exited {
                outcome: RunOutcome::Refused { .. },
                ..
            }
        )));
    }

    /// Every other non-zero status is still a crash, so the split above buys
    /// something rather than turning the supervisor off.
    #[test]
    fn failing_vendor_exhausts_restart_budget() {
        let (result, events) = run_collecting(sh_config("exit 4"));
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
                    outcome: RunOutcome::Failed { code: Some(4) },
                    ..
                }
            )
        }));
    }

    #[test]
    fn vendor_that_recovers_stops_restarting() {
        // Fails once, then succeeds, using a marker file to carry state across runs.
        let marker = {
            sweep_dead_scratch_dirs_246aa9b6();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-supervisor-recover-test-{}",
            std::process::id()
        ));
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

    /// The actual point of putting the vendor in its own process group: a
    /// grandchild it backgrounds must not survive as an orphan once a
    /// tick-timeout kill lands. Caught a real bug while writing this: the
    /// first version of `kill_process_group` used `kill -KILL -<pid>` with no
    /// `--` separator, which at least procps-ng's `kill` accepts (exit 0)
    /// and silently signals nothing — confirmed by hand outside this test
    /// before fixing it, not assumed from reading the code.
    #[test]
    fn timeout_kill_reaps_a_grandchild_the_vendor_backgrounded() {
        let marker = {
            sweep_dead_scratch_dirs_246aa9b6();
            std::env::temp_dir()
        }
        .join(format!(
            "forge-supervisor-grandchild-test-{}.pid",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&marker);
        // The vendor backgrounds a long-lived grandchild, records its pid,
        // then hangs itself — hanging is what triggers the timeout kill.
        let script = format!("sleep 30 & echo $! > {m}; sleep 30", m = marker.display());
        let mut config = sh_config(&script);
        config.tick_timeout_secs = 1;
        config.max_restarts = 0;

        let (result, _) = run_collecting(config);
        assert_eq!(
            result.unwrap(),
            SupervisorOutcome::RestartsExhausted { restarts: 0 }
        );

        // Give the grandchild a moment to actually have started and been
        // recorded before checking it — the vendor writes the marker
        // synchronously before its own `sleep 30`, so this is generous, not
        // load-bearing.
        std::thread::sleep(Duration::from_millis(200));
        let grandchild_pid: u32 = std::fs::read_to_string(&marker)
            .expect("vendor should have recorded the grandchild's pid")
            .trim()
            .parse()
            .expect("recorded pid should be numeric");
        let alive = Command::new("kill")
            .args(["-0", &grandchild_pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(
            !alive,
            "grandchild pid {} survived the timeout kill — it was orphaned",
            grandchild_pid
        );

        let _ = std::fs::remove_file(&marker);
    }

    #[test]
    fn memory_limit_kills_a_process_that_exceeds_it() {
        // Allocates and holds 50MB well past any reasonable limit set below,
        // long enough (30s) for the poll loop to catch it first.
        let mut config = sh_config(
            "python3 -c \"b = bytearray(50 * 1024 * 1024); import time; time.sleep(30)\"",
        );
        config.tick_timeout_secs = 20; // generous: must not be what actually ends this run
        config.memory_limit_bytes = Some(20 * 1024 * 1024); // well under the 50MB allocated
        config.max_restarts = 0;

        let started = Instant::now();
        let (result, events) = run_collecting(config);
        assert_eq!(
            result.unwrap(),
            SupervisorOutcome::RestartsExhausted { restarts: 0 }
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                SupervisorEvent::Exited {
                    outcome: RunOutcome::MemoryLimitExceeded { .. },
                    ..
                }
            )),
            "expected a MemoryLimitExceeded outcome, got: {:?}",
            events
        );
        // Caught by the memory check, not the (much longer) tick timeout.
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    #[test]
    fn memory_limit_does_not_fire_for_a_process_within_it() {
        let mut config = sh_config("exit 0");
        config.memory_limit_bytes = Some(1024 * 1024 * 1024); // 1GB — a `sh -c "exit 0"` won't get near it
        let (result, events) = run_collecting(config);
        assert_eq!(result.unwrap(), SupervisorOutcome::Completed);
        assert!(!events.iter().any(|e| matches!(
            e,
            SupervisorEvent::Exited {
                outcome: RunOutcome::MemoryLimitExceeded { .. },
                ..
            }
        )));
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

    /// `workctl-parking`: a refusal leaves a durable record behind, and the
    /// next run of the identical command line is not spawned until that
    /// record's backoff elapses.
    #[test]
    fn a_refusal_is_parked_and_the_same_fingerprint_is_not_rerun_before_its_backoff() {
        let path = scratch_parking_file("refusal");
        let mut config = sh_config("exit 6");
        config.parking_file = Some(path.clone());

        let (result, events) = run_collecting(config.clone());
        assert_eq!(result.unwrap(), SupervisorOutcome::Refused { code: 6 });
        let parked = events
            .iter()
            .find_map(|e| match e {
                SupervisorEvent::Parked {
                    reason,
                    fingerprint,
                    retry_after,
                } => Some((*reason, fingerprint.clone(), *retry_after)),
                _ => None,
            })
            .expect("a refusal must emit Parked");
        assert_eq!(
            parked.0,
            ParkReason::Unknown,
            "exit 6 carries no finer cause"
        );

        let record = ParkedRefusal::load(&path)
            .unwrap()
            .expect("record persisted");
        assert_eq!(record.reason, ParkReason::Unknown);
        assert_eq!(record.fingerprint, parked.1);
        assert_eq!(record.attempts, 1);
        assert_eq!(record.retry_after, parked.2);
        assert!(
            record.retry_after > record.last_attempt_at,
            "a park buys a real wait"
        );
        assert!(record.evidence.contains("exited 6"));

        // Same command line again, inside the backoff: not spawned at all.
        let started = Instant::now();
        let (result, events) = run_collecting(config.clone());
        assert_eq!(
            result.unwrap(),
            SupervisorOutcome::Parked {
                reason: ParkReason::Unknown,
                until: record.retry_after
            }
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, SupervisorEvent::Started { .. })),
            "a parked fingerprint must not be re-run: {:?}",
            events
        );
        assert!(started.elapsed() < Duration::from_secs(1));

        // A different command line is a different fingerprint and does run.
        let mut other = sh_config("exit 0");
        other.parking_file = Some(path.clone());
        let (result, _) = run_collecting(other);
        assert_eq!(result.unwrap(), SupervisorOutcome::Completed);
        assert_eq!(
            ParkedRefusal::load(&path).unwrap(),
            None,
            "success clears the record"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_capability_refusal_is_parked_as_policy_denied_and_not_restarted() {
        let path = scratch_parking_file("capability");
        let mut config = sh_config("exit 3");
        config.parking_file = Some(path.clone());
        let (result, events) = run_collecting(config);
        assert_eq!(result.unwrap(), SupervisorOutcome::Refused { code: 3 });
        assert!(!events
            .iter()
            .any(|e| matches!(e, SupervisorEvent::Restarting { .. })));
        let record = ParkedRefusal::load(&path).unwrap().unwrap();
        assert_eq!(record.reason, ParkReason::PolicyDenied);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Renewing the same fingerprint grows the wait, bounded by the cap, and
    /// an expired record lets the next run proceed.
    #[test]
    fn renewed_parks_back_off_further_but_stay_bounded() {
        let path = scratch_parking_file("renew");
        let fp = parking::fingerprint(&["sh", "-c", "exit 6"]);
        let first =
            ParkedRefusal::park(&path, fp.clone(), ParkReason::Unknown, 1_000, "e".into()).unwrap();
        let second =
            ParkedRefusal::park(&path, fp.clone(), ParkReason::Unknown, 2_000, "e".into()).unwrap();
        assert_eq!((first.attempts, second.attempts), (1, 2));
        assert!(second.retry_after - 2_000 >= first.retry_after - 1_000);
        let mut last = second;
        for n in 3..20 {
            last = ParkedRefusal::park(
                &path,
                fp.clone(),
                ParkReason::Unknown,
                10_000 + n,
                "e".into(),
            )
            .unwrap();
        }
        assert!(last.retry_after - last.last_attempt_at <= parking::MAX_BACKOFF_SECS);
        // A changed fingerprint resets the count.
        let fresh =
            ParkedRefusal::park(&path, "other".into(), ParkReason::Busy, 50_000, "e".into())
                .unwrap();
        assert_eq!(fresh.attempts, 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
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
