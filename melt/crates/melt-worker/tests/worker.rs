//! The worker loop against a real queue on real Postgres. The `Api` here is a thin adapter over `melt-queue`,
//! standing in for the API server, which is the only process that talks to the queue.

use melt_core::Redacted;
use melt_cred::kms::Kms;
use melt_data::audit::{apply_audit, AuditLog};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::registry::{ReportedState, WorkerState};
use melt_queue::{apply, NewTask, Queue, QueueError};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_worker::{
    ActivityAck, ActivityReport, Api, ApiError, AuditRecord, FailureDisposition, Lifecycle,
    Outcome, Shutdown, Task, Wake, Worker, WorkerConfig, WorkerIdentity,
};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn opts(pg: &Scope, user: &str, pw: &str, db: &str) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

struct QueueApi {
    queue: Queue,
    audit: AuditLog,
}

fn map(e: QueueError) -> ApiError {
    match e {
        QueueError::InvalidTransition(m) | QueueError::NotAccepting(m) => {
            ApiError::Rejected(m.to_string())
        }
        other => ApiError::Transient(other.to_string()),
    }
}

impl Api for QueueApi {
    fn claim(
        &self,
        agent_type: &str,
        worker_id: &str,
        claim_secs: u32,
    ) -> Result<Option<Task>, ApiError> {
        Ok(self
            .queue
            .claim(agent_type, worker_id, claim_secs)
            .map_err(map)?
            .map(|c| Task {
                id: c.id,
                job_type: c.job_type,
                payload: c.payload,
                idempotency_key: c.idempotency_key,
                attempt: c.attempt,
                max_attempts: c.max_attempts,
                token: c.token,
                traceparent: c.traceparent,
            }))
    }
    fn start(&self, id: &str, token: &str) -> Result<(), ApiError> {
        self.queue.start(id, token).map_err(map)
    }
    fn heartbeat(&self, id: &str, token: &str, secs: u32) -> Result<(), ApiError> {
        self.queue.heartbeat(id, token, secs).map_err(map)
    }
    fn submitting(&self, id: &str, token: &str) -> Result<(), ApiError> {
        self.queue.submitting(id, token).map_err(map)
    }
    fn complete(&self, id: &str, token: &str) -> Result<(), ApiError> {
        self.queue.complete(id, token).map_err(map)
    }
    fn fail(
        &self,
        id: &str,
        token: &str,
        error: &str,
        terminal: bool,
    ) -> Result<FailureDisposition, ApiError> {
        self.queue
            .fail(id, token, error, terminal)
            .map(|dead| {
                if dead {
                    FailureDisposition::Dead
                } else {
                    FailureDisposition::RetryScheduled
                }
            })
            .map_err(map)
    }
    fn park(&self, id: &str, token: &str, secs: u32) -> Result<(), ApiError> {
        self.queue.park(id, token, secs).map_err(map)
    }
    fn register(&self, agent_type: &str, id: &WorkerIdentity, slots: u32) -> Result<(), ApiError> {
        self.queue
            .register_worker(&melt_queue::registry::Registration {
                agent_type,
                worker_id: &id.worker_id,
                incarnation: &id.incarnation,
                slots,
            })
            .map_err(map)
    }
    fn claim_registered(
        &self,
        agent_type: &str,
        id: &WorkerIdentity,
        claim_secs: u32,
    ) -> Result<Option<Task>, ApiError> {
        Ok(self
            .queue
            .claim_as(agent_type, &id.worker_id, Some(&id.incarnation), claim_secs)
            .map_err(map)?
            .map(|c| Task {
                id: c.id,
                job_type: c.job_type,
                payload: c.payload,
                idempotency_key: c.idempotency_key,
                attempt: c.attempt,
                max_attempts: c.max_attempts,
                token: c.token,
                traceparent: c.traceparent,
            }))
    }
    fn report_activity(&self, r: &ActivityReport) -> Result<ActivityAck, ApiError> {
        let ack = self
            .queue
            .report_activity(&melt_queue::registry::ActivityReport {
                worker_id: &r.identity.worker_id,
                incarnation: &r.identity.incarnation,
                seq: r.seq,
                state: match r.state {
                    Lifecycle::Starting => ReportedState::Starting,
                    Lifecycle::Accepting => ReportedState::Accepting,
                    Lifecycle::Draining => ReportedState::Draining,
                },
                claim_ids: &r.claim_ids,
                free_slots: r.free_slots,
            })
            .map_err(map)?;
        Ok(ActivityAck {
            draining: ack.state != WorkerState::Accepting && ack.state != WorkerState::Starting,
        })
    }
    fn wait_wake(
        &self,
        agent_type: &str,
        id: &WorkerIdentity,
        timeout: Duration,
    ) -> Result<Wake, ApiError> {
        // The API server would hold a LISTEN connection on this channel. Authorization is the part under test.
        self.queue
            .authorize_wake(agent_type, &id.worker_id, &id.incarnation)
            .map_err(map)?;
        std::thread::sleep(timeout.min(Duration::from_millis(100)));
        Ok(Wake::Quiet)
    }
    fn audit(&self, r: &AuditRecord) -> Result<(), ApiError> {
        use melt_core::{ActorKind, AuditEntry, AuditResult};
        self.audit
            .record(&AuditEntry {
                action: format!("worker.{}", r.operation),
                actor_id: "worker-under-test".into(),
                actor_kind: ActorKind::Worker,
                resource_type: r.agent_type.clone(),
                resource_id: r.task_id.clone(),
                result: AuditResult::Allowed,
                justification: Some(format!(
                    "input={} output={} status={}",
                    r.input_hash, r.output_hash, r.status
                )),
                on_behalf_of: None,
            })
            .map_err(|e| ApiError::Transient(e.to_string()))
    }
}

