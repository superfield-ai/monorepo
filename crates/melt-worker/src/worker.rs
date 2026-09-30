//! The worker loop (blueprint WORKER-D-001, WORKER-D-005, IMPL-TQ-RS-002, IMPL-TQ-RS-003, IMPL-TQ-RS-008, IMPL-TQ-RS-012).
//!
//! - Concurrency is bounded by a permit count. A permit is taken before a claim, so an idle worker never holds
//!   a task it has no room to run.
//! - A handler that panics does not take the worker down. The task is failed for retry and the loop carries on.
//! - A background heartbeat extends the claim while a handler runs. If the API says the claim is lost, the
//!   result is dropped and never submitted, because another worker may own the task now.
//! - On shutdown the worker stops claiming, waits up to the drain time for tasks in flight, and submits nothing
//!   partial. A task that outlives the drain is left for the sweep.
//! - Audit records carry SHA-256 hashes of input and output, never the data (WORKER-D-005, WORKER-X-008).

use crate::config::WorkerConfig;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub id: String,
    pub job_type: String,
    pub payload: Value,
    pub attempt: u32,
    pub max_attempts: u32,
    /// Proof of the claim. Sent back with every report.
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// Trying again may work: the API was unreachable or busy.
    Transient(String),
    /// The API refused: wrong token, expired claim, or the task is no longer ours. Do not retry, do not submit.
    Rejected(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureDisposition {
    RetryScheduled,
    Dead,
}

/// One audit record sent to the API. Hashes only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    pub task_id: String,
    pub agent_type: String,
    pub operation: String,
    pub input_hash: String,
    pub output_hash: String,
    pub status: String,
}

/// The worker's only view of the world: the API server.
pub trait Api: Send + Sync {
    fn claim(
        &self,
        agent_type: &str,
        worker_id: &str,
        claim_secs: u32,
    ) -> Result<Option<Task>, ApiError>;
    fn start(&self, task_id: &str, token: &str) -> Result<(), ApiError>;
    fn heartbeat(&self, task_id: &str, token: &str, extend_secs: u32) -> Result<(), ApiError>;
    fn submitting(&self, task_id: &str, token: &str) -> Result<(), ApiError>;
    fn complete(&self, task_id: &str, token: &str) -> Result<(), ApiError>;
    fn fail(
        &self,
        task_id: &str,
        token: &str,
        error: &str,
        terminal: bool,
    ) -> Result<FailureDisposition, ApiError>;
    fn audit(&self, record: &AuditRecord) -> Result<(), ApiError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Finished. The bytes are the result to hash into the audit record. They are not stored by the worker.
    Done(Vec<u8>),
    /// Failed in a way that retrying might fix.
    Retry(String),
    /// Failed in a way retrying cannot fix, such as bad input.
    Terminal(String),
}

pub trait Handler: Send + Sync {
    fn handle(&self, task: &Task) -> Outcome;
}

impl<F: Fn(&Task) -> Outcome + Send + Sync> Handler for F {
    fn handle(&self, task: &Task) -> Outcome {
        self(task)
    }
}

/// A shared stop signal that also wakes a sleeping poll loop.
#[derive(Clone, Default)]
pub struct Shutdown(Arc<(AtomicBool, Mutex<()>, Condvar)>);

impl Shutdown {
    pub fn new() -> Shutdown {
        Shutdown::default()
    }

    pub fn trigger(&self) {
        self.0 .0.store(true, Ordering::SeqCst);
        let _g = self.0 .1.lock().unwrap_or_else(|p| p.into_inner());
        self.0 .2.notify_all();
    }

    pub fn is_triggered(&self) -> bool {
        self.0 .0.load(Ordering::SeqCst)
    }

    /// Sleep up to `d`, or until triggered. Returns true if triggered.
    fn sleep(&self, d: Duration) -> bool {
        let g = self.0 .1.lock().unwrap_or_else(|p| p.into_inner());
        if self.is_triggered() {
            return true;
        }
        let _ = self
            .0
             .2
            .wait_timeout(g, d)
            .unwrap_or_else(|p| p.into_inner());
        self.is_triggered()
    }
}

