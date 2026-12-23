//! `melt telemetry` as a real process through a real CCSD Postgres broker, with no password (ccsd ADR 0013).
//!
//! The broker comes from the shared test helper `melt_test::ccsd::BrokeredPg` (feature `ccsd-broker`): Postgres from
//! `melt_runtime::testpg`, a real core in this process with the role's random password in its vault, and the real
//! broker on a Unix socket. The role owns its database and uses SCRAM, so a client with no password could not log in
//! on its own. The test seeds the `episodes` store through that broker as the role, writes one error span, and runs
//! `melt telemetry top` with `env_clear` and the broker's settings only. It covers the default mode named and unset,
//! and the refusal of a password in that mode before any connection. `tests/telemetry.rs` covers the lower-security
//! opt-in over TCP.

use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use melt_pg::ConnectOptions;
use melt_telemetry::collector::seed;
use melt_telemetry::model::{Row, SpanRow, TENANT_KEY};
use melt_telemetry::query::READ_ROLE;
use melt_telemetry::store::Store;
use melt_test::ccsd::BrokeredPg;
use serde_json::{json, Value};

const ROLE: &str = "melt_telemetry_app";
const DATABASE: &str = "melt_telemetry_db";
const TRACE: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
const SERVICE: &str = "checkout";

/// The broker's settings as `melt_pg::ConnectOptions::from_config` reads them, with a connect timeout.
fn options(db: &BrokeredPg) -> ConnectOptions {
    let mut o = ConnectOptions::from_config(&db.config()).expect("the broker's settings");
    o.timeout = Some(Duration::from_secs(60));
    o
}

/// One brokered Postgres for this binary, with the `episodes` store seeded through the broker and one error span of
/// [`TRACE`] written a minute ago, inside `top`'s default hour.
fn db() -> &'static BrokeredPg {
    static DB: OnceLock<BrokeredPg> = OnceLock::new();
    DB.get_or_init(|| {
        let db = BrokeredPg::start(ROLE, DATABASE);
        // The role owns the database, so it may make the schema and grant itself the app role's rights.
        seed(&options(&db), ROLE).expect("seed the episodes store through the broker");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;
        let start = now - 60_000_000_000;
        let store = Store::new(melt_pg::Pool::new(options(&db), 1));
        let (written, rejected) = store
            .write(&[Row::Span(SpanRow {
                trace_id: TRACE.into(),
                span_id: "00000000000000a1".into(),
                parent_span_id: None,
                name: "pay".into(),
                kind: 2,
                start_unix_nano: start,
                end_unix_nano: start + 1_000_000,
                status_code: 2,
                status_message: Some("pool exhausted".into()),
                attributes: json!({ "error.type": "PoolExhausted" }),
                resource: json!({ "service.name": SERVICE, TENANT_KEY: "loop-dev" }),
                events: json!([]),
            })])
            .expect("write the error span through the broker");
        assert_eq!((written.spans, rejected), (1, 0));
        db
    })
}

/// The runs count the broker's connections, so they take turns.
fn serial() -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// `melt telemetry top` with only the broker's settings, `extra`, `PATH` and the read role.
fn top(db: &BrokeredPg, extra: &[(&str, &str)]) -> Output {
    let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak());
    c.args(["telemetry", "top"])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("MELT_OPERATOR_SCOPES", READ_ROLE);
    for (k, v) in db.env() {
        c.env(k, v);
    }
    for (k, v) in extra {
        c.env(k, v);
    }
    c.output().expect("run melt")
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Exit 0, schema `melt.telemetry/1`, and the seeded error group, with one connection through the broker that core
/// authorized.
fn assert_reads_the_seeded_group(extra: &[(&str, &str)]) {
    let db = db();
    let _turn = serial();
    let before = db.db_connects().0;
    let o = top(db, extra);
    assert_eq!(o.status.code(), Some(0), "stderr: {}", err(&o));
    let reply: Value = serde_json::from_slice(&o.stdout).expect("one JSON object");
    assert_eq!(reply["schema"], "melt.telemetry/1", "{reply}");
    assert_eq!(reply["command"], "top", "{reply}");
    let items = reply["items"].as_array().expect("items");
    let group = items
        .iter()
        .find(|i| i["kind"] == "error" && i["example_trace"] == TRACE)
        .unwrap_or_else(|| panic!("the seeded error group: {reply}"));
    assert_eq!(group["count"], 1, "{group}");
    assert_eq!(group["key"]["service"], SERVICE, "{group}");
    assert!(
        db.db_connects().0 > before,
        "core authorized the command's connection through the broker"
    );
    assert!(!db.holds_password(&o.stdout) && !db.holds_password(&o.stderr));
}

#[test]
fn top_reads_through_the_broker_with_the_mode_named() {
    assert_reads_the_seeded_group(&[("MELT_DB_CREDENTIALS", "ccsd-broker")]);
}

#[test]
fn top_reads_through_the_broker_by_default() {
    assert_reads_the_seeded_group(&[]);
}

#[test]
fn a_password_in_broker_mode_is_refused_before_any_connection() {
    let db = db();
    let _turn = serial();
    let before = db.db_connects();
    for extra in [
        &[("MELT_DB_PASSWORD", "pw")][..],
        &[
            ("MELT_DB_CREDENTIALS", "ccsd-broker"),
            ("MELT_DB_PASSWORD", "pw"),
        ][..],
    ] {
        let o = top(db, extra);
        assert_eq!(o.status.code(), Some(2), "stderr: {}", err(&o));
        assert!(
            err(&o).starts_with(
                "error: MELT_DB_PASSWORD is refused unless MELT_DB_CREDENTIALS=ccsd-env-lower-security"
            ),
            "{}",
            err(&o)
        );
        assert!(
            o.stdout.is_empty(),
            "{}",
            String::from_utf8_lossy(&o.stdout)
        );
    }
    assert_eq!(
        db.db_connects(),
        before,
        "the broker saw no connection for a refused run"
    );
}