struct Env {
    pg: Scope,
}

impl Env {
    fn new() -> Env {
        let pg = shared().scope();
        let roles = default_roles_for(&pg.suffix)
            .into_iter()
            .map(|r| (r, Redacted::new("pw".to_string())))
            .collect();
        run(&InitPlan {
            admin: opts(&pg, USER, &pg.password, DATABASE),
            roles,
        })
        .unwrap();
        apply(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app")))
                .unwrap(),
        )
        .unwrap();
        apply_audit(
            &mut Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_audit")))
                .unwrap(),
        )
        .unwrap();
        Env { pg }
    }

    fn queue(&self) -> Queue {
        Queue::new(Pool::new(
            opts(
                &self.pg,
                &self.pg.name("app_rw"),
                "pw",
                &self.pg.name("superfield_app"),
            ),
            16,
        ))
    }

    fn kms() -> Arc<Kms> {
        Arc::new(Kms::new(vec![(1, [3u8; 32])]).unwrap())
    }

    fn audit(&self) -> AuditLog {
        AuditLog::new(
            Pool::new(
                opts(
                    &self.pg,
                    &self.pg.name("audit_w"),
                    "pw",
                    &self.pg.name("superfield_audit"),
                ),
                4,
            ),
            Env::kms(),
        )
    }

    fn api(&self) -> Arc<QueueApi> {
        Arc::new(QueueApi {
            queue: self.queue(),
            audit: self.audit(),
        })
    }

    fn admin(&self) -> Connection {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
    }

    fn statuses(&self) -> Vec<(String, String)> {
        self.admin()
            .query(
                "select payload->>'k', status from task_queue order by created_at",
                &[],
            )
            .unwrap()
            .rows
            .into_iter()
            .map(|r| (r[0].clone().unwrap_or_default(), r[1].clone().unwrap()))
            .collect()
    }

    fn add(&self, job: &str, key: &str) {
        self.queue()
            .enqueue(&NewTask::new("coder", job, &json!({"k": key}), key))
            .unwrap();
    }
}