/// A counting semaphore. `acquire` blocks until a permit is free or the shutdown fires.
struct Permits {
    free: Mutex<usize>,
    cv: Condvar,
    total: usize,
}

struct Permit(Arc<Permits>);

impl Permits {
    fn new(n: usize) -> Arc<Permits> {
        Arc::new(Permits {
            free: Mutex::new(n),
            cv: Condvar::new(),
            total: n,
        })
    }

    fn acquire(self: &Arc<Self>, stop: &Shutdown) -> Option<Permit> {
        let mut free = self.free.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if stop.is_triggered() {
                return None;
            }
            if *free > 0 {
                *free -= 1;
                return Some(Permit(self.clone()));
            }
            free = self
                .cv
                .wait_timeout(free, Duration::from_millis(50))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    fn in_flight(&self) -> usize {
        self.total - *self.free.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        // Runs even if the handler thread panicked, so a crash cannot leak a permit.
        *self.0.free.lock().unwrap_or_else(|p| p.into_inner()) += 1;
        self.0.cv.notify_all();
    }
}

pub fn hash_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub completed: u64,
    pub retried: u64,
    pub dead_by_worker: u64,
    pub panicked: u64,
    /// Results dropped because the claim was lost.
    pub lost_claims: u64,
    /// Tasks still running when the drain time ran out.
    pub abandoned: u64,
}

pub struct Worker<A: Api + 'static, H: Handler + 'static> {
    cfg: WorkerConfig,
    api: Arc<A>,
    handler: Arc<H>,
}

impl<A: Api + 'static, H: Handler + 'static> Worker<A, H> {
    pub fn new(cfg: WorkerConfig, api: Arc<A>, handler: Arc<H>) -> Worker<A, H> {
        Worker { cfg, api, handler }
    }

    /// Claim and run tasks until `stop` fires, then drain. Returns what happened.
    pub fn run(&self, stop: &Shutdown) -> Report {
        let permits = Permits::new(self.cfg.max_concurrent);
        let report = Arc::new(Mutex::new(Report::default()));
        let poll = Duration::from_millis(self.cfg.poll_ms);
        while !stop.is_triggered() {
            let Some(permit) = permits.acquire(stop) else {
                break;
            };
            match self.api.claim(
                &self.cfg.agent_type,
                &self.cfg.worker_id,
                self.cfg.claim_secs,
            ) {
                Ok(Some(task)) => {
                    let (api, handler, cfg, report) = (
                        self.api.clone(),
                        self.handler.clone(),
                        self.cfg.clone(),
                        report.clone(),
                    );
                    std::thread::spawn(move || {
                        let _permit = permit;
                        let result = process(&*api, &*handler, &cfg, &task);
                        let mut r = report.lock().unwrap_or_else(|p| p.into_inner());
                        match result {
                            Processed::Completed => r.completed += 1,
                            Processed::Retried => r.retried += 1,
                            Processed::Dead => r.dead_by_worker += 1,
                            Processed::Panicked(disposition) => {
                                r.panicked += 1;
                                match disposition {
                                    Some(FailureDisposition::RetryScheduled) => r.retried += 1,
                                    Some(FailureDisposition::Dead) => r.dead_by_worker += 1,
                                    None => r.lost_claims += 1,
                                }
                            }
                            Processed::LostClaim => r.lost_claims += 1,
                        }
                    });
                }
                Ok(None) | Err(ApiError::Transient(_)) | Err(ApiError::Rejected(_)) => {
                    drop(permit);
                    stop.sleep(poll);
                }
            }
        }
        // Drain: no new claims, wait for what is running.
        let deadline = Instant::now() + Duration::from_secs(u64::from(self.cfg.drain_secs));
        while permits.in_flight() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut r = report.lock().unwrap_or_else(|p| p.into_inner()).clone();
        r.abandoned = permits.in_flight() as u64;
        r
    }
}

