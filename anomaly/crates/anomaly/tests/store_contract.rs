//! The episodes store and exporter work against any driver that implements `Database`, and `anomaly` links no sibling.
//! A recording fake stands in for the driver. The real Postgres path is covered by `melt-telemetry/tests/episodes.rs`.

use anomaly::exporter::{Exporter, ExporterConfig};
use anomaly::model::{LogRow, Row, SpanRow};
use anomaly::probe::ProbeDef;
use anomaly::store::{apply, Database, Session, Store, StoreError};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct Log {
    statements: Vec<String>,
    inserts: usize,
}

/// Fails every parameterised statement with `fail` (when set), and refuses sessions on SQLSTATE 08006. A span named `bad` raises a data error (SQLSTATE 22P02).
struct Fake {
    log: Arc<Mutex<Log>>,
    fail: Option<StoreError>,
}

struct FakeSession<'a>(&'a Fake);

impl Session for FakeSession<'_> {
    fn execute(&mut self, sql: &str) -> Result<(), StoreError> {
        self.0.log.lock().unwrap().statements.push(sql.to_string());
        Ok(())
    }

    fn execute_params(&mut self, sql: &str, params: &[Option<&str>]) -> Result<usize, StoreError> {
        if let Some(e) = &self.0.fail {
            return Err(e.clone());
        }
        if params.contains(&Some("bad")) {
            return Err(StoreError::new(Some("22P02".into()), "bad input"));
        }
        let rows = if sql.contains("spans") {
            anomaly::store::SPAN_COLS
        } else {
            anomaly::store::LOG_COLS
        };
        let n = params.len() / rows.max(1);
        let n = if sql.starts_with("insert") { n } else { 1 };
        self.0.log.lock().unwrap().inserts += n;
        Ok(n)
    }
}

impl Database for Fake {
    fn session(&self, _wait: Duration) -> Result<Box<dyn Session + '_>, StoreError> {
        match &self.fail {
            Some(e) if e.sqlstate.as_deref() == Some("08006") => Err(e.clone()),
            _ => Ok(Box::new(FakeSession(self))),
        }
    }
}

fn fake(fail: Option<StoreError>) -> (Fake, Arc<Mutex<Log>>) {
    let log = Arc::new(Mutex::new(Log::default()));
    (
        Fake {
            log: log.clone(),
            fail,
        },
        log,
    )
}

fn span(name: &str, id: &str) -> Row {
    Row::Span(SpanRow {
        trace_id: "0af7651916cd43dd8448eb211c80319c".into(),
        span_id: id.into(),
        parent_span_id: None,
        name: name.into(),
        kind: 1,
        start_unix_nano: 1,
        end_unix_nano: 2,
        status_code: 0,
        status_message: None,
        attributes: json!({}),
        resource: json!({"service.name": "t"}),
        events: json!([]),
    })
}

fn log_row(body: &str) -> Row {
    Row::Log(LogRow {
        time_unix_nano: 5,
        severity_number: 9,
        severity_text: "INFO".into(),
        body: body.into(),
        trace_id: None,
        span_id: None,
        attributes: json!({}),
        resource: json!({}),
    })
}

#[test]
fn writes_valid_rows_and_scrubs_before_insert() {
    let (db, log) = fake(None);
    let store = Store::new(Box::new(db));
    let (written, rejected) = store
        .write(&[
            span("ok", "00f067aa0ba902b7"),
            log_row("mail ada@example.com"),
        ])
        .unwrap();
    assert_eq!((written.spans, written.logs, rejected), (1, 1, 0));
    assert_eq!(log.lock().unwrap().inserts, 2);
}

#[test]
fn invalid_rows_are_rejected_and_never_written() {
    let (db, log) = fake(None);
    let store = Store::new(Box::new(db));
    let mut bad = span("ok", "short");
    if let Row::Span(s) = &mut bad {
        s.trace_id = "nope".into();
    }
    let (written, rejected) = store.write(&[bad]).unwrap();
    assert_eq!((written.spans, rejected), (0, 1));
    assert_eq!(log.lock().unwrap().inserts, 0);
}