fn cfg(max: usize) -> WorkerConfig {
    WorkerConfig {
        agent_type: "coder".into(),
        worker_id: "w-1".into(),
        max_concurrent: max,
        claim_secs: 30,
        drain_secs: 10,
        poll_ms: 50,
        incarnation: None,
        report_ms: 5000,
    }
}

/// Watch a condition on a helper thread and trigger the shutdown when it holds. If it never holds the
/// shutdown is triggered anyway after a deadline and the returned handle says what was being waited for, so a
/// regression fails the test instead of hanging the suite forever.
fn stop_when(
    stop: &Shutdown,
    what: &'static str,
    mut cond: impl FnMut() -> bool + Send + 'static,
) -> std::thread::JoinHandle<Option<&'static str>> {
    let stop = stop.clone();
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if cond() {
                stop.trigger();
                return None;
            }
            if Instant::now() >= deadline {
                stop.trigger();
                return Some(what);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    })
}

fn count(c: &mut Connection, sql: &str) -> String {
    c.query(sql, &[]).unwrap().rows[0][0].clone().unwrap()
}

#[test]
fn concurrency_is_bounded_and_every_task_completes() {
    let env = Env::new();
    for i in 0..12 {
        env.add("work", &format!("t{i}"));
    }
    let (now_running, high) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let handler = {
        let (now_running, high) = (now_running.clone(), high.clone());
        Arc::new(move |_t: &Task| {
            let n = now_running.fetch_add(1, Ordering::SeqCst) + 1;
            high.fetch_max(n, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(150));
            now_running.fetch_sub(1, Ordering::SeqCst);
            Outcome::Done(b"ok".to_vec())
        })
    };
    let stop = Shutdown::new();
    let worker = Worker::new(cfg(3), env.api(), handler);
    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    let watcher = stop_when(&stop, "twelve completed tasks", move || {
        count(
            &mut c,
            "select count(*)::text from task_queue where status = 'completed'",
        ) == "12"
    });
    let report = worker.run(&stop);
    assert_eq!(watcher.join().unwrap(), None);
    assert_eq!(report.completed, 12);
    assert!(
        high.load(Ordering::SeqCst) <= 3,
        "never more than three at once: {}",
        high.load(Ordering::SeqCst)
    );
    assert!(
        high.load(Ordering::SeqCst) >= 2,
        "and it really did run in parallel: {}",
        high.load(Ordering::SeqCst)
    );
    assert!(env.statuses().iter().all(|(_, s)| s == "completed"));
}

#[test]
fn audit_records_carry_hashes_never_the_data() {
    let env = Env::new();
    env.add("work", "SECRET-DOC-ID-123");
    let handler = Arc::new(|_t: &Task| Outcome::Done(b"very secret result text".to_vec()));
    let stop = Shutdown::new();
    let worker = Worker::new(cfg(1), env.api(), handler);
    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap();
    let watcher = stop_when(&stop, "an audit record", move || {
        count(&mut c, "select count(*)::text from audit_log") != "0"
    });
    worker.run(&stop);
    assert_eq!(watcher.join().unwrap(), None);

    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap();
    let row = c
        .query(
            "select action, actor_kind, justification, actor_id, resource_type, resource_id from audit_log",
            &[],
        )
        .unwrap()
        .rows[0]
        .clone();
    assert_eq!(
        (row[0].as_deref(), row[1].as_deref()),
        (Some("worker.run"), Some("worker"))
    );
    let raw = row[2].clone().unwrap();
    let text = env
        .audit()
        .open_justification(
            &raw,
            row[0].as_deref().unwrap(),
            row[3].as_deref().unwrap(),
            row[4].as_deref().unwrap(),
            row[5].as_deref().unwrap(),
        )
        .unwrap();
    assert!(
        !text.contains("SECRET-DOC-ID") && !text.contains("very secret"),
        "{text}"
    );
    let input = text
        .split("input=")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap();
    let output = text
        .split("output=")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap();
    assert_eq!((input.len(), output.len()), (64, 64), "SHA-256 hex");
    assert_eq!(
        output,
        melt_worker::worker::hash_hex(b"very secret result text")
    );
    assert_eq!(
        input,
        melt_worker::worker::hash_hex(json!({"k": "SECRET-DOC-ID-123"}).to_string().as_bytes())
    );
    assert!(text.ends_with("status=completed"));
}