enum Processed {
    Completed,
    Retried,
    Dead,
    Panicked(Option<FailureDisposition>),
    LostClaim,
}

fn process<A: Api, H: Handler>(api: &A, handler: &H, cfg: &WorkerConfig, task: &Task) -> Processed {
    if api.start(&task.id, &task.token).is_err() {
        return Processed::LostClaim;
    }
    let lost = AtomicBool::new(false);
    let finished = AtomicBool::new(false);
    let beat_every = Duration::from_millis((u64::from(cfg.claim_secs) * 1000 / 3).max(50));
    let outcome = std::thread::scope(|s| {
        s.spawn(|| {
            let mut next_beat = Instant::now() + beat_every;
            while !finished.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
                if Instant::now() >= next_beat {
                    let delay = match api.heartbeat(&task.id, &task.token, cfg.claim_secs) {
                        Ok(()) => beat_every,
                        Err(ApiError::Transient(_)) => heartbeat_retry_delay(beat_every),
                        Err(ApiError::Rejected(_)) => {
                            lost.store(true, Ordering::SeqCst);
                            return;
                        }
                    };
                    next_beat = Instant::now() + delay;
                }
            }
        });
        let r = catch_unwind(AssertUnwindSafe(|| handler.handle(task)));
        finished.store(true, Ordering::SeqCst);
        r
    });
    let input_hash = hash_hex(task.payload.to_string().as_bytes());
    let audit = |operation: &str, output: &[u8], status: &str| {
        let _ = api.audit(&AuditRecord {
            task_id: task.id.clone(),
            agent_type: cfg.agent_type.clone(),
            operation: operation.into(),
            input_hash: input_hash.clone(),
            output_hash: hash_hex(output),
            status: status.into(),
        });
    };
    if lost.load(Ordering::SeqCst) {
        // Someone else owns this task now. Reporting would be wrong, and the result is dropped.
        audit("run", b"", "claim_lost");
        return Processed::LostClaim;
    }
    match outcome {
        Err(_) => {
            let disposition = api
                .fail(&task.id, &task.token, "handler panicked", false)
                .ok();
            audit(
                "run",
                b"",
                match disposition {
                    Some(FailureDisposition::RetryScheduled) => "panicked_retry",
                    Some(FailureDisposition::Dead) => "panicked_dead",
                    None => "panicked_unreported",
                },
            );
            Processed::Panicked(disposition)
        }
        Ok(Outcome::Done(output)) => {
            let sent = api
                .submitting(&task.id, &task.token)
                .and_then(|()| api.complete(&task.id, &task.token));
            match sent {
                Ok(()) => {
                    audit("run", &output, "completed");
                    Processed::Completed
                }
                Err(_) => {
                    audit("run", b"", "submit_failed");
                    Processed::LostClaim
                }
            }
        }
        Ok(Outcome::Retry(why)) => match api.fail(&task.id, &task.token, &why, false) {
            Ok(FailureDisposition::RetryScheduled) => {
                audit("run", b"", "retry");
                Processed::Retried
            }
            Ok(FailureDisposition::Dead) => {
                audit("run", b"", "dead");
                Processed::Dead
            }
            Err(_) => {
                audit("run", b"", "fail_report_failed");
                Processed::LostClaim
            }
        },
        Ok(Outcome::Terminal(why)) => match api.fail(&task.id, &task.token, &why, true) {
            Ok(FailureDisposition::RetryScheduled) => {
                audit("run", b"", "retry");
                Processed::Retried
            }
            Ok(FailureDisposition::Dead) => {
                audit("run", b"", "dead");
                Processed::Dead
            }
            Err(_) => {
                audit("run", b"", "fail_report_failed");
                Processed::LostClaim
            }
        },
    }
}

