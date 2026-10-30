//! Tests for `melt-runtime::event_sources` (feature `melt-scheduler-event-sources`).
//!
//! Evidence class: ADVISORY. The enqueue API is an in-process fixture that deduplicates on
//! `(agent_type, idempotency_key)` like `melt-queue` does. The feeds are in-memory. No real webhook
//! listener, timer, database listener or protected profile ran here. The same sources run against the real
//! `melt-queue` on Postgres in `crates/melt-queue/tests/event_sources.rs`.

use melt_runtime::event_sources::*;
use melt_runtime::scheduler::{MissedRuns, TriggerIntent};
use std::cell::RefCell;
use std::collections::HashMap;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "melt-evsrc-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Fixture queue: one task per (agent_type, key). `fail` makes every call unavailable.
#[derive(Default)]
struct Fixture {
    tasks: RefCell<HashMap<(String, String), (String, EnqueueRequest)>>,
    fail: RefCell<bool>,
}

impl Fixture {
    fn count(&self) -> usize {
        self.tasks.borrow().len()
    }
    fn keys(&self) -> Vec<String> {
        let mut k: Vec<_> = self.tasks.borrow().keys().map(|k| k.1.clone()).collect();
        k.sort();
        k
    }
}

impl EnqueueApi for Fixture {
    fn enqueue(&self, r: &EnqueueRequest) -> Result<EnqueueOutcome, EnqueueError> {
        if *self.fail.borrow() {
            return Err(EnqueueError::Unavailable("down".into()));
        }
        let mut t = self.tasks.borrow_mut();
        let k = (r.agent_type.clone(), r.idempotency_key.clone());
        if let Some((id, _)) = t.get(&k) {
            return Ok(EnqueueOutcome {
                id: id.clone(),
                created: false,
            });
        }
        let id = format!("task-{}", t.len());
        t.insert(k, (id.clone(), r.clone()));
        Ok(EnqueueOutcome { id, created: true })
    }
}

/// Defeat: a queue with no durable idempotency. Every enqueue is a new task.
struct NoDedupe<'a>(&'a Fixture, RefCell<u64>);
impl EnqueueApi for NoDedupe<'_> {
    fn enqueue(&self, r: &EnqueueRequest) -> Result<EnqueueOutcome, EnqueueError> {
        let mut n = self.1.borrow_mut();
        *n += 1;
        let mut r = r.clone();
        r.idempotency_key = format!("{}#{}", r.idempotency_key, *n);
        self.0.enqueue(&r)
    }
}

fn sched(id: &str, tz: &str, spec: &str, missed: MissedPolicy) -> ScheduleConfig {
    ScheduleConfig {
        source_id: id.into(),
        agent_type: "render".into(),
        job_type: "tick".into(),
        timezone: tz.into(),
        spec: spec.into(),
        missed,
    }
}

// ---- hmac -----------------------------------------------------------------------------------------