#[test]
fn retries_terminal_failures_and_panics_are_handled_and_the_worker_survives() {
    let env = Env::new();
    env.add("retry", "a");
    env.add("terminal", "b");
    env.add("panic", "c");
    env.add("work", "d");
    let handler = Arc::new(|t: &Task| match t.job_type.as_str() {
        "retry" => Outcome::Retry("try again later".into()),
        "terminal" => Outcome::Terminal("bad input".into()),
        "panic" => panic!("handler bug"),
        _ => Outcome::Done(vec![]),
    });
    let stop = Shutdown::new();
    let worker = Worker::new(cfg(2), env.api(), handler);
    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    let watcher = stop_when(&stop, "two retried and two finished tasks", move || {
        count(&mut c, "select count(*)::text from task_queue where status = 'pending' and attempts = 1 and last_error is not null") == "2"
            && count(&mut c, "select count(*)::text from task_queue where status in ('completed', 'dead')") == "2"
    });
    let report = worker.run(&stop);
    assert_eq!(watcher.join().unwrap(), None);
    assert_eq!(
        (report.completed, report.dead_by_worker, report.panicked),
        (1, 1, 1)
    );
    let by_key: std::collections::HashMap<_, _> = env.statuses().into_iter().collect();
    assert_eq!(by_key["a"], "pending", "retry goes back with a backoff");
    assert_eq!(by_key["b"], "dead", "terminal dies at once");
    assert_eq!(by_key["c"], "pending", "a panic is a retry, not a crash");
    assert_eq!(
        by_key["d"], "completed",
        "and the worker kept working after the panic"
    );
    let err = env
        .admin()
        .query(
            "select last_error from task_queue where payload->>'k' = 'c'",
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone();
    assert_eq!(err.as_deref(), Some("handler panicked"));
}

#[test]
fn exhausted_attempts_are_reported_as_dead_even_after_a_retry_or_panic() {
    let env = Env::new();
    for (job, key) in [("retry", "retry-last"), ("panic", "panic-last")] {
        let payload = json!({"k": key});
        let mut task = NewTask::new("coder", job, &payload, key);
        task.max_attempts = 1;
        env.queue().enqueue(&task).unwrap();
    }
    let handler = Arc::new(|task: &Task| match task.job_type.as_str() {
        "retry" => Outcome::Retry("still failing".into()),
        _ => panic!("handler failed"),
    });
    let stop = Shutdown::new();
    let worker = Worker::new(cfg(2), env.api(), handler);
    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    let watcher = stop_when(&stop, "two dead tasks", move || {
        count(
            &mut c,
            "select count(*)::text from task_queue where status = 'dead'",
        ) == "2"
    });
    let report = worker.run(&stop);
    assert_eq!(watcher.join().unwrap(), None);
    assert_eq!(
        (report.dead_by_worker, report.retried, report.panicked),
        (2, 0, 1)
    );
    let rows = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap()
    .query(
        "select justification, action, actor_id, resource_type, resource_id from audit_log",
        &[],
    )
    .unwrap()
    .rows;
    let statuses: Vec<_> = rows
        .iter()
        .map(|row| {
            env.audit()
                .open_justification(
                    row[0].as_ref().unwrap(),
                    row[1].as_deref().unwrap(),
                    row[2].as_deref().unwrap(),
                    row[3].as_deref().unwrap(),
                    row[4].as_deref().unwrap(),
                )
                .unwrap()
        })
        .collect();
    // Each audit is sent while the claim is live, before the fail call, so it names the outcome the worker reports.
    // The task row and the report say the task died.
    assert!(statuses.iter().any(|s| s.ends_with("status=retry")));
    assert!(statuses.iter().any(|s| s.ends_with("status=panicked")));
}

#[test]
fn shutdown_stops_claiming_and_lets_in_flight_work_finish() {
    let env = Env::new();
    for i in 0..6 {
        env.add("work", &format!("t{i}"));
    }
    let started = Arc::new(AtomicUsize::new(0));
    let handler = {
        let started = started.clone();
        Arc::new(move |_t: &Task| {
            started.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(600));
            Outcome::Done(vec![])
        })
    };
    let stop = Shutdown::new();
    let worker = Worker::new(cfg(2), env.api(), handler);
    let st = started.clone();
    // SIGTERM arrives while two tasks are running.
    let watcher = stop_when(&stop, "two tasks running", move || {
        st.load(Ordering::SeqCst) >= 2
    });
    let report = worker.run(&stop);
    assert_eq!(watcher.join().unwrap(), None);
    assert_eq!(
        report.completed, 2,
        "the two in flight finished during the drain"
    );
    assert_eq!(report.abandoned, 0);
    let counts = env.statuses().iter().fold((0, 0), |(c, p), (_, s)| {
        if s == "completed" {
            (c + 1, p)
        } else {
            (c, p + (s == "pending") as i32)
        }
    });
    assert_eq!(counts, (2, 4), "nothing new was claimed after the signal");
}

