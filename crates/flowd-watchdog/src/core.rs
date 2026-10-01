//! The watchdog state machine, independent of any socket: a registry, a
//! runtime, a clock and the authorization token.
//!
//! ```text
//! Arm      → Armed(lease_until = max_deadline)
//! Renew    → Renewed            (token ok, lease_until ≤ max_deadline, entry Armed)
//!          | Refused(reason)    (otherwise; the horizon never moves)
//! tick     : Armed & now ≥ lease_until → Expired (detected)
//! enforce  : stop(grace) → kill → remove → confirm absent within budget
//!            → Terminated | Degraded (executor degraded, entry kept)
//! Disarm   : confirmed → Disarmed; unconfirmed → probe, enforce if present
//! ```
//!
//! The watchdog never extends a lease by itself: only a `Renew` carrying
//! the token moves `lease_until`, and only within `max_deadline`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::protocol::{Request, Response};
use crate::registry::{Entry, EntryStatus, Registry, StatusReport};
use crate::runtime::{Presence, Runtime};

/// Enforcement budgets. Production: 5 s grace, 5 s confirm, 250 ms poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timings {
    pub grace: Duration,
    pub confirm: Duration,
    pub poll: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Timings {
            grace: Duration::from_secs(5),
            confirm: Duration::from_secs(5),
            poll: Duration::from_millis(250),
        }
    }
}

impl Timings {
    /// Budgets for tests with a fake runtime.
    pub fn instant() -> Self {
        Timings {
            grace: Duration::from_millis(0),
            confirm: Duration::from_millis(50),
            poll: Duration::from_millis(5),
        }
    }
}

/// How long settled entries stay listed (seconds) before pruning.
const SETTLED_RETENTION_SECS: u64 = 24 * 3600;

pub struct Core {
    registry: Mutex<Registry>,
    runtime: Arc<dyn Runtime>,
    /// Milliseconds since the epoch.
    clock_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    token: String,
    timings: Timings,
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Core")
            .field("registry", &self.registry)
            .field("timings", &self.timings)
            .finish_non_exhaustive()
    }
}

impl Core {
    pub fn new(
        registry: Registry,
        runtime: Arc<dyn Runtime>,
        token: String,
        timings: Timings,
    ) -> Self {
        Core {
            registry: Mutex::new(registry),
            runtime,
            clock_ms: Arc::new(crate::now_millis),
            token,
            timings,
        }
    }

    /// Inject a millisecond clock (tests).
    pub fn with_clock_ms(mut self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        self.clock_ms = clock;
        self
    }

    pub fn timings(&self) -> Timings {
        self.timings
    }

    fn now_ms(&self) -> u64 {
        (self.clock_ms)()
    }

    fn now_secs(&self) -> u64 {
        self.now_ms() / 1000
    }

    pub fn report(&self) -> StatusReport {
        self.registry.lock().unwrap().report()
    }

    pub fn entry(&self, attempt_id: &str) -> Option<Entry> {
        self.registry.lock().unwrap().get(attempt_id).cloned()
    }

    /// Serve one request.
    pub fn handle(&self, request: Request) -> Response {
        match request {
            Request::Arm {
                attempt_id,
                runtime_name,
                runtime_identity,
                max_deadline,
            } => self.arm(attempt_id, runtime_name, runtime_identity, max_deadline),
            Request::Renew {
                attempt_id,
                lease_until,
                token,
                runtime_identity,
            } => self.renew(&attempt_id, lease_until, &token, runtime_identity),
            Request::Disarm {
                attempt_id,
                termination_confirmed,
            } => self.disarm(&attempt_id, termination_confirmed),
            Request::Status => Response::Status(self.report()),
        }
    }

