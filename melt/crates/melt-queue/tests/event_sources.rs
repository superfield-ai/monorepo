//! The event-source adapters of `melt-runtime` against the real `melt-queue` on Postgres.
//!
//! This is the `EnqueueApi` adapter over `Queue::enqueue`. It lives here because `melt-queue` dev-depends
//! on `melt-runtime`, so `melt-runtime` cannot hold it. Evidence class: ADVISORY (developer-host rootless
//! Postgres of `melt-runtime::testpg`, no protected profile, no webhook listener or timer process).

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::{apply, NewTask, Queue, QueueError};
use melt_runtime::event_sources::*;
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};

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
            4,
        ))
    }
    fn count(&self) -> usize {
        Connection::connect(&opts(
            &self.pg,
            USER,
            &self.pg.password,
            &self.pg.name("superfield_app"),
        ))
        .unwrap()
        .query("select count(*)::text from task_queue", &[])
        .unwrap()
        .rows[0][0]
            .clone()
            .unwrap()
            .parse()
            .unwrap()
    }
}

/// The adapter: the application enqueue API over the real queue.
struct RealQueue(Queue);

impl EnqueueApi for RealQueue {
    fn enqueue(&self, r: &EnqueueRequest) -> Result<EnqueueOutcome, EnqueueError> {
        let mut t = NewTask::new(&r.agent_type, &r.job_type, &r.payload, &r.idempotency_key);
        t.priority = 100;
        match self.0.enqueue(&t) {
            Ok(e) => Ok(EnqueueOutcome {
                id: e.id,
                created: e.created,
            }),
            Err(QueueError::Invalid(m)) => Err(EnqueueError::Refused(m)),
            Err(e) => Err(EnqueueError::Unavailable(e.to_string())),
        }
    }
}

struct Feed(Vec<DbEvent>, u64);
impl EventFeed for Feed {
    fn peer_identity(&self) -> String {
        "fp-app-db".into()
    }
    fn poll(&mut self, after: u64, limit: usize) -> Result<Vec<DbEvent>, SourceError> {
        // Replays two events before the cursor, as a reconnected feed may.
        let from = after.saturating_sub(self.1);
        Ok(self
            .0
            .iter()
            .filter(|e| e.seq > from)
            .take(limit)
            .cloned()
            .collect())
    }
}

#[test]
fn one_queued_task_per_source_key_on_the_real_queue() {
    let env = Env::new();
    let api = RealQueue(env.queue());
    let dir = std::env::temp_dir().join(format!("melt-evsrc-pg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    // Webhook: three deliveries of one id.
    let secret = b"0123456789abcdef-secret".to_vec();
    let mut h = WebhookSource::new(WebhookConfig {
        source_id: "billing".into(),
        agent_type: "render".into(),
        job_type: "hook".into(),
        secret: secret.clone(),
        max_burst: 100,
        window_secs: 60,
        tolerance_secs: 300,
        max_body_bytes: 1024,
    })
    .unwrap();
    let sig = sign_webhook(&secret, 1000, "d-1", b"{}");
    let req = WebhookRequest {
        delivery_id: "d-1",
        timestamp: 1000,
        signature_hex: &sig,
        body: b"{}",
    };
    assert!(h.handle(1000, &req, &api).unwrap().created);
    assert!(!h.handle(1001, &req, &api).unwrap().created);
    assert!(!h.handle(1002, &req, &api).unwrap().created);
    assert_eq!(env.count(), 1);
    // A forged delivery queues nothing.
    let forged = sign_webhook(b"some-other-secret-xyz", 1000, "d-2", b"{}");
    let bad = WebhookRequest {
        delivery_id: "d-2",
        timestamp: 1000,
        signature_hex: &forged,
        body: b"{}",
    };
    assert_eq!(
        h.handle(1000, &bad, &api),
        Err(WebhookError::Unauthenticated)
    );
    assert_eq!(env.count(), 1);

    // Schedule: a crash after the enqueue and before the cursor write, then a restart.
    let cfg = ScheduleConfig {
        source_id: "tick".into(),
        agent_type: "render".into(),
        job_type: "tick".into(),
        timezone: "UTC".into(),
        spec: "every 10s".into(),
        missed: MissedPolicy::Skip,
    };
    let mut s = ScheduleSource::open(&dir, cfg.clone(), 0).unwrap();
    s.cursor_mut().set_write_failure(true);
    assert!(s.run(10, &api).is_err());
    assert_eq!(env.count(), 2);
    let mut s = ScheduleSource::open(&dir, cfg, 0).unwrap();
    assert_eq!(s.run(10, &api).unwrap().already_queued, vec![10]);
    assert_eq!(env.count(), 2);

    // Database events: replay after reconnect.
    let log: Vec<DbEvent> = (1..=5)
        .map(|seq| DbEvent {
            seq,
            payload_id: format!("row-{seq}"),
        })
        .collect();
    let dcfg = DatabaseEventConfig {
        source_id: "db".into(),
        agent_type: "render".into(),
        job_type: "dbevt".into(),
        expected_identity: "fp-app-db".into(),
        batch_limit: 3,
        initial_cursor: 0,
    };
    let mut d = DatabaseEventSource::open(&dir, dcfg).unwrap();
    let mut feed = Feed(log, 2);
    d.pump(&mut feed, &api).unwrap();
    d.pump(&mut feed, &api).unwrap();
    d.pump(&mut feed, &api).unwrap();
    assert_eq!(d.cursor(), 5);
    assert_eq!(env.count(), 7);
    let _ = std::fs::remove_dir_all(&dir);
}