#[test]
fn work_that_outlives_the_drain_is_not_submitted_and_is_left_for_the_sweep() {
    let env = Env::new();
    env.add("work", "slow");
    let started = Arc::new(AtomicUsize::new(0));
    let handler = {
        let started = started.clone();
        Arc::new(move |_t: &Task| {
            started.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(4));
            Outcome::Done(vec![])
        })
    };
    let stop = Shutdown::new();
    let mut c = cfg(1);
    c.drain_secs = 0;
    let worker = Worker::new(c, env.api(), handler);
    let st = started.clone();
    let watcher = stop_when(&stop, "the slow task running", move || {
        st.load(Ordering::SeqCst) >= 1
    });
    let report = worker.run(&stop);
    assert_eq!(watcher.join().unwrap(), None);
    assert_eq!(report.abandoned, 1, "the drain gave up on it");
    assert_eq!(
        env.statuses(),
        [("slow".to_string(), "running".to_string())],
        "nothing partial was submitted at drain time"
    );
    // The caller now exits the process. The claim expires and the sweep requeues it.
}

/// Counts what the worker asks the API to do, so a test can show it did not even try to submit.
struct CountingApi {
    inner: Arc<QueueApi>,
    submitting_calls: AtomicUsize,
    complete_calls: AtomicUsize,
}

impl Api for CountingApi {
    fn claim(&self, a: &str, w: &str, s: u32) -> Result<Option<Task>, ApiError> {
        self.inner.claim(a, w, s)
    }
    fn start(&self, id: &str, t: &str) -> Result<(), ApiError> {
        self.inner.start(id, t)
    }
    fn heartbeat(&self, id: &str, t: &str, s: u32) -> Result<(), ApiError> {
        self.inner.heartbeat(id, t, s)
    }
    fn submitting(&self, id: &str, t: &str) -> Result<(), ApiError> {
        self.submitting_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.submitting(id, t)
    }
    fn complete(&self, id: &str, t: &str) -> Result<(), ApiError> {
        self.complete_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.complete(id, t)
    }
    fn fail(
        &self,
        id: &str,
        t: &str,
        e: &str,
        terminal: bool,
    ) -> Result<FailureDisposition, ApiError> {
        self.inner.fail(id, t, e, terminal)
    }
    fn audit(&self, r: &AuditRecord) -> Result<(), ApiError> {
        self.inner.audit(r)
    }
}