    fn arm(
        &self,
        attempt_id: String,
        runtime_name: String,
        runtime_identity: Option<String>,
        max_deadline: u64,
    ) -> Response {
        if attempt_id.is_empty() || runtime_name.is_empty() {
            return Response::Refused {
                reason: "arm needs a non-empty attempt_id and runtime_name".into(),
            };
        }
        let mut registry = self.registry.lock().unwrap();
        if let Some(existing) = registry.get(&attempt_id) {
            // Idempotent for the same horizon; the horizon itself never moves.
            if existing.status == EntryStatus::Armed && existing.max_deadline == max_deadline {
                return Response::Armed {
                    lease_until: existing.lease_until,
                };
            }
            return Response::Refused {
                reason: format!(
                    "attempt {attempt_id} is already registered ({}, max_deadline {})",
                    existing.status.as_str(),
                    existing.max_deadline
                ),
            };
        }
        let entry = Entry {
            attempt_id,
            runtime_name,
            runtime_identity,
            max_deadline,
            lease_until: max_deadline,
            armed_at: self.now_secs(),
            status: EntryStatus::Armed,
            detected_at_ms: None,
            confirmed_at_ms: None,
            detect_ms: None,
            confirm_ms: None,
            outcome: None,
        };
        match registry.put(entry) {
            Ok(()) => Response::Armed {
                lease_until: max_deadline,
            },
            Err(message) => Response::Error { message },
        }
    }

    fn token_matches(&self, offered: &str) -> bool {
        let a = self.token.as_bytes();
        let b = offered.as_bytes();
        if a.len() != b.len() || a.is_empty() {
            return false;
        }
        a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
    }

    fn renew(
        &self,
        attempt_id: &str,
        lease_until: u64,
        token: &str,
        runtime_identity: Option<String>,
    ) -> Response {
        if !self.token_matches(token) {
            return Response::Refused {
                reason: "renewal requires the authority's token".into(),
            };
        }
        let mut registry = self.registry.lock().unwrap();
        let Some(existing) = registry.get(attempt_id) else {
            return Response::Refused {
                reason: format!("attempt {attempt_id} is not armed"),
            };
        };
        if existing.status != EntryStatus::Armed {
            return Response::Refused {
                reason: format!(
                    "attempt {attempt_id} is {}; its lease cannot be renewed",
                    existing.status.as_str()
                ),
            };
        }
        if lease_until > existing.max_deadline {
            return Response::Refused {
                reason: format!(
                    "lease_until {lease_until} is beyond the admitted horizon {}",
                    existing.max_deadline
                ),
            };
        }
        match registry.update(attempt_id, |e| {
            e.lease_until = lease_until;
            if runtime_identity.is_some() {
                e.runtime_identity = runtime_identity;
            }
        }) {
            Ok(_) => Response::Renewed { lease_until },
            Err(message) => Response::Error { message },
        }
    }

    fn disarm(&self, attempt_id: &str, termination_confirmed: bool) -> Response {
        let entry = {
            let registry = self.registry.lock().unwrap();
            match registry.get(attempt_id) {
                Some(e) => e.clone(),
                None => {
                    return Response::Disarmed {
                        termination_confirmed,
                    }
                }
            }
        };
        if !entry.status.is_live() {
            return Response::Disarmed {
                termination_confirmed: entry.status == EntryStatus::Terminated
                    || entry.status == EntryStatus::Disarmed,
            };
        }
        if termination_confirmed {
            let now_ms = self.now_ms();
            let result = self.registry.lock().unwrap().update(attempt_id, |e| {
                e.status = EntryStatus::Disarmed;
                e.confirmed_at_ms = Some(now_ms);
                e.outcome = Some("disarmed by flowd with termination confirmed".into());
            });
            return match result {
                Ok(_) => Response::Disarmed {
                    termination_confirmed: true,
                },
                Err(message) => Response::Error { message },
            };
        }
        // Unconfirmed: the watchdog establishes the fact itself.
        match self.runtime.probe(&entry) {
            Presence::Absent => {
                let now_ms = self.now_ms();
                let _ = self.registry.lock().unwrap().update(attempt_id, |e| {
                    e.status = EntryStatus::Disarmed;
                    e.confirmed_at_ms = Some(now_ms);
                    e.outcome = Some("disarmed; watchdog confirmed the runtime absent".into());
                });
                Response::Disarmed {
                    termination_confirmed: true,
                }
            }
            Presence::Present | Presence::Undeterminable => {
                let now_ms = self.now_ms();
                let _ = self.registry.lock().unwrap().update(attempt_id, |e| {
                    e.status = EntryStatus::Expired;
                    e.lease_until = now_ms / 1000;
                    e.detected_at_ms = Some(now_ms);
                    e.detect_ms = Some(0);
                });
                let confirmed = self.enforce(attempt_id) == Some(EntryStatus::Terminated);
                Response::Disarmed {
                    termination_confirmed: confirmed,
                }
            }
        }
    }