#[test]
fn hmac_matches_rfc_4231_vectors() {
    assert_eq!(
        hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    assert_eq!(
        hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    // A key longer than the block size is hashed first (test case 6).
    assert_eq!(
        hex(&hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
}

// ---- refusal before publication ------------------------------------------------------------------

#[test]
fn unsupported_triggers_timezones_and_specs_are_refused_before_any_state() {
    assert!(check_kind("schedule").is_ok());
    assert!(check_kind("webhook").is_ok());
    assert!(check_kind("database_event").is_ok());
    for k in ["cron", "websocket", "email", "file_watch", ""] {
        assert!(check_kind(k).is_err(), "{k}");
    }
    assert_eq!(parse_timezone("UTC"), Ok(0));
    assert_eq!(parse_timezone("+05:30"), Ok(19_800));
    assert_eq!(parse_timezone("-08:00"), Ok(-28_800));
    for tz in [
        "America/New_York",
        "EST",
        "+15:00",
        "+14:30",
        "+5:30",
        "+05:60",
        "",
    ] {
        assert!(parse_timezone(tz).is_err(), "{tz}");
    }
    assert_eq!(
        parse_spec("every 300s"),
        Ok(ScheduleSpec::Every { secs: 300 })
    );
    assert_eq!(
        parse_spec("daily 03:30"),
        Ok(ScheduleSpec::DailyAt {
            hour: 3,
            minute: 30
        })
    );
    for s in [
        "*/5 * * * *",
        "every 0s",
        "every 5m",
        "daily 24:00",
        "daily 3:30",
        "weekly",
    ] {
        assert!(parse_spec(s).is_err(), "{s}");
    }
    // Nothing is created for a refused schedule.
    let d = dir();
    let e = ScheduleSource::open(
        &d,
        sched("s1", "Europe/Paris", "every 60s", MissedPolicy::Skip),
        0,
    );
    assert!(matches!(e, Err(SourceError::Refused(_))));
    let e = ScheduleSource::open(&d, sched("s1", "UTC", "0 * * * *", MissedPolicy::Skip), 0);
    assert!(matches!(e, Err(SourceError::Refused(_))));
    let e = ScheduleSource::open(
        &d,
        sched(
            "s1",
            "UTC",
            "every 60s",
            MissedPolicy::CatchUp { max: 1001 },
        ),
        0,
    );
    assert!(matches!(e, Err(SourceError::Refused(_))));
    assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
}

#[test]
fn intents_are_checked_as_a_set_before_publication() {
    let ok = TriggerIntent::Schedule {
        timezone: "UTC".into(),
        missed_runs: MissedRuns::Skip,
        source_id: "nightly".into(),
    };
    let bad_tz = TriggerIntent::Schedule {
        timezone: "Mars/Olympus".into(),
        missed_runs: MissedRuns::Skip,
        source_id: "nightly2".into(),
    };
    let no_auth = TriggerIntent::Webhook {
        source_id: "hook".into(),
        authenticated_sender: String::new(),
        max_burst: NonZeroU64::new(5).unwrap(),
    };
    let bad_cursor = TriggerIntent::DatabaseEvent {
        source_id: "db".into(),
        durable_cursor: "not-a-number".into(),
    };
    assert!(check_intent(&ok).is_ok());
    assert!(check_intent(&bad_tz).is_err());
    assert!(check_intent(&no_auth).is_err());
    assert!(check_intent(&bad_cursor).is_err());
    assert!(check_intents(&[ok.clone(), bad_tz]).is_err());
    assert!(MissedPolicy::from_intent(&MissedRuns::CatchUp {
        max: NonZeroU64::new(5000).unwrap()
    })
    .is_err());
    assert_eq!(
        MissedPolicy::from_intent(&MissedRuns::CatchUp {
            max: NonZeroU64::new(3).unwrap()
        }),
        Ok(MissedPolicy::CatchUp { max: 3 })
    );
}

// ---- schedule --------------------------------------------------------------------------------------

#[test]
fn schedule_fires_on_the_boundary_second_and_not_before() {
    let d = dir();
    let q = Fixture::default();
    let mut s = ScheduleSource::open(
        &d,
        sched("every5", "UTC", "every 300s", MissedPolicy::Skip),
        1000,
    )
    .unwrap();
    assert_eq!(s.cursor(), 1000);
    // 1199: the next boundary is 1200.
    assert!(s.run(1199, &q).unwrap().fired.is_empty());
    assert_eq!(s.run(1200, &q).unwrap().fired, vec![1200]);
    assert_eq!(q.keys(), vec!["schedule:every5:1200"]);
    // Running again at the same second queues nothing.
    assert!(s.run(1200, &q).unwrap().fired.is_empty());
    assert_eq!(q.count(), 1);
    assert_eq!(s.run(1500, &q).unwrap().fired, vec![1500]);
    assert_eq!(q.count(), 2);
}

#[test]
fn a_new_source_does_not_back_fill_before_its_registration() {
    let d = dir();
    let q = Fixture::default();
    let mut s = ScheduleSource::open(
        &d,
        sched(
            "fresh",
            "UTC",
            "every 60s",
            MissedPolicy::CatchUp { max: 50 },
        ),
        10_000,
    )
    .unwrap();
    let r = s.run(10_000, &q).unwrap();
    assert!(r.fired.is_empty());
    assert_eq!(q.count(), 0);
}

#[test]
fn missed_interval_across_restart_skip_policy_queues_one_task() {
    let d = dir();
    let q = Fixture::default();
    let cfg = sched("skip", "UTC", "every 100s", MissedPolicy::Skip);
    {
        let mut s = ScheduleSource::open(&d, cfg.clone(), 1000).unwrap();
        assert_eq!(s.run(1100, &q).unwrap().fired, vec![1100]);
    }
    // The process is down from 1100 to 1750: boundaries 1200..=1700 are missed (6 of them).
    let mut s = ScheduleSource::open(&d, cfg, 99_999).unwrap(); // `now` is ignored: the cursor is durable
    assert_eq!(s.cursor(), 1100);
    let r = s.run(1750, &q).unwrap();
    assert_eq!(r.fired, vec![1700]);
    assert_eq!(r.dropped, 5);
    assert_eq!(q.count(), 2);
    // Nothing more on a repeat.
    assert!(s.run(1750, &q).unwrap().fired.is_empty());
    assert_eq!(q.count(), 2);
}

#[test]
fn missed_interval_catch_up_is_bounded_and_oldest_first() {
    let d = dir();
    let q = Fixture::default();
    let cfg = sched(
        "catch",
        "UTC",
        "every 100s",
        MissedPolicy::CatchUp { max: 3 },
    );
    ScheduleSource::open(&d, cfg.clone(), 1000).unwrap();
    let mut s = ScheduleSource::open(&d, cfg, 0).unwrap();
    let r = s.run(1750, &q).unwrap(); // missed 1100..=1700, seven of them
    assert_eq!(r.fired, vec![1500, 1600, 1700]);
    assert_eq!(r.dropped, 4);
    assert_eq!(q.count(), 3);
}

#[test]
fn daily_schedule_uses_the_fixed_offset() {
    let d = dir();
    let q = Fixture::default();
    // 03:30 at +02:00 is 01:30 UTC. Day 0 = 1970-01-01. Start just before it on day 1.
    let start = 86_400 + 5_400 - 10;
    let mut s = ScheduleSource::open(
        &d,
        sched("daily", "+02:00", "daily 03:30", MissedPolicy::Skip),
        start,
    )
    .unwrap();
    assert!(s.run(start + 9, &q).unwrap().fired.is_empty());
    assert_eq!(s.run(start + 10, &q).unwrap().fired, vec![86_400 + 5_400]);
    // The next one is a day later, not an hour later.
    assert!(s.run(86_400 + 5_400 + 86_399, &q).unwrap().fired.is_empty());
    assert_eq!(
        s.run(2 * 86_400 + 5_400, &q).unwrap().fired,
        vec![2 * 86_400 + 5_400]
    );
    // A negative offset, with the instant before the epoch's first local day boundary.
    let mut n = ScheduleSource::open(
        &d,
        sched("dailyw", "-08:00", "daily 00:00", MissedPolicy::Skip),
        0,
    )
    .unwrap();
    assert_eq!(n.run(28_800, &q).unwrap().fired, vec![28_800]);
}

#[test]
fn failed_enqueue_keeps_the_cursor_and_the_retry_queues_once() {
    let d = dir();
    let q = Fixture::default();
    let mut s = ScheduleSource::open(
        &d,
        sched("flaky", "UTC", "every 10s", MissedPolicy::Skip),
        0,
    )
    .unwrap();
    *q.fail.borrow_mut() = true;
    assert!(matches!(s.run(10, &q), Err(SourceError::Enqueue(_))));
    assert_eq!(s.cursor(), 0);
    *q.fail.borrow_mut() = false;
    assert_eq!(s.run(10, &q).unwrap().fired, vec![10]);
    assert_eq!(q.count(), 1);
}

#[test]
fn crash_between_enqueue_and_cursor_write_queues_one_task() {
    let d = dir();
    let q = Fixture::default();
    let cfg = sched("crash", "UTC", "every 10s", MissedPolicy::Skip);
    let mut s = ScheduleSource::open(&d, cfg.clone(), 0).unwrap();
    s.cursor_mut().set_write_failure(true);
    assert!(matches!(s.run(10, &q), Err(SourceError::State(_))));
    assert_eq!(
        q.count(),
        1,
        "the task was enqueued before the cursor write failed"
    );
    drop(s);
    let mut s = ScheduleSource::open(&d, cfg, 0).unwrap();
    assert_eq!(s.cursor(), 0);
    let r = s.run(10, &q).unwrap();
    assert_eq!(r.already_queued, vec![10]);
    assert_eq!(q.count(), 1, "one queued logical task per source key");
}

#[test]
fn unreadable_or_foreign_cursor_state_is_an_error_never_reset() {
    let d = dir();
    std::fs::write(d.join("source-bad.json"), b"not json").unwrap();
    let e = ScheduleSource::open(&d, sched("bad", "UTC", "every 10s", MissedPolicy::Skip), 0);
    assert!(matches!(e, Err(SourceError::State(_))));
    assert_eq!(
        std::fs::read(d.join("source-bad.json")).unwrap(),
        b"not json"
    );
    // A schedule cursor is not reusable as a database-event cursor.
    ScheduleSource::open(
        &d,
        sched("shared", "UTC", "every 10s", MissedPolicy::Skip),
        0,
    )
    .unwrap();
    let e = DatabaseEventSource::open(&d, dbcfg("shared", 10));
    assert!(matches!(e, Err(SourceError::State(_))));
}

// ---- webhook ---------------------------------------------------------------------------------------

const SECRET: &[u8] = b"0123456789abcdef-secret";

fn hook(burst: u32) -> WebhookSource {
    WebhookSource::new(WebhookConfig {
        source_id: "billing".into(),
        agent_type: "render".into(),
        job_type: "hook".into(),
        secret: SECRET.to_vec(),
        max_burst: burst,
        window_secs: 60,
        tolerance_secs: 300,
        max_body_bytes: 1024,
    })
    .unwrap()
}

fn req<'a>(id: &'a str, ts: u64, sig: &'a str, body: &'a [u8]) -> WebhookRequest<'a> {
    WebhookRequest {
        delivery_id: id,
        timestamp: ts,
        signature_hex: sig,
        body,
    }
}

#[test]
fn duplicate_webhook_delivery_queues_one_task() {
    let q = Fixture::default();
    let mut h = hook(100);
    let body = br#"{"id":"evt_1"}"#;
    let sig = sign_webhook(SECRET, 1000, "d-1", body);
    let a = h.handle(1000, &req("d-1", 1000, &sig, body), &q).unwrap();
    assert!(a.created);
    let b = h.handle(1001, &req("d-1", 1000, &sig, body), &q).unwrap();
    assert!(!b.created);
    assert_eq!(a.id, b.id);
    assert_eq!(q.count(), 1);
    // A restart of the process (a fresh source) changes nothing: the queue is the dedupe authority.
    let mut h2 = hook(100);
    assert!(
        !h2.handle(1002, &req("d-1", 1000, &sig, body), &q)
            .unwrap()
            .created
    );
    assert_eq!(q.count(), 1);
    // The body is never copied into the payload.
    let t = q.tasks.borrow();
    let (_, r) = t.values().next().unwrap();
    assert!(!r.payload.to_string().contains("evt_1"));
}

#[test]
fn unauthenticated_webhooks_start_nothing_and_use_no_budget() {
    let q = Fixture::default();
    let mut h = hook(1);
    let body = b"{}";
    let good = sign_webhook(SECRET, 1000, "d-1", body);
    let other = sign_webhook(b"a-different-secret-xx", 1000, "d-1", body);
    assert_eq!(
        h.handle(1000, &req("d-1", 1000, &other, body), &q),
        Err(WebhookError::Unauthenticated)
    );
    assert_eq!(
        h.handle(1000, &req("d-1", 1000, "", body), &q),
        Err(WebhookError::Unauthenticated)
    );
    // Signature over a different body, delivery id, or timestamp does not carry over.
    assert_eq!(
        h.handle(1000, &req("d-1", 1000, &good, b"{ }"), &q),
        Err(WebhookError::Unauthenticated)
    );
    assert_eq!(
        h.handle(1000, &req("d-2", 1000, &good, body), &q),
        Err(WebhookError::Unauthenticated)
    );
    assert_eq!(
        h.handle(1000, &req("d-1", 1001, &good, body), &q),
        Err(WebhookError::Unauthenticated)
    );
    assert_eq!(q.count(), 0);
    // The flood spent no budget: the one real delivery (burst 1) still goes through.
    assert!(
        h.handle(1000, &req("d-1", 1000, &good, body), &q)
            .unwrap()
            .created
    );
}

#[test]
fn stale_future_oversized_and_malformed_deliveries_are_refused() {
    let q = Fixture::default();
    let mut h = hook(100);
    let body = b"{}";
    let old = sign_webhook(SECRET, 100, "d-1", body);
    assert_eq!(
        h.handle(1000, &req("d-1", 100, &old, body), &q),
        Err(WebhookError::OutsideTolerance)
    );
    let fut = sign_webhook(SECRET, 5000, "d-2", body);
    assert_eq!(
        h.handle(1000, &req("d-2", 5000, &fut, body), &q),
        Err(WebhookError::OutsideTolerance)
    );
    let big = vec![b'x'; 2048];
    let sig = sign_webhook(SECRET, 1000, "d-3", &big);
    assert_eq!(
        h.handle(1000, &req("d-3", 1000, &sig, &big), &q),
        Err(WebhookError::TooLarge)
    );
    let sig = sign_webhook(SECRET, 1000, "bad id!", body);
    assert_eq!(
        h.handle(1000, &req("bad id!", 1000, &sig, body), &q),
        Err(WebhookError::BadDelivery)
    );
    assert_eq!(q.count(), 0);
    assert!(WebhookSource::new(WebhookConfig {
        source_id: "w".into(),
        agent_type: "render".into(),
        job_type: "hook".into(),
        secret: b"short".to_vec(),
        max_burst: 1,
        window_secs: 1,
        tolerance_secs: 1,
        max_body_bytes: 1,
    })
    .is_err());
    let dbg = format!("{:?}", hook(1));
    assert!(!dbg.contains("0123456789abcdef"));
}

#[test]
fn webhook_burst_is_bounded_per_window_and_a_retry_still_deduplicates() {
    let q = Fixture::default();
    let mut h = hook(3);
    let body = b"{}";
    for i in 0..3 {
        let id = format!("d-{i}");
        let sig = sign_webhook(SECRET, 1000, &id, body);
        assert!(
            h.handle(1000, &req(&id, 1000, &sig, body), &q)
                .unwrap()
                .created
        );
    }
    let sig = sign_webhook(SECRET, 1000, "d-3", body);
    assert_eq!(
        h.handle(1010, &req("d-3", 1000, &sig, body), &q),
        Err(WebhookError::RateLimited)
    );
    assert_eq!(q.count(), 3);
    // After the window the sender retries and gets in. A repeat of an accepted delivery is not a new task.
    assert!(
        h.handle(1061, &req("d-3", 1000, &sig, body), &q)
            .unwrap()
            .created
    );
    let sig0 = sign_webhook(SECRET, 1000, "d-0", body);
    assert!(
        !h.handle(1062, &req("d-0", 1000, &sig0, body), &q)
            .unwrap()
            .created
    );
    assert_eq!(q.count(), 4);
}

#[test]
fn webhook_queue_outage_is_an_error_and_uses_no_budget() {
    let q = Fixture::default();
    let mut h = hook(1);
    let body = b"{}";
    let sig = sign_webhook(SECRET, 1000, "d-1", body);
    *q.fail.borrow_mut() = true;
    assert!(matches!(
        h.handle(1000, &req("d-1", 1000, &sig, body), &q),
        Err(WebhookError::Enqueue(_))
    ));
    *q.fail.borrow_mut() = false;
    assert!(
        h.handle(1000, &req("d-1", 1000, &sig, body), &q)
            .unwrap()
            .created
    );
}

// ---- database event --------------------------------------------------------------------------------

fn dbcfg(id: &str, batch: usize) -> DatabaseEventConfig {
    DatabaseEventConfig {
        source_id: id.into(),
        agent_type: "render".into(),
        job_type: "dbevt".into(),
        expected_identity: "fp-app-db".into(),
        batch_limit: batch,
        initial_cursor: 0,
    }
}

struct Feed {
    identity: String,
    log: Vec<DbEvent>,
    /// Drop the connection on the n-th poll (1-based) after returning nothing.
    drop_on: Option<usize>,
    polls: usize,
    /// On reconnect the feed replays from this many events before the cursor.
    replay_back: u64,
    polled_after: Vec<u64>,
}

impl Feed {
    fn new(n: u64) -> Feed {
        Feed {
            identity: "fp-app-db".into(),
            log: (1..=n)
                .map(|seq| DbEvent {
                    seq,
                    payload_id: format!("row-{seq}"),
                })
                .collect(),
            drop_on: None,
            polls: 0,
            replay_back: 0,
            polled_after: vec![],
        }
    }
}

impl EventFeed for Feed {
    fn peer_identity(&self) -> String {
        self.identity.clone()
    }
    fn poll(&mut self, after: u64, limit: usize) -> Result<Vec<DbEvent>, SourceError> {
        self.polls += 1;
        self.polled_after.push(after);
        if self.drop_on == Some(self.polls) {
            return Err(SourceError::Disconnected("reset".into()));
        }
        let from = after.saturating_sub(self.replay_back);
        Ok(self
            .log
            .iter()
            .filter(|e| e.seq > from)
            .take(limit)
            .cloned()
            .collect())
    }
}

#[test]
fn database_events_are_bounded_per_pump_and_resume_from_the_durable_cursor() {
    let d = dir();
    let q = Fixture::default();
    let mut s = DatabaseEventSource::open(&d, dbcfg("db", 4)).unwrap();
    let mut f = Feed::new(10);
    assert_eq!(s.pump(&mut f, &q).unwrap().enqueued, vec![1, 2, 3, 4]);
    assert_eq!(q.count(), 4);
    drop(s);
    // Restart: the cursor is durable.
    let mut s = DatabaseEventSource::open(&d, dbcfg("db", 4)).unwrap();
    assert_eq!(s.cursor(), 4);
    assert_eq!(s.pump(&mut f, &q).unwrap().enqueued, vec![5, 6, 7, 8]);
    assert_eq!(s.pump(&mut f, &q).unwrap().enqueued, vec![9, 10]);
    assert!(s.pump(&mut f, &q).unwrap().enqueued.is_empty());
    assert_eq!(q.count(), 10);
}

#[test]
fn database_event_disconnect_and_replay_queue_one_task_per_event() {
    let d = dir();
    let q = Fixture::default();
    let mut s = DatabaseEventSource::open(&d, dbcfg("replay", 5)).unwrap();
    let mut f = Feed::new(8);
    assert_eq!(s.pump(&mut f, &q).unwrap().enqueued.len(), 5);
    f.drop_on = Some(2);
    assert!(matches!(
        s.pump(&mut f, &q),
        Err(SourceError::Disconnected(_))
    ));
    assert_eq!(s.cursor(), 5, "a dropped feed leaves the cursor alone");
    // The reconnected feed replays three events from before the cursor.
    f.replay_back = 3;
    let r = s.pump(&mut f, &q).unwrap();
    assert_eq!(r.replayed_ignored, 3); // seqs 3,4,5 come back below or at the cursor
                                       // The replay used part of the bounded batch (3, 4, 5, 6, 7 of limit 5).
    assert_eq!(r.enqueued, vec![6, 7]);
    assert_eq!(s.pump(&mut f, &q).unwrap().enqueued, vec![8]);
    assert_eq!(q.count(), 8, "one queued logical task per event");
    // A source that lost its cursor (reset to 0) and re-reads everything still queues nothing new.
    let d2 = dir();
    let mut s2 = DatabaseEventSource::open(&d2, dbcfg("replay", 100)).unwrap();
    let mut f2 = Feed::new(8);
    let r = s2.pump(&mut f2, &q).unwrap();
    assert_eq!(r.already_queued.len(), 8);
    assert_eq!(q.count(), 8);
}

#[test]
fn database_event_feed_with_the_wrong_identity_is_not_read() {
    let d = dir();
    let q = Fixture::default();
    let mut s = DatabaseEventSource::open(&d, dbcfg("auth", 5)).unwrap();
    let mut f = Feed::new(3);
    f.identity = "fp-intruder".into();
    assert_eq!(s.pump(&mut f, &q), Err(SourceError::Unauthenticated));
    assert_eq!(f.polls, 0);
    assert_eq!(q.count(), 0);
    let mut empty = dbcfg("auth2", 5);
    empty.expected_identity.clear();
    assert!(DatabaseEventSource::open(&d, empty).is_err());
}

#[test]
fn out_of_order_feed_is_refused_and_a_write_failure_stops_the_pump() {
    let d = dir();
    let q = Fixture::default();
    let mut s = DatabaseEventSource::open(&d, dbcfg("order", 5)).unwrap();
    let mut f = Feed::new(3);
    f.log.swap(1, 2);
    assert!(matches!(s.pump(&mut f, &q), Err(SourceError::Feed(_))));
    let d = dir();
    let q = Fixture::default();
    let mut s = DatabaseEventSource::open(&d, dbcfg("wf", 5)).unwrap();
    s.cursor_mut().set_write_failure(true);
    assert!(matches!(
        s.pump(&mut Feed::new(3), &q),
        Err(SourceError::State(_))
    ));
    assert_eq!(q.count(), 1, "nothing after the first failed cursor write");
}

// ---- defeat runs -----------------------------------------------------------------------------------

#[test]
fn defeat_without_durable_idempotency_every_source_duplicates_work() {
    // With the real key and a deduplicating queue: one task per source key.
    let d = dir();
    let good = Fixture::default();
    let body = b"{}";
    let sig = sign_webhook(SECRET, 1000, "dup", body);
    let mut h = hook(100);
    for _ in 0..3 {
        h.handle(1000, &req("dup", 1000, &sig, body), &good)
            .unwrap();
    }
    assert_eq!(good.count(), 1);
    // With the dedupe removed (a queue that treats every enqueue as new): duplicates.
    let base = Fixture::default();
    let bad = NoDedupe(&base, RefCell::new(0));
    for _ in 0..3 {
        h.handle(1000, &req("dup", 1000, &sig, body), &bad).unwrap();
    }
    assert_eq!(base.count(), 3, "defeat run: duplicate tasks per delivery");

    // Schedule crash/replay and database replay duplicate the same way.
    let base = Fixture::default();
    let bad = NoDedupe(&base, RefCell::new(0));
    let cfg = sched("dd", "UTC", "every 10s", MissedPolicy::Skip);
    let mut s = ScheduleSource::open(&d, cfg.clone(), 0).unwrap();
    s.cursor_mut().set_write_failure(true);
    let _ = s.run(10, &bad);
    let mut s = ScheduleSource::open(&d, cfg, 0).unwrap();
    s.run(10, &bad).unwrap();
    assert_eq!(base.count(), 2);
    let base = Fixture::default();
    let bad = NoDedupe(&base, RefCell::new(0));
    let mut s = DatabaseEventSource::open(&dir(), dbcfg("dd", 100)).unwrap();
    s.pump(&mut Feed::new(3), &bad).unwrap();
    let mut s = DatabaseEventSource::open(&dir(), dbcfg("dd", 100)).unwrap();
    s.pump(&mut Feed::new(3), &bad).unwrap();
    assert_eq!(base.count(), 6);
}

#[test]
fn defeat_without_authentication_an_unauthorized_event_starts_work() {
    let body = b"{}";
    let forged = sign_webhook(b"attacker-chosen-secret", 1000, "x", body);
    // Real check: refused.
    let q = Fixture::default();
    assert_eq!(
        hook(10).handle(1000, &req("x", 1000, &forged, body), &q),
        Err(WebhookError::Unauthenticated)
    );
    assert_eq!(q.count(), 0);
    // Check removed: the forged delivery queues a task.
    let mut weak = hook(10);
    weak.defeat_authentication_for_test();
    assert!(
        weak.handle(1000, &req("x", 1000, &forged, body), &q)
            .unwrap()
            .created
    );
    assert_eq!(q.count(), 1, "defeat run: unauthorized event started work");

    let q = Fixture::default();
    let mut f = Feed::new(2);
    f.identity = "fp-intruder".into();
    assert!(DatabaseEventSource::open(&dir(), dbcfg("a1", 5))
        .unwrap()
        .pump(&mut f, &q)
        .is_err());
    assert_eq!(q.count(), 0);
    let mut weak = DatabaseEventSource::open(&dir(), dbcfg("a2", 5)).unwrap();
    weak.defeat_authentication_for_test();
    weak.pump(&mut f, &q).unwrap();
    assert_eq!(
        q.count(),
        2,
        "defeat run: an unauthenticated feed started work"
    );
}