#[test]
fn a_worker_that_loses_its_claim_drops_its_result_without_even_trying_to_submit() {
    let env = Env::new();
    env.add("work", "contested");
    let api = Arc::new(CountingApi {
        inner: env.api(),
        submitting_calls: AtomicUsize::new(0),
        complete_calls: AtomicUsize::new(0),
    });
    let release = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(AtomicUsize::new(0));
    let handler = {
        let (release, entered) = (release.clone(), entered.clone());
        Arc::new(move |_t: &Task| {
            entered.fetch_add(1, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(60);
            while release.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            Outcome::Done(b"stale result".to_vec())
        })
    };
    let mut c = cfg(1);
    c.claim_secs = 1; // heartbeats every 333ms
    let stop = Shutdown::new();
    let worker = Worker::new(c, api.clone(), handler);
    let (s2, en, rel) = (stop.clone(), entered.clone(), release.clone());
    let pg = opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    );
    let audit = env.audit();
    let queue = env.queue();
    let coordinator = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(60);
        while en.load(Ordering::SeqCst) < 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        // The task is running. Take its claim away: expire it, sweep it, and let another worker claim it.
        let mut admin = Connection::connect(&pg).unwrap();
        admin
            .batch_execute("update task_queue set claim_expires_at = now() - interval '1 second'")
            .unwrap();
        queue.sweep(&audit).unwrap();
        admin
            .batch_execute("update task_queue set run_after = now() - interval '1 second'")
            .unwrap();
        let mine = queue
            .claim("coder", "other-worker", 60)
            .unwrap()
            .expect("the swept task is claimable again");
        std::thread::sleep(Duration::from_millis(1200)); // several heartbeats: the first worker learns it lost the claim
        rel.store(1, Ordering::SeqCst); // now the original handler returns its stale result
        std::thread::sleep(Duration::from_millis(500));
        queue.start(&mine.id, &mine.token).unwrap();
        queue.submitting(&mine.id, &mine.token).unwrap();
        queue.complete(&mine.id, &mine.token).unwrap();
        s2.trigger();
    });
    let report = worker.run(&stop);
    coordinator.join().unwrap();
    assert_eq!(
        (report.completed, report.lost_claims),
        (0, 1),
        "the stale result was dropped, not submitted"
    );
    assert_eq!(
        api.submitting_calls.load(Ordering::SeqCst),
        0,
        "the worker did not even ask to submit once it knew the claim was gone"
    );
    assert_eq!(api.complete_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        env.statuses(),
        [("contested".to_string(), "completed".to_string())]
    );
    let attempts = env
        .admin()
        .query("select attempts::text from task_queue", &[])
        .unwrap()
        .rows[0][0]
        .clone();
    assert_eq!(
        attempts.as_deref(),
        Some("2"),
        "and it completed once, under the second claim"
    );
}

#[test]
fn heartbeats_keep_a_long_task_alive_past_its_original_claim() {
    let env = Env::new();
    env.add("work", "long");
    let mut c = cfg(1);
    c.claim_secs = 2;
    let stop = Shutdown::new();
    let worker = Worker::new(
        c,
        env.api(),
        Arc::new(|_t: &Task| {
            std::thread::sleep(Duration::from_secs(5));
            Outcome::Done(vec![])
        }),
    );
    let swept_anything = Arc::new(AtomicUsize::new(0));
    let (sw, queue, audit) = (swept_anything.clone(), env.queue(), env.audit());
    let mut c2 = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    // Sweep while the task runs. A live, heartbeated claim must survive every sweep.
    let watcher = stop_when(&stop, "the long task completing", move || {
        let r = queue.sweep(&audit).unwrap();
        sw.fetch_add(r.requeued + r.dead, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(250));
        count(&mut c2, "select status from task_queue") == "completed"
    });
    let report = worker.run(&stop);
    assert_eq!(watcher.join().unwrap(), None);
    assert_eq!(
        swept_anything.load(Ordering::SeqCst),
        0,
        "the sweep never took a claim that was being heartbeated"
    );
    assert_eq!(report.completed, 1);
    let attempts = env
        .admin()
        .query("select attempts::text from task_queue", &[])
        .unwrap()
        .rows[0][0]
        .clone();
    assert_eq!(
        attempts.as_deref(),
        Some("1"),
        "it ran once, 5 seconds under a 2 second claim"
    );
}

