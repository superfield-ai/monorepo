//! The replayed-billing scenario: usage held by a dead worker is redelivered and billed once, and usage that keeps
//! failing is dead-lettered, kept, unbilled, and surfaced in the Platform's log. Real Postgres, the real Platform
//! binary, and `melt_queue` driven directly to play the dead workers.

use std::time::{Duration, Instant};

use melt_pg::{Connection, Pool};
use melt_queue::{NewTask, Queue};

use super::{Db, Target};

/// The price file the scenario bills against: a dave reply costs 3 minor units, at price version 1. The caller
/// loads it with `platform prices load` before it calls [`replayed_usage_is_billed_once`].
pub const PRICES_JSON: &str = r#"{"version":1,"currency":"USD","prices":[{"service":"dave","unit":"reply","unit_price_minor":3}]}"#;

/// The payload Platform's billing module puts on the queue.
fn usage(key: &str, service: &str, quantity: u64) -> serde_json::Value {
    serde_json::json!({
        "request_id": key, "tenant": "agent-a", "service": service, "unit": "reply", "quantity": quantity,
    })
}

/// A worker that claims a usage task and dies holding it. Its claim lasts one second.
fn die_holding(q: &Queue, key: &str) -> String {
    let task = q
        .claim("usage_ledger", "doomed-worker", 1)
        .unwrap()
        .expect("a task to claim");
    assert_eq!(task.payload["request_id"], key);
    q.start(&task.id, &task.token).unwrap();
    task.id
}

fn scalar(c: &mut Connection, sql: &str, arg: &str) -> String {
    c.query(sql, &[Some(arg)]).unwrap().rows[0][0]
        .clone()
        .unwrap_or_default()
}

fn status(c: &mut Connection, key: &str) -> String {
    scalar(
        c,
        "select status from task_queue where idempotency_key = $1",
        key,
    )
}

fn ledger_count(c: &mut Connection, key: &str) -> String {
    scalar(
        c,
        "select count(*)::text from usage_ledger where idempotency_key = $1",
        key,
    )
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A dead worker's usage is redelivered and billed once, and failing usage is dead-lettered and logged.
///
/// Precondition: the caller creates `db`, seeds it, and loads [`PRICES_JSON`] before it calls this. The caller's
/// `start_platform` must start a Platform on `db` with `PLATFORM_QUEUE_SWEEP_SECS=1`, so a redelivery sweep runs
/// every second. This scenario sets up its dead workers and usage tasks while no Platform is running, then calls
/// `start_platform` once for the running Platform's [`Target`]. The target must have a database, and its log must
/// be readable through [`Target::log`], because the dead-letter lines are asserted there.
pub fn replayed_usage_is_billed_once(db: &Db, start_platform: impl FnOnce() -> Target) {
    let q = Queue::new(Pool::new(db.options(&db.database), 4));
    let mut setup = db.connect();
    let enqueue = |key: &str, service: &str, max_attempts: u8| {
        let payload = usage(key, service, 2);
        let mut t = NewTask::new("usage_ledger", "usage.record", &payload, key);
        t.max_attempts = max_attempts;
        q.enqueue(&t).unwrap();
    };

    // A: a worker claims usage and dies before recording it.
    enqueue("req-before", "dave", 5);
    let before = die_holding(&q, "req-before");
    // B: a worker records usage and dies before completing the task.
    enqueue("req-after", "dave", 5);
    let after = die_holding(&q, "req-after");
    setup
        .batch_execute(
            "insert into usage_ledger (idempotency_key, tenant_id, service, unit, quantity, price_version,
                 unit_price_minor, amount_minor, currency)
             values ('req-after', 'agent-a', 'dave', 'reply', 2, 1, 3, 6, 'USD')",
        )
        .unwrap();
    let recorded = scalar(
        &mut setup,
        "select entry_id::text from usage_ledger where idempotency_key = $1",
        "req-after",
    );
    // C: a worker dies holding usage that has no attempts left.
    enqueue("req-exhausted", "dave", 1);
    die_holding(&q, "req-exhausted");
    // D: usage that always fails to record: its service has no price.
    enqueue("req-poison", "unpriced", 2);
    // Let every dead worker's claim lapse.
    std::thread::sleep(Duration::from_millis(1500));

    let target = start_platform();
    let mut c = target.db().connect();

    // A and B are redelivered after their lease and reach the ledger exactly once.
    wait_for("redelivered usage to complete", || {
        status(&mut c, "req-before") == "completed" && status(&mut c, "req-after") == "completed"
    });
    assert_eq!(ledger_count(&mut c, "req-before"), "1");
    assert_eq!(ledger_count(&mut c, "req-after"), "1");
    assert_eq!(
        scalar(
            &mut c,
            "select entry_id::text from usage_ledger where idempotency_key = $1",
            "req-after"
        ),
        recorded,
        "the redelivery was a replay of the dead worker's entry"
    );
    assert_eq!(
        scalar(
            &mut c,
            "select amount_minor::text from usage_ledger where idempotency_key = $1",
            "req-before"
        ),
        "6"
    );
    // Each reset was audited before it took effect.
    for id in [&before, &after] {
        assert_eq!(
            scalar(
                &mut c,
                "select count(*)::text from audit_log where action = 'task.sweep_requeue' and resource_id = $1",
                id
            ),
            "1"
        );
    }

    // C and D are dead-lettered, kept, unbilled, and logged with their keys.
    wait_for("failing usage to be dead-lettered", || {
        status(&mut c, "req-exhausted") == "dead" && status(&mut c, "req-poison") == "dead"
    });
    for key in ["req-exhausted", "req-poison"] {
        assert_eq!(ledger_count(&mut c, key), "0");
    }
    assert!(scalar(
        &mut c,
        "select last_error from task_queue where idempotency_key = $1",
        "req-poison"
    )
    .contains("no price for unpriced/reply"));
    wait_for("dead letters in the log", || {
        let log = target.log.text();
        log.contains("dead-lettered usage task")
            && log.contains("request req-poison")
            && log.contains("request req-exhausted")
    });

    // Nothing more happens to them: a later sweep and drain leave the ledger as it is.
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(ledger_count(&mut c, "req-before"), "1");
    assert_eq!(ledger_count(&mut c, "req-after"), "1");
    let log = target.log.text();
    assert_eq!(
        log.matches("request req-poison").count(),
        1,
        "each dead letter is logged once: {log}"
    );
}
