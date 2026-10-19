//! Usage held by a dead worker is redelivered and billed once; usage that keeps failing is surfaced.
//! Real Postgres, the real Platform binary, and melt-queue driven directly to play the dead worker. The
//! prices here are test prices.

mod common;

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use melt_core::Redacted;
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::{NewTask, Queue};
use melt_runtime::testpg::{TestPg, USER};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const DB: &str = "redelivery";

fn opts(pg: &TestPg) -> ConnectOptions {
    ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: USER.into(),
        password: Redacted::new(pg.password.clone()),
        database: DB.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    }
}

fn platform(pg: &TestPg) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_superfield-platform"));
    cmd.env("PLATFORM_DB_HOST", pg.host)
        .env("PLATFORM_DB_PORT", pg.port.to_string())
        .env("PLATFORM_DB_USER", USER)
        .env("PLATFORM_DB_PASSWORD", &pg.password)
        .env("PLATFORM_DB_NAME", DB)
        .env(
            "PLATFORM_DB_TIMEOUT_SECS",
            melt_runtime::testpg::CLIENT_TIMEOUT.as_secs().to_string(),
        );
    cmd
}

fn ok(cmd: &mut Command) {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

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

struct Api {
    child: Child,
    stderr: Arc<Mutex<String>>,
    _dir: std::path::PathBuf,
}

impl Drop for Api {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self._dir);
    }
}

fn start_api(pg: &TestPg) -> Api {
    let dir = std::env::temp_dir().join(format!(
        "platform-redelivery-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let (mut child, _port) = common::spawn_ready(
        platform(pg)
            .env("PLATFORM_TOKEN", TOKEN)
            .env("PLATFORM_DATA_DIR", &dir)
            .env("PLATFORM_QUEUE_SWEEP_SECS", "1")
            .stderr(Stdio::piped()),
    );
    let stderr = Arc::new(Mutex::new(String::new()));
    let sink = stderr.clone();
    let pipe = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            let mut s = sink.lock().unwrap();
            s.push_str(&line);
            s.push('\n');
        }
    });
    Api {
        child,
        stderr,
        _dir: dir,
    }
}

#[test]
fn a_dead_workers_usage_is_redelivered_and_billed_once_and_poison_is_surfaced() {
    let pg = melt_runtime::testpg::start();
    pg.psql(&format!("create database {DB}")).unwrap();
    ok(platform(&pg).arg("seed"));
    let prices = std::env::temp_dir().join(format!(
        "platform-redelivery-prices-{}.json",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(
        &prices,
        r#"{"version":1,"currency":"USD","prices":[{"service":"dave","unit":"reply","unit_price_minor":3}]}"#,
    )
    .unwrap();
    ok(platform(&pg).arg("prices").arg("load").arg(&prices));
    let _ = std::fs::remove_file(&prices);

    let q = Queue::new(Pool::new(opts(&pg), 4));
    let mut c = Connection::connect(&opts(&pg)).unwrap();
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
    c.batch_execute(
        "insert into usage_ledger (idempotency_key, tenant_id, service, unit, quantity, price_version,
             unit_price_minor, amount_minor, currency)
         values ('req-after', 'agent-a', 'dave', 'reply', 2, 1, 3, 6, 'USD')",
    )
    .unwrap();
    let recorded = scalar(
        &mut c,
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

    let api = start_api(&pg);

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
        let log = api.stderr.lock().unwrap();
        log.contains("dead-lettered usage task")
            && log.contains("request req-poison")
            && log.contains("request req-exhausted")
    });

    // Nothing more happens to them: a later sweep and drain leave the ledger as it is.
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(ledger_count(&mut c, "req-before"), "1");
    assert_eq!(ledger_count(&mut c, "req-after"), "1");
    let log = api.stderr.lock().unwrap().clone();
    assert_eq!(
        log.matches("request req-poison").count(),
        1,
        "each dead letter is logged once: {log}"
    );
}