#[test]
fn an_idle_worker_polls_and_picks_up_late_work() {
    let env = Env::new();
    let stop = Shutdown::new();
    let handler = Arc::new(|_t: &Task| Outcome::Done(vec![]));
    let worker = Worker::new(cfg(1), env.api(), handler);
    let queue = env.queue();
    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_app"),
    ))
    .unwrap();
    let enqueued = Arc::new(AtomicUsize::new(0));
    let flag = enqueued.clone();
    let watcher = stop_when(&stop, "the late task completing", move || {
        if flag.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(500));
            queue
                .enqueue(&NewTask::new(
                    "coder",
                    "work",
                    &json!({"k": "late"}),
                    "late",
                ))
                .unwrap();
            flag.store(1, Ordering::SeqCst);
        }
        count(
            &mut c,
            "select count(*)::text from task_queue where status = 'completed'",
        ) == "1"
    });
    let report = worker.run(&stop);
    assert_eq!(watcher.join().unwrap(), None);
    assert_eq!(report.completed, 1);
}

#[test]
fn a_registered_worker_stops_claiming_once_the_queue_api_drains_it() {
    let env = Env::new();
    for i in 0..6 {
        env.add("work", &format!("d{i}"));
    }
    let entered = Arc::new(AtomicUsize::new(0));
    let handler = {
        let entered = entered.clone();
        Arc::new(move |_t: &Task| {
            entered.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(400));
            Outcome::Done(b"ok".to_vec())
        })
    };
    let mut c = cfg(1);
    c.incarnation = Some("inc-1".into());
    c.report_ms = 50;
    let worker = Worker::new(c, env.api(), handler);
    let stop = Shutdown::new();
    let q = env.queue();
    let drainer = {
        let (entered, stop) = (entered.clone(), stop.clone());
        std::thread::spawn(move || {
            let end = Instant::now() + Duration::from_secs(60);
            while entered.load(Ordering::SeqCst) == 0 {
                assert!(Instant::now() < end, "the worker never started a task");
                std::thread::sleep(Duration::from_millis(10));
            }
            let ack = q.begin_drain("w-1", "inc-1").unwrap();
            // The worker finishes by itself. The shutdown is only a guard against a hang.
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(60));
                stop.trigger();
            });
            ack
        })
    };
    let report = worker.run(&stop);
    let ack = drainer.join().unwrap();
    assert!(report.registered && report.stopped_by_api, "{report:?}");
    assert_eq!(report.completed, 1, "{report:?}");
    assert_eq!(report.abandoned, 0);
    assert_eq!(ack.owned_claims.len(), 1);
    let statuses = env.statuses();
    assert_eq!(statuses.iter().filter(|(_, s)| s == "completed").count(), 1);
    assert_eq!(statuses.iter().filter(|(_, s)| s == "pending").count(), 5);
    let q = env.queue();
    assert_eq!(
        q.finish_drain("w-1", "inc-1", false)
            .unwrap()
            .abandoned
            .len(),
        0
    );
}

#[test]
fn a_second_incarnation_of_the_same_worker_id_is_refused_and_claims_nothing() {
    let env = Env::new();
    env.add("work", "r1");
    let q = env.queue();
    q.register_worker(&melt_queue::registry::Registration {
        agent_type: "coder",
        worker_id: "w-1",
        incarnation: "inc-FIRST",
        slots: 1,
    })
    .unwrap();
    let mut c = cfg(1);
    c.incarnation = Some("inc-SECOND".into());
    let worker = Worker::new(c, env.api(), Arc::new(|_t: &Task| Outcome::Done(vec![])));
    let report = worker.run(&Shutdown::new());
    assert!(report.registration_refused && !report.registered);
    assert_eq!(env.statuses(), [("r1".to_string(), "pending".to_string())]);
}

// Parked tasks (feature melt-worker-parked-outcome, docs/design/scheduler.md "Parked tasks").