fn heartbeat_retry_delay(interval: Duration) -> Duration {
    (interval / 4).clamp(Duration::from_millis(50), Duration::from_millis(250))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_are_sha256() {
        assert_eq!(
            hash_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(hash_hex(b"").len(), 64);
    }

    #[test]
    fn transient_heartbeat_errors_retry_quickly() {
        let interval = Duration::from_secs(5) / 3;
        assert_eq!(heartbeat_retry_delay(interval), Duration::from_millis(250));
        assert!(heartbeat_retry_delay(interval) < interval);
    }

    #[test]
    fn a_transient_heartbeat_failure_gets_another_attempt_while_handler_runs() {
        use std::sync::atomic::AtomicUsize;
        struct TransientOnce(AtomicUsize);
        impl Api for TransientOnce {
            fn claim(&self, _: &str, _: &str, _: u32) -> Result<Option<Task>, ApiError> {
                Ok(None)
            }
            fn start(&self, _: &str, _: &str) -> Result<(), ApiError> {
                Ok(())
            }
            fn heartbeat(&self, _: &str, _: &str, _: u32) -> Result<(), ApiError> {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(ApiError::Transient("brief outage".into()))
                } else {
                    Ok(())
                }
            }
            fn submitting(&self, _: &str, _: &str) -> Result<(), ApiError> {
                Ok(())
            }
            fn complete(&self, _: &str, _: &str) -> Result<(), ApiError> {
                Ok(())
            }
            fn fail(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: bool,
            ) -> Result<FailureDisposition, ApiError> {
                Ok(FailureDisposition::RetryScheduled)
            }
            fn audit(&self, _: &AuditRecord) -> Result<(), ApiError> {
                Ok(())
            }
        }
        let api = TransientOnce(AtomicUsize::new(0));
        let cfg = WorkerConfig {
            agent_type: "test".into(),
            worker_id: "w".into(),
            max_concurrent: 1,
            claim_secs: 5,
            drain_secs: 1,
            poll_ms: 50,
        };
        let task = Task {
            id: "id".into(),
            job_type: "work".into(),
            payload: Value::Null,
            attempt: 1,
            max_attempts: 2,
            token: "token".into(),
        };
        let handler = |_: &Task| {
            std::thread::sleep(Duration::from_millis(2300));
            Outcome::Done(vec![])
        };
        assert!(matches!(
            process(&api, &handler, &cfg, &task),
            Processed::Completed
        ));
        assert!(api.0.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn permits_bound_concurrency_and_return_on_drop() {
        let p = Permits::new(2);
        let stop = Shutdown::new();
        let a = p.acquire(&stop).unwrap();
        let _b = p.acquire(&stop).unwrap();
        assert_eq!(p.in_flight(), 2);
        drop(a);
        assert_eq!(p.in_flight(), 1);
        let _c = p.acquire(&stop).unwrap();
        assert_eq!(p.in_flight(), 2);
    }

    #[test]
    fn a_blocked_acquire_gives_up_on_shutdown() {
        let p = Permits::new(1);
        let stop = Shutdown::new();
        let _held = p.acquire(&stop).unwrap();
        let (p2, s2) = (p.clone(), stop.clone());
        let h = std::thread::spawn(move || p2.acquire(&s2).is_none());
        std::thread::sleep(Duration::from_millis(100));
        stop.trigger();
        assert!(h.join().unwrap());
    }

    #[test]
    fn shutdown_wakes_a_sleeper() {
        let stop = Shutdown::new();
        let s2 = stop.clone();
        let started = Instant::now();
        let h = std::thread::spawn(move || s2.sleep(Duration::from_secs(30)));
        std::thread::sleep(Duration::from_millis(100));
        stop.trigger();
        assert!(h.join().unwrap());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_panic_does_not_leak_a_permit() {
        let p = Permits::new(1);
        let stop = Shutdown::new();
        let permit = p.acquire(&stop).unwrap();
        let h = std::thread::spawn(move || {
            let _permit = permit;
            panic!("handler blew up");
        });
        assert!(h.join().is_err());
        assert_eq!(p.in_flight(), 0);
    }
}