    /// One detection pass: every `Armed` entry past its lease becomes
    /// `Expired` (detection time recorded), every `Degraded` one is
    /// re-probed. Returns the attempt ids that now need [`Core::enforce`].
    pub fn tick(&self) -> Vec<String> {
        let now_ms = self.now_ms();
        let mut registry = self.registry.lock().unwrap();
        let snapshot: Vec<Entry> = registry.entries().cloned().collect();
        let mut due = Vec::new();
        for entry in snapshot {
            match entry.status {
                EntryStatus::Armed if now_ms >= entry.lease_until.saturating_mul(1000) => {
                    let detect_ms = now_ms.saturating_sub(entry.lease_until.saturating_mul(1000));
                    let _ = registry.update(&entry.attempt_id, |e| {
                        e.status = EntryStatus::Expired;
                        e.detected_at_ms = Some(now_ms);
                        e.detect_ms = Some(detect_ms);
                    });
                    due.push(entry.attempt_id);
                }
                EntryStatus::Expired => {
                    // Left over from a crash mid-enforcement.
                    due.push(entry.attempt_id);
                }
                EntryStatus::Degraded if self.runtime.probe(&entry) == Presence::Absent => {
                    let _ = registry.update(&entry.attempt_id, |e| {
                        e.status = EntryStatus::Terminated;
                        e.confirmed_at_ms = Some(now_ms);
                        e.confirm_ms = e.detected_at_ms.map(|d| now_ms.saturating_sub(d));
                        e.outcome = Some("absence confirmed on a later probe".into());
                    });
                }
                _ => {}
            }
        }
        let _ = registry.prune(now_ms / 1000, SETTLED_RETENTION_SECS);
        due
    }

    /// Terminate one expired attempt: graceful stop, force kill, remove,
    /// then confirm absence within the confirm budget. Blocks for up to
    /// grace + confirm. Returns the resulting status (`None` if the entry
    /// vanished or is not expired).
    pub fn enforce(&self, attempt_id: &str) -> Option<EntryStatus> {
        let entry = self.entry(attempt_id)?;
        if entry.status != EntryStatus::Expired {
            return Some(entry.status);
        }
        let started = Instant::now();
        self.runtime.stop(&entry, self.timings.grace);
        self.runtime.kill(&entry);
        self.runtime.remove(&entry);
        let mut last = self.runtime.probe(&entry);
        while last != Presence::Absent
            && started.elapsed() < self.timings.grace + self.timings.confirm
        {
            std::thread::sleep(self.timings.poll);
            if last == Presence::Present {
                self.runtime.remove(&entry);
            }
            last = self.runtime.probe(&entry);
        }
        let now_ms = self.now_ms();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let status = if last == Presence::Absent {
            EntryStatus::Terminated
        } else {
            EntryStatus::Degraded
        };
        let _ = self.registry.lock().unwrap().update(attempt_id, |e| {
            e.status = status;
            if status == EntryStatus::Terminated {
                e.confirmed_at_ms = Some(now_ms);
                e.confirm_ms = Some(elapsed_ms);
                e.outcome = Some(format!(
                    "lease expired at {}; stopped, killed and confirmed absent in {elapsed_ms} ms",
                    e.lease_until
                ));
            } else {
                e.outcome = Some(format!(
                    "lease expired at {}; termination requested but absence not confirmed \
                     within {elapsed_ms} ms (runtime {}); executor degraded, capacity retained",
                    e.lease_until,
                    match last {
                        Presence::Present => "still present",
                        _ => "undeterminable",
                    }
                ));
            }
        });
        Some(status)
    }