/// The id of the task enqueued with key `key`.
fn task_id(env: &Env, key: &str) -> String {
    env.admin()
        .query(
            "select id::text from task_queue where idempotency_key = $1",
            &[Some(key)],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap()
}

/// The audit statuses the worker recorded for one task, opened from the real audit log.
fn audit_statuses(env: &Env, task: &str) -> Vec<String> {
    let mut c = Connection::connect(&opts(
        &env.pg,
        USER,
        &env.pg.password,
        &env.pg.name("superfield_audit"),
    ))
    .unwrap();
    let rows = c
        .query(
            "select action, justification, actor_id, resource_type, resource_id from audit_log
             where resource_id = $1 order by 1",
            &[Some(task)],
        )
        .unwrap()
        .rows;
    let log = env.audit();
    rows.iter()
        .map(|row| {
            let text = log
                .open_justification(
                    row[1].as_deref().unwrap(),
                    row[0].as_deref().unwrap(),
                    row[2].as_deref().unwrap(),
                    row[3].as_deref().unwrap(),
                    row[4].as_deref().unwrap(),
                )
                .unwrap();
            text.rsplit("status=").next().unwrap().to_string()
        })
        .collect()
}

#[test]
fn a_parked_handler_releases_its_claim_and_is_woken_to_finish() {
    let env = Env::new();
    env.add("wait", "batch-1");
    let id = task_id(&env, "batch-1");
    let handler = Arc::new(|t: &Task| {
        if t.attempt == 1 {
            Outcome::Parked {
                wake_after: Duration::from_secs(1),
            }
        } else {
            Outcome::Done(b"batch result".to_vec())
        }
    });
    let stop = Shutdown::new();
    let worker = Worker::new(cfg(1), env.api(), handler);
    let mut c = env.admin();
    let watcher = stop_when(&stop, "the parked task woken and completed", move || {
        count(
            &mut c,
            "select count(*)::text from task_queue where status = 'completed'",
        ) == "1"
    });
    let report = worker.run(&stop);
    assert_eq!(watcher.join().unwrap(), None);
    assert_eq!(
        (report.parked, report.completed, report.retried),
        (1, 1, 0),
        "{report:?}"
    );
    assert_eq!(
        env.statuses(),
        [("batch-1".to_string(), "completed".to_string())]
    );
    let mut statuses = audit_statuses(&env, &id);
    statuses.sort();
    assert_eq!(statuses, ["completed", "parked"]);
}

#[test]
fn a_parked_task_does_not_hold_a_worker_slot() {
    let env = Env::new();
    // Claimed first: same priority, older.
    env.add("wait", "slow-batch");
    env.add("work", "quick");
    let handler = Arc::new(|t: &Task| match t.job_type.as_str() {
        "wait" if t.attempt == 1 => Outcome::Parked {
            wake_after: Duration::from_secs(60),
        },
        _ => Outcome::Done(b"ok".to_vec()),
    });
    let stop = Shutdown::new();
    let worker = Worker::new(cfg(1), env.api(), handler);
    let mut c = env.admin();
    let watcher = stop_when(&stop, "the second task completed", move || {
        count(
            &mut c,
            "select count(*)::text from task_queue where status = 'completed'",
        ) == "1"
    });
    let report = worker.run(&stop);
    assert_eq!(watcher.join().unwrap(), None);
    assert_eq!((report.parked, report.completed), (1, 1), "{report:?}");
    assert_eq!(
        env.statuses(),
        [
            ("slow-batch".to_string(), "pending".to_string()),
            ("quick".to_string(), "completed".to_string()),
        ]
    );
    let before_wake = count(
        &mut env.admin(),
        "select (q.completed_at < p.run_after and p.run_after > now())::text
           from task_queue q, task_queue p
          where q.idempotency_key = 'quick' and p.idempotency_key = 'slow-batch'",
    );
    assert_eq!(
        before_wake, "true",
        "the one slot ran the second task while the first waited for its wake time"
    );
}
