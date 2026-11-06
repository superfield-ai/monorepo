//! A registered worker against an in-memory API: registration, activity reports, the drain gate, wake
//! delivery and handler cancellation. No database is involved. `worker.rs` runs the same worker on Postgres.

use melt_worker::{
    ActivityAck, ActivityReport, Api, ApiError, AuditRecord, Cancel, FailureDisposition, Handler,
    Lifecycle, Outcome, Shutdown, Task, Wake, Worker, WorkerConfig, WorkerIdentity,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn task(id: &str) -> Task {
    Task {
        id: id.into(),
        job_type: "work".into(),
        payload: serde_json::Value::Null,
        idempotency_key: format!("key-{id}"),
        attempt: 1,
        max_attempts: 3,
        token: format!("token-{id}"),
        traceparent: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WakeScript {
    /// Hint when a task is waiting, else a short quiet wait.
    HintWhenReady,
    /// The stream is down for this many calls, then it is back and says nothing.
    DownThenQuiet(usize),
    AlwaysDown,
    Refused,
}

struct Fake {
    pending: Mutex<VecDeque<Task>>,
    /// Closes the claim gate and tells the next report so.
    draining: AtomicBool,
    register: Mutex<Option<ApiError>>,
    heartbeat_rejected: AtomicBool,
    reports: Mutex<Vec<ActivityReport>>,
    claims_after_drain: AtomicUsize,
    submitted: AtomicUsize,
    /// Every `submitting`, `complete` and `fail`: each one reports a handler's outcome to the queue.
    outcomes: AtomicUsize,
    audits: Mutex<Vec<AuditRecord>>,
    wake: WakeScript,
    wake_calls: AtomicUsize,
    claim_attempts: AtomicUsize,
}

impl Fake {
    fn new(wake: WakeScript) -> Arc<Fake> {
        Arc::new(Fake {
            pending: Mutex::default(),
            draining: AtomicBool::new(false),
            register: Mutex::new(None),
            heartbeat_rejected: AtomicBool::new(false),
            reports: Mutex::default(),
            claims_after_drain: AtomicUsize::new(0),
            submitted: AtomicUsize::new(0),
            outcomes: AtomicUsize::new(0),
            audits: Mutex::default(),
            wake,
            wake_calls: AtomicUsize::new(0),
            claim_attempts: AtomicUsize::new(0),
        })
    }

    fn push(&self, id: &str) {
        self.pending.lock().unwrap().push_back(task(id));
    }
}

impl Api for Fake {
    fn claim(&self, _: &str, _: &str, _: u32) -> Result<Option<Task>, ApiError> {
        panic!("a registered worker must never use the unregistered claim");
    }
    fn start(&self, _: &str, _: &str) -> Result<(), ApiError> {
        Ok(())
    }
    fn heartbeat(&self, _: &str, _: &str, _: u32) -> Result<(), ApiError> {
        if self.heartbeat_rejected.load(Ordering::SeqCst) {
            Err(ApiError::Rejected("claim lost".into()))
        } else {
            Ok(())
        }
    }
    fn submitting(&self, _: &str, _: &str) -> Result<(), ApiError> {
        self.submitted.fetch_add(1, Ordering::SeqCst);
        self.outcomes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn complete(&self, _: &str, _: &str) -> Result<(), ApiError> {
        self.outcomes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn fail(&self, _: &str, _: &str, _: &str, _: bool) -> Result<FailureDisposition, ApiError> {
        self.outcomes.fetch_add(1, Ordering::SeqCst);
        Ok(FailureDisposition::RetryScheduled)
    }
    fn audit(&self, r: &AuditRecord) -> Result<(), ApiError> {
        self.audits.lock().unwrap().push(r.clone());
        Ok(())
    }
    fn register(&self, _: &str, _: &WorkerIdentity, _: u32) -> Result<(), ApiError> {
        match self.register.lock().unwrap().clone() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
    fn claim_registered(
        &self,
        _: &str,
        _: &WorkerIdentity,
        _: u32,
    ) -> Result<Option<Task>, ApiError> {
        self.claim_attempts.fetch_add(1, Ordering::SeqCst);
        if self.draining.load(Ordering::SeqCst) {
            return Err(ApiError::Rejected("draining".into()));
        }
        Ok(self.pending.lock().unwrap().pop_front())
    }
    fn report_activity(&self, r: &ActivityReport) -> Result<ActivityAck, ApiError> {
        self.reports.lock().unwrap().push(r.clone());
        Ok(ActivityAck {
            draining: self.draining.load(Ordering::SeqCst),
        })
    }
    fn wait_wake(&self, _: &str, _: &WorkerIdentity, timeout: Duration) -> Result<Wake, ApiError> {
        let n = self.wake_calls.fetch_add(1, Ordering::SeqCst);
        let nap = timeout.min(Duration::from_millis(40));
        match self.wake {
            WakeScript::Refused => Err(ApiError::Rejected("not authorized".into())),
            WakeScript::AlwaysDown => Err(ApiError::Transient("stream down".into())),
            WakeScript::DownThenQuiet(down) if n < down => {
                Err(ApiError::Transient("stream down".into()))
            }
            WakeScript::DownThenQuiet(_) => {
                std::thread::sleep(nap);
                Ok(Wake::Quiet)
            }
            WakeScript::HintWhenReady => {
                std::thread::sleep(nap);
                if self.pending.lock().unwrap().is_empty() {
                    Ok(Wake::Quiet)
                } else {
                    Ok(Wake::Hint)
                }
            }
        }
    }
}

fn cfg(max: usize, poll_ms: u64) -> WorkerConfig {
    WorkerConfig {
        agent_type: "coder".into(),
        worker_id: "w-1".into(),
        max_concurrent: max,
        claim_secs: 30,
        drain_secs: 5,
        poll_ms,
        incarnation: Some("inc-1".into()),
        report_ms: 50,
    }
}

/// A handler with a cancellation context. It runs until `release` is set or it is asked to cancel.
struct Gate {
    entered: AtomicUsize,
    release: AtomicBool,
    saw_cancel: AtomicBool,
}

impl Gate {
    fn new() -> Arc<Gate> {
        Arc::new(Gate {
            entered: AtomicUsize::new(0),
            release: AtomicBool::new(false),
            saw_cancel: AtomicBool::new(false),
        })
    }
}

impl Handler for Gate {
    fn handle(&self, task: &Task) -> Outcome {
        self.handle_cancellable(task, &Cancel::default())
    }
    fn handle_cancellable(&self, _: &Task, cancel: &Cancel) -> Outcome {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let end = Instant::now() + Duration::from_secs(8);
        while Instant::now() < end {
            if cancel.is_requested() {
                self.saw_cancel.store(true, Ordering::SeqCst);
                return Outcome::Retry("cancelled".into());
            }
            if self.release.load(Ordering::SeqCst) {
                return Outcome::Done(b"ok".to_vec());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Outcome::Retry("timed out".into())
    }
}

fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn run_in_background<A: Api + 'static, H: Handler + 'static>(
    cfg: WorkerConfig,
    api: Arc<A>,
    handler: Arc<H>,
    stop: &Shutdown,
) -> std::thread::JoinHandle<melt_worker::worker::Report> {
    let stop = stop.clone();
    std::thread::spawn(move || Worker::new(cfg, api, handler).run(&stop))
}

#[test]
fn a_refused_registration_means_no_claim_at_all() {
    for refusal in [
        ApiError::Rejected("another incarnation".into()),
        ApiError::Unsupported("worker registration".into()),
    ] {
        let api = Fake::new(WakeScript::HintWhenReady);
        api.push("t1");
        *api.register.lock().unwrap() = Some(refusal);
        let gate = Gate::new();
        let report = Worker::new(cfg(1, 50), api.clone(), gate.clone()).run(&Shutdown::new());
        assert!(report.registration_refused && !report.registered);
        assert_eq!(api.claim_attempts.load(Ordering::SeqCst), 0);
        assert_eq!(gate.entered.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn an_api_without_registration_support_is_not_treated_as_legacy() {
    struct Legacy;
    impl Api for Legacy {
        fn claim(&self, _: &str, _: &str, _: u32) -> Result<Option<Task>, ApiError> {
            panic!("must not fall back to the unregistered claim");
        }
        fn start(&self, _: &str, _: &str) -> Result<(), ApiError> {
            Ok(())
        }
        fn heartbeat(&self, _: &str, _: &str, _: u32) -> Result<(), ApiError> {
            Ok(())
        }
        fn submitting(&self, _: &str, _: &str) -> Result<(), ApiError> {
            Ok(())
        }
        fn complete(&self, _: &str, _: &str) -> Result<(), ApiError> {
            Ok(())
        }
        fn fail(&self, _: &str, _: &str, _: &str, _: bool) -> Result<FailureDisposition, ApiError> {
            Ok(FailureDisposition::Dead)
        }
        fn audit(&self, _: &AuditRecord) -> Result<(), ApiError> {
            Ok(())
        }
    }
    let report = Worker::new(cfg(1, 50), Arc::new(Legacy), Gate::new()).run(&Shutdown::new());
    assert!(report.registration_refused);
}

#[test]
fn reports_carry_the_incarnation_the_claims_and_an_increasing_sequence() {
    let api = Fake::new(WakeScript::HintWhenReady);
    api.push("t1");
    let gate = Gate::new();
    let stop = Shutdown::new();
    let h = run_in_background(cfg(2, 50), api.clone(), gate.clone(), &stop);
    until("the handler to start", || {
        gate.entered.load(Ordering::SeqCst) == 1
    });
    until("a report that holds the claim", || {
        api.reports
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.claim_ids == ["t1"] && r.free_slots == 1)
    });
    gate.release.store(true, Ordering::SeqCst);
    until("a report that no longer holds it", || {
        let r = api.reports.lock().unwrap();
        r.last().is_some_and(|r| r.claim_ids.is_empty())
    });
    stop.trigger();
    let report = h.join().unwrap();
    assert!(report.registered);
    assert_eq!(report.completed, 1);
    let reports = api.reports.lock().unwrap();
    assert!(reports
        .iter()
        .all(|r| r.identity.incarnation == "inc-1" && r.identity.worker_id == "w-1"));
    assert!(
        reports.windows(2).all(|w| w[1].seq == w[0].seq + 1),
        "the sequence rises by one per report, in order"
    );
    assert_eq!(reports[0].seq, 1);
    assert_eq!(reports.last().unwrap().state, Lifecycle::Draining);
    assert!(reports.iter().any(|r| r.state == Lifecycle::Accepting));
}

#[test]
fn a_drain_from_the_api_stops_new_claims_and_finishes_what_is_owned() {
    let api = Fake::new(WakeScript::HintWhenReady);
    for id in ["t1", "t2", "t3"] {
        api.push(id);
    }
    let gate = Gate::new();
    let stop = Shutdown::new();
    let h = run_in_background(cfg(1, 50), api.clone(), gate.clone(), &stop);
    until("t1 to run", || gate.entered.load(Ordering::SeqCst) == 1);
    // The scheduler drains the worker while it holds t1 and its only slot is busy.
    api.draining.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!h.is_finished(), "the worker waits for its owned claim");
    gate.release.store(true, Ordering::SeqCst);
    let report = h.join().unwrap();
    assert!(report.stopped_by_api);
    assert_eq!(report.completed, 1);
    assert_eq!(report.abandoned, 0);
    assert_eq!(
        gate.entered.load(Ordering::SeqCst),
        1,
        "t2 and t3 were never taken"
    );
    assert_eq!(api.pending.lock().unwrap().len(), 2);
    assert_eq!(api.claims_after_drain.load(Ordering::SeqCst), 0);
    let last = api.reports.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last.state, Lifecycle::Draining);
    assert!(last.claim_ids.is_empty());
}

#[test]
fn a_closed_gate_at_claim_time_stops_the_worker_at_once() {
    let api = Fake::new(WakeScript::HintWhenReady);
    api.push("t1");
    api.draining.store(true, Ordering::SeqCst);
    let gate = Gate::new();
    let started = Instant::now();
    let report = Worker::new(cfg(1, 50), api.clone(), gate.clone()).run(&Shutdown::new());
    assert!(report.stopped_by_api);
    assert_eq!(gate.entered.load(Ordering::SeqCst), 0);
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn a_forced_drain_cancels_handlers_and_names_the_abandoned_claims() {
    let api = Fake::new(WakeScript::HintWhenReady);
    api.push("t1");
    let gate = Gate::new();
    let stop = Shutdown::new();
    let mut c = cfg(1, 50);
    c.drain_secs = 0;
    let h = run_in_background(c, api.clone(), gate.clone(), &stop);
    until("t1 to run", || gate.entered.load(Ordering::SeqCst) == 1);
    stop.trigger();
    let report = h.join().unwrap();
    assert_eq!(report.abandoned, 1);
    assert_eq!(report.abandoned_claims, ["t1"]);
    until("the handler to see the cancellation", || {
        gate.saw_cancel.load(Ordering::SeqCst)
    });
    assert_eq!(
        api.submitted.load(Ordering::SeqCst),
        0,
        "a cancelled handler submits nothing"
    );
    let last = api.reports.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        last.claim_ids,
        ["t1"],
        "the final report still names the live claim"
    );
}

#[test]
fn an_abandoned_task_reports_no_outcome_even_when_its_cancelled_handler_returns_a_result() {
    // A handler that answers the drain's cancellation with a finished result. The drain already named the task as
    // abandoned, and its claim must stay live for `finish_drain(forced)`, so that late result is never reported.
    struct DoneOnCancel(AtomicBool);
    impl Handler for DoneOnCancel {
        fn handle(&self, task: &Task) -> Outcome {
            self.handle_cancellable(task, &Cancel::default())
        }
        fn handle_cancellable(&self, _: &Task, cancel: &Cancel) -> Outcome {
            self.0.store(true, Ordering::SeqCst);
            while !cancel.is_requested() {
                std::thread::sleep(Duration::from_millis(5));
            }
            Outcome::Done(b"late".to_vec())
        }
    }
    let api = Fake::new(WakeScript::HintWhenReady);
    api.push("t1");
    let handler = Arc::new(DoneOnCancel(AtomicBool::new(false)));
    let stop = Shutdown::new();
    let mut c = cfg(1, 50);
    c.drain_secs = 0;
    let h = run_in_background(c, api.clone(), handler.clone(), &stop);
    until("t1 to run", || handler.0.load(Ordering::SeqCst));
    stop.trigger();
    let report = h.join().unwrap();
    assert_eq!(report.abandoned_claims, ["t1"]);
    // The task thread audits last, after it reported or dropped the outcome.
    until("the audit of t1", || !api.audits.lock().unwrap().is_empty());
    assert_eq!(
        api.outcomes.load(Ordering::SeqCst),
        0,
        "an abandoned task's late result is dropped"
    );
    let audits = api.audits.lock().unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].status, "abandoned");
}

#[test]
fn losing_the_claim_cancels_the_handler_and_submits_nothing() {
    let api = Fake::new(WakeScript::HintWhenReady);
    api.push("t1");
    let gate = Gate::new();
    let stop = Shutdown::new();
    let mut c = cfg(1, 50);
    c.claim_secs = 1;
    let h = run_in_background(c, api.clone(), gate.clone(), &stop);
    until("t1 to run", || gate.entered.load(Ordering::SeqCst) == 1);
    api.heartbeat_rejected.store(true, Ordering::SeqCst);
    until("the handler to see the cancellation", || {
        gate.saw_cancel.load(Ordering::SeqCst)
    });
    stop.trigger();
    let report = h.join().unwrap();
    assert_eq!(report.lost_claims, 1);
    assert_eq!(api.submitted.load(Ordering::SeqCst), 0);
}

#[test]
fn polling_runs_on_its_own_timer_when_the_wake_stream_is_down() {
    for wake in [WakeScript::AlwaysDown, WakeScript::Refused] {
        let api = Fake::new(wake);
        let gate = Gate::new();
        gate.release.store(true, Ordering::SeqCst);
        let stop = Shutdown::new();
        let h = run_in_background(cfg(1, 100), api.clone(), gate.clone(), &stop);
        std::thread::sleep(Duration::from_millis(250));
        api.push("t1");
        until("t1 to run by polling alone", || {
            gate.entered.load(Ordering::SeqCst) == 1
        });
        stop.trigger();
        let report = h.join().unwrap();
        assert_eq!(report.completed, 1);
        assert_eq!(report.wakes, 0);
        assert_eq!(report.wake_unavailable, wake == WakeScript::Refused);
    }
}

#[test]
fn a_wake_hint_cuts_a_long_poll_short() {
    let api = Fake::new(WakeScript::HintWhenReady);
    let gate = Gate::new();
    gate.release.store(true, Ordering::SeqCst);
    let stop = Shutdown::new();
    let h = run_in_background(cfg(1, 30_000), api.clone(), gate.clone(), &stop);
    std::thread::sleep(Duration::from_millis(300));
    let pushed = Instant::now();
    api.push("t1");
    until("the hint to start t1", || {
        gate.entered.load(Ordering::SeqCst) == 1
    });
    assert!(pushed.elapsed() < Duration::from_secs(5));
    stop.trigger();
    let report = h.join().unwrap();
    assert!(report.wakes >= 1);
}

#[test]
fn a_reconnect_makes_a_fresh_claim_attempt_for_a_lost_notification() {
    // The stream is down while the task arrives, so no hint is ever sent. The poll interval is long.
    let api = Fake::new(WakeScript::DownThenQuiet(2));
    let gate = Gate::new();
    gate.release.store(true, Ordering::SeqCst);
    let stop = Shutdown::new();
    let h = run_in_background(cfg(1, 30_000), api.clone(), gate.clone(), &stop);
    api.push("t1");
    until("the reconnect to claim t1", || {
        gate.entered.load(Ordering::SeqCst) == 1
    });
    stop.trigger();
    let report = h.join().unwrap();
    assert_eq!(report.completed, 1);
    assert_eq!(report.wakes, 0);
}