    /// Startup reconciliation against the runtime, independent of flowd:
    /// every live entry is examined now, expired ones enforced, degraded
    /// ones re-probed. Returns (enforced, still live).
    pub fn reconcile_startup(&self) -> (usize, usize) {
        let due = self.tick();
        let enforced = due.len();
        for id in due {
            let _ = self.enforce(&id);
        }
        let live = self
            .report()
            .entries
            .iter()
            .filter(|e| e.status.is_live())
            .count();
        (enforced, live)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::FakeRuntime;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Rig {
        core: Core,
        runtime: Arc<FakeRuntime>,
        clock: Arc<AtomicU64>,
        _dir: tempfile::TempDir,
    }

    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::open(&dir.path().join("registry.json")).unwrap();
        let runtime = Arc::new(FakeRuntime::new());
        let clock = Arc::new(AtomicU64::new(1_000_000));
        let c = Arc::clone(&clock);
        let core = Core::new(
            registry,
            Arc::clone(&runtime) as Arc<dyn Runtime>,
            "secret".into(),
            Timings::instant(),
        )
        .with_clock_ms(Arc::new(move || c.load(Ordering::SeqCst)));
        Rig {
            core,
            runtime,
            clock,
            _dir: dir,
        }
    }

    fn arm(core: &Core, id: &str, max_deadline: u64) -> Response {
        core.handle(Request::Arm {
            attempt_id: id.into(),
            runtime_name: format!("flowd-i-{id}"),
            runtime_identity: None,
            max_deadline,
        })
    }

    fn renew(core: &Core, id: &str, until: u64, token: &str) -> Response {
        core.handle(Request::Renew {
            attempt_id: id.into(),
            lease_until: until,
            token: token.into(),
            runtime_identity: None,
        })
    }

    #[test]
    fn arm_then_renew_within_and_beyond_the_horizon() {
        let r = rig();
        assert_eq!(
            arm(&r.core, "a", 1500),
            Response::Armed { lease_until: 1500 }
        );
        // Idempotent re-arm with the same horizon; a different one refused.
        assert_eq!(
            arm(&r.core, "a", 1500),
            Response::Armed { lease_until: 1500 }
        );
        assert!(matches!(arm(&r.core, "a", 1600), Response::Refused { .. }));
        // Shorten, extend back, never beyond.
        assert_eq!(
            renew(&r.core, "a", 1200, "secret"),
            Response::Renewed { lease_until: 1200 }
        );
        assert_eq!(
            renew(&r.core, "a", 1500, "secret"),
            Response::Renewed { lease_until: 1500 }
        );
        let Response::Refused { reason } = renew(&r.core, "a", 1501, "secret") else {
            panic!("beyond horizon must be refused");
        };
        assert!(reason.contains("beyond the admitted horizon"));
        assert_eq!(r.core.entry("a").unwrap().max_deadline, 1500);
        assert_eq!(r.core.entry("a").unwrap().lease_until, 1500);
    }

    #[test]
    fn the_workload_has_no_credential_to_renew() {
        let r = rig();
        arm(&r.core, "a", 1500);
        assert!(matches!(
            renew(&r.core, "a", 1400, ""),
            Response::Refused { .. }
        ));
        assert!(matches!(
            renew(&r.core, "a", 1400, "guess"),
            Response::Refused { .. }
        ));
        assert!(matches!(
            renew(&r.core, "nope", 1400, "secret"),
            Response::Refused { .. }
        ));
    }

    #[test]
    fn expiry_detects_stops_kills_removes_and_confirms() {
        let r = rig();
        arm(&r.core, "a", 1500);
        r.runtime.create("a");
        r.clock.store(1_499_999, Ordering::SeqCst);
        assert!(r.core.tick().is_empty(), "not yet expired");
        r.clock.store(1_500_300, Ordering::SeqCst);
        let due = r.core.tick();
        assert_eq!(due, vec!["a".to_string()]);
        let e = r.core.entry("a").unwrap();
        assert_eq!(e.status, EntryStatus::Expired);
        assert_eq!(e.detect_ms, Some(300));
        assert_eq!(r.core.enforce("a"), Some(EntryStatus::Terminated));
        let e = r.core.entry("a").unwrap();
        assert!(e.confirm_ms.is_some());
        assert!(!r.runtime.exists("a"));
        let calls = r.runtime.calls();
        let pos = |verb: &str| {
            calls
                .iter()
                .position(|c| c == &format!("{verb} a"))
                .unwrap()
        };
        assert!(pos("stop") < pos("kill") && pos("kill") < pos("remove"));
        // An expired entry can no longer be renewed, even with the token.
        assert!(matches!(
            renew(&r.core, "a", 1500, "secret"),
            Response::Refused { .. }
        ));
        assert!(!r.core.report().degraded);
    }