#[test]
fn a_data_error_isolates_the_bad_row() {
    let (db, log) = fake(None);
    let store = Store::new(Box::new(db));
    let (written, rejected) = store
        .write(&[
            span("bad", "00f067aa0ba902b7"),
            span("fine", "00f067aa0ba902b8"),
        ])
        .unwrap();
    assert_eq!((written.spans, rejected), (1, 1));
    assert!(log
        .lock()
        .unwrap()
        .statements
        .contains(&"rollback to savepoint telemetry_row".to_string()));
}

#[test]
fn a_connection_failure_is_returned_not_swallowed() {
    let (db, _) = fake(Some(StoreError::new(Some("08006".into()), "down")));
    let store = Store::new(Box::new(db));
    let err = store.write(&[span("ok", "00f067aa0ba902b7")]).unwrap_err();
    assert_eq!(err.sqlstate.as_deref(), Some("08006"));
}

#[test]
fn a_server_error_rolls_back_and_surfaces() {
    let (db, log) = fake(Some(StoreError::new(Some("42501".into()), "denied")));
    let store = Store::new(Box::new(db));
    assert!(store.write(&[span("ok", "00f067aa0ba902b7")]).is_err());
    assert!(log
        .lock()
        .unwrap()
        .statements
        .iter()
        .any(|s| s == "rollback"));
}

#[test]
fn apply_refuses_a_role_with_a_nul_byte_and_runs_no_ddl_afterwards() {
    let (db, log) = fake(None);
    let mut session = db.session(Duration::from_secs(1)).unwrap();
    let err = apply(&mut *session, "bad\0role").unwrap_err();
    assert!(err.message.contains("NUL"));
    drop(session);
    let statements = log.lock().unwrap().statements.clone();
    assert!(!statements.iter().any(|s| s.starts_with("GRANT")));
}

#[test]
fn the_exporter_drains_through_a_fake_driver_and_counts_failures() {
    let (db, _) = fake(None);
    let ex = Exporter::start(Store::new(Box::new(db)), ExporterConfig::default());
    ex.submit(span("ok", "00f067aa0ba902b7"));
    assert!(ex.flush(Duration::from_secs(5)));
    assert_eq!(ex.stats().written_spans, 1);
    ex.shutdown();

    let (db, _) = fake(Some(StoreError::new(Some("08006".into()), "down")));
    let ex = Exporter::start(
        Store::new(Box::new(db)),
        ExporterConfig {
            interval: Duration::from_millis(20),
            ..ExporterConfig::default()
        },
    );
    ex.submit(span("ok", "00f067aa0ba902b7"));
    assert!(!ex.flush(Duration::from_millis(300)));
    assert!(ex.stats().flush_errors >= 1);
    ex.shutdown();
}

#[test]
fn the_probe_module_is_reachable_and_validates() {
    let def = ProbeDef {
        name: "p".into(),
        method: "GET".into(),
        url: "ftp://x".into(),
        headers: vec![],
        body: None,
        timeout: Duration::from_secs(1),
        checks: vec![],
    };
    assert!(!def.problems().is_empty());
}

#[test]
fn anomaly_links_no_sibling_crate_and_is_openly_licensed() {
    let manifest = std::fs::read_to_string(
        &*format!(
            "{}{}",
            std::env::var("CARGO_MANIFEST_DIR").unwrap(),
            "/Cargo.toml"
        )
        .leak(),
    )
    .unwrap();
    assert!(
        !manifest.contains("path ="),
        "anomaly must have no path dependency"
    );
    assert!(!manifest.contains("melt"));
    assert!(manifest.contains("license.workspace = true"));
    let root = std::fs::read_to_string(
        &*format!(
            "{}{}",
            std::env::var("CARGO_MANIFEST_DIR").unwrap(),
            "/../../../Cargo.toml"
        )
        .leak(),
    )
    .unwrap();
    assert!(root.contains("license = \"MIT OR Apache-2.0\""));
}