    #[test]
    fn unconfirmed_termination_marks_the_executor_degraded_and_keeps_the_entry() {
        let r = rig();
        arm(&r.core, "a", 1500);
        r.runtime.create("a");
        r.runtime.make_stubborn("a");
        r.clock.store(1_500_000, Ordering::SeqCst);
        for id in r.core.tick() {
            assert_eq!(r.core.enforce(&id), Some(EntryStatus::Degraded));
        }
        let report = r.core.report();
        assert!(report.degraded);
        assert_eq!(report.entries[0].status, EntryStatus::Degraded);
        assert!(report.entries[0]
            .outcome
            .as_deref()
            .unwrap()
            .contains("capacity retained"));
        // Survives a restart of the watchdog itself, and clears only once
        // the runtime is confirmed gone.
        let reopened = Registry::open(r.core.registry.lock().unwrap().path()).unwrap();
        assert!(reopened.degraded());
        r.runtime.set_unreachable(true);
        r.core.tick();
        assert!(r.core.report().degraded);
        r.runtime.set_unreachable(false);
        r.runtime.vanish("a");
        r.core.tick();
        assert!(!r.core.report().degraded);
        assert_eq!(r.core.entry("a").unwrap().status, EntryStatus::Terminated);
    }

    #[test]
    fn disarm_without_confirmation_makes_the_watchdog_finish_the_job() {
        let r = rig();
        arm(&r.core, "a", 1500);
        r.runtime.create("a");
        let resp = r.core.handle(Request::Disarm {
            attempt_id: "a".into(),
            termination_confirmed: false,
        });
        assert_eq!(
            resp,
            Response::Disarmed {
                termination_confirmed: true
            }
        );
        assert!(!r.runtime.exists("a"));
        assert_eq!(r.core.entry("a").unwrap().status, EntryStatus::Terminated);
        // Confirmed disarm of a never-created runtime touches nothing.
        arm(&r.core, "b", 1500);
        let before = r.runtime.calls().len();
        r.core.handle(Request::Disarm {
            attempt_id: "b".into(),
            termination_confirmed: true,
        });
        assert_eq!(r.runtime.calls().len(), before);
        assert_eq!(r.core.entry("b").unwrap().status, EntryStatus::Disarmed);
    }

    #[test]
    fn startup_reconciles_the_registry_without_flowd() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.json");
        let runtime = Arc::new(FakeRuntime::new());
        {
            let core = Core::new(
                Registry::open(&path).unwrap(),
                Arc::clone(&runtime) as Arc<dyn Runtime>,
                "t".into(),
                Timings::instant(),
            )
            .with_clock_ms(Arc::new(|| 1_000_000));
            arm(&core, "crashed", 1200);
            arm(&core, "alive", 9_999_999);
            runtime.create("crashed");
            runtime.create("alive");
        }
        // A new watchdog process, later: the expired entry is enforced
        // from the file alone; the live one is kept.
        let core = Core::new(
            Registry::open(&path).unwrap(),
            Arc::clone(&runtime) as Arc<dyn Runtime>,
            "t".into(),
            Timings::instant(),
        )
        .with_clock_ms(Arc::new(|| 1_300_000));
        assert_eq!(core.reconcile_startup(), (1, 1));
        assert_eq!(
            core.entry("crashed").unwrap().status,
            EntryStatus::Terminated
        );
        assert!(!runtime.exists("crashed"));
        assert_eq!(core.entry("alive").unwrap().status, EntryStatus::Armed);
        assert!(runtime.exists("alive"));
    }
}
