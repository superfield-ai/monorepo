//! Telemetry storage and export against real Postgres.

use melt_core::{Config, Redacted};
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_telemetry::exporter::{Exporter, ExporterConfig, DISABLE_KEY};
use melt_telemetry::model::{LogRow, Row, SpanRow};
use melt_telemetry::store::{apply, Store};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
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

fn setup() -> Scope {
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
    apply(&mut admin(&pg), &pg.name("app_rw")).unwrap();
    pg
}

fn admin(pg: &Scope) -> Connection {
    Connection::connect(&opts(pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap()
}

fn store(pg: &Scope) -> Store {
    Store::new(Pool::new(
        opts(pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
        2,
    ))
}

fn span(n: u64) -> SpanRow {
    SpanRow {
        trace_id: format!("{n:032x}"),
        span_id: format!("{n:016x}"),
        parent_span_id: None,
        name: format!("op-{n}"),
        kind: 2,
        start_unix_nano: 1_000 + n as i64,
        end_unix_nano: 2_000 + n as i64,
        status_code: 1,
        status_message: None,
        attributes: json!({"http.method": "GET"}),
        resource: json!({"service.name": "t", "melt.tier": "app"}),
        events: json!([]),
    }
}

fn log(n: u64) -> LogRow {
    LogRow {
        time_unix_nano: 5_000 + n as i64,
        severity_number: 9,
        severity_text: "INFO".into(),
        body: format!("hello {n}"),
        trace_id: Some(format!("{n:032x}")),
        span_id: Some(format!("{n:016x}")),
        attributes: json!({}),
        resource: json!({"melt.tier": "app"}),
    }
}

fn count(pg: &Scope, table: &str) -> i64 {
    admin(pg)
        .query(&format!("select count(*)::text from episodes.{table}"), &[])
        .unwrap()
        .rows[0][0]
        .as_deref()
        .unwrap()
        .parse()
        .unwrap()
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn store_scrubs_validates_dedupes_and_joins_logs_to_spans() {
    let pg = setup();
    let st = store(&pg);
    let mut leaky = span(1);
    leaky.attributes = json!({"user.email": "ada@example.com", "note": "call ada@example.com re 123-45-6789", "http.route": "/orders"});
    leaky.events = json!([{"name": "auth", "attributes": {"Authorization": "Bearer abc.def"}}]);
    let mut bad = span(2);
    bad.trace_id = "nope".into();
    let mut leaky_log = log(1);
    leaky_log.body = "card 4111 1111 1111 1111 declined for ada@example.com".into();

    let (w, rejected) = st
        .write(&[
            Row::Span(leaky.clone()),
            Row::Span(bad),
            Row::Log(leaky_log),
        ])
        .unwrap();
    assert_eq!((w.spans, w.logs, rejected), (1, 1, 1));

    // No PII at rest, in any column.
    let dump = admin(&pg)
        .query("select coalesce(string_agg(attributes::text || events::text || name, '|'), '') || (select coalesce(string_agg(body || attributes::text, '|'), '') from episodes.logs) from episodes.spans", &[])
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    for leak in ["ada@example.com", "123-45-6789", "4111", "abc.def"] {
        assert!(!dump.contains(leak), "{leak} leaked: {dump}");
    }
    assert!(dump.contains("/orders"), "harmless attributes survive");

    // Idempotent: the same span again writes nothing new.
    let (again, _) = st.write(&[Row::Span(leaky)]).unwrap();
    assert_eq!(again.spans, 0);
    assert_eq!(count(&pg, "spans"), 1);

    // Logs join to spans on trace_id in one query (OBS-C-004).
    let joined = admin(&pg).query("select s.name, l.severity_text from episodes.logs l join episodes.spans s using (trace_id)", &[]).unwrap().rows;
    assert_eq!(joined, vec![vec![Some("op-1".into()), Some("INFO".into())]]);
}

#[test]
fn one_rejected_database_row_does_not_block_or_duplicate_its_batch() {
    let pg = setup();
    admin(&pg)
        .batch_execute(
            "alter table episodes.logs add constraint short_body check (length(body) <= 8)",
        )
        .unwrap();
    let st = store(&pg);
    let mut bad = log(2);
    bad.body = "this is too long".into();
    let (written, rejected) = st
        .write(&[
            Row::Span(span(1)),
            Row::Log(log(1)),
            Row::Log(bad),
            Row::Log(log(3)),
        ])
        .unwrap();
    assert_eq!((written.spans, written.logs, rejected), (1, 2, 1));
    assert_eq!((count(&pg, "spans"), count(&pg, "logs")), (1, 2));
}

#[test]
fn shutdown_stops_after_the_first_failed_batch() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let ex = Exporter::start(
        Store::new(Pool::new(
            ConnectOptions {
                host: "127.0.0.1".into(),
                port,
                user: "app_rw".into(),
                password: Redacted::new("pw".into()),
                database: "superfield_app".into(),
                timeout: Some(Duration::from_millis(100)),
                statement_timeout: None,
            },
            1,
        )),
        ExporterConfig {
            capacity: 3,
            batch: 1000,
            interval: Duration::from_secs(3600),
        },
    );
    for n in 1..=3 {
        ex.submit(Row::Log(log(n)));
    }
    wait_for("the capacity-sized batch attempt", || {
        ex.stats().flush_errors > 0
    });
    let start = Instant::now();
    ex.shutdown();
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn indexes_and_the_app_role_boundary() {
    let pg = setup();
    let idx = admin(&pg)
        .query("select string_agg(indexname, ',' order by indexname) from pg_indexes where schemaname = 'episodes'", &[])
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    for needed in [
        "logs_trace",
        "spans_status_error",
        "spans_start",
        "spans_pkey",
    ] {
        assert!(idx.contains(needed), "missing {needed}: {idx}");
    }
    // Re-applying is a no-op.
    apply(&mut admin(&pg), &pg.name("app_rw")).unwrap();
    // The app role reads, writes, and deletes telemetry but cannot change the schema.
    let mut app = Connection::connect(&opts(
        &pg,
        &pg.name("app_rw"),
        "pw",
        &pg.name("superfield_app"),
    ))
    .unwrap();
    store(&pg).write(&[Row::Span(span(3))]).unwrap();
    assert_eq!(
        app.query("select count(*)::text from episodes.spans", &[])
            .unwrap()
            .rows[0][0]
            .as_deref(),
        Some("1")
    );
    app.query(
        "insert into episodes.analysis_cursor (name, last_unix_nano) values ('errors', 5)",
        &[],
    )
    .unwrap();
    for sql in [
        "alter table episodes.spans add column x int",
        "drop table episodes.logs",
        "create table episodes.sneaky (x int)",
        "truncate episodes.spans",
    ] {
        assert_eq!(
            app.query(sql, &[]).err().unwrap().sqlstate(),
            Some("42501"),
            "{sql}"
        );
    }
}

#[test]
fn prune_removes_only_old_telemetry() {
    let pg = setup();
    let st = store(&pg);
    st.write(&[
        Row::Span(span(1)),
        Row::Span(span(900_000)),
        Row::Log(log(1)),
        Row::Log(log(900_000)),
    ])
    .unwrap();
    let removed = st.prune_before(10_000).unwrap();
    assert_eq!((removed.spans, removed.logs), (1, 1));
    assert_eq!((count(&pg, "spans"), count(&pg, "logs")), (1, 1));
}

#[test]
fn exporter_flushes_on_batch_size_flush_call_and_shutdown() {
    let pg = setup();
    // An hour-long interval proves the batch-size trigger, not the timer, does the first write.
    let ex = Exporter::start(
        store(&pg),
        ExporterConfig {
            capacity: 1000,
            batch: 5,
            interval: Duration::from_secs(3600),
        },
    );
    for n in 1..=5 {
        assert!(ex.submit(Row::Span(span(n))));
    }
    wait_for("the batch-size flush", || count(&pg, "spans") == 5);

    // Fewer than a batch waits until flush is called.
    ex.submit(Row::Log(log(1)));
    ex.submit(Row::Log(log(2)));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        count(&pg, "logs"),
        0,
        "below the batch size and before the interval, nothing is written"
    );
    assert!(ex.flush(Duration::from_secs(20)));
    assert_eq!(count(&pg, "logs"), 2);

    // Shutdown writes what is left.
    ex.submit(Row::Span(span(10)));
    ex.submit(Row::Span(span(11)));
    let stats_before = ex.stats();
    ex.shutdown();
    assert_eq!(count(&pg, "spans"), 7);
    assert_eq!(stats_before.dropped, 0);
}

#[test]
fn a_capacity_sized_batch_drains_and_submit_never_blocks() {
    let pg = setup();
    let ex = Exporter::start(
        store(&pg),
        ExporterConfig {
            capacity: 3,
            batch: 1000,
            interval: Duration::from_secs(3600),
        },
    );
    let started = Instant::now();
    let kept: Vec<bool> = (1..=6).map(|n| ex.submit(Row::Span(span(n)))).collect();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "submit must not block"
    );
    assert!(kept[..3].iter().all(|kept| *kept));
    assert!(ex.flush(Duration::from_secs(20)));
    let s = ex.stats();
    assert_eq!(s.submitted, 6);
    assert_eq!(s.dropped, kept.iter().filter(|kept| !**kept).count() as u64);
    assert_eq!(s.written_spans + s.dropped, 6);
    assert_eq!(count(&pg, "spans") as u64, s.written_spans);
}

#[test]
fn failed_writes_keep_the_rows_and_a_later_flush_delivers_them() {
    let pg = setup();
    let ex = Exporter::start(
        store(&pg),
        ExporterConfig {
            capacity: 100,
            batch: 100,
            interval: Duration::from_millis(100),
        },
    );
    // Break writes the way a real outage would: the app role loses INSERT.
    admin(&pg)
        .batch_execute(&format!(
            "revoke insert on episodes.spans from {}",
            pg.name("app_rw")
        ))
        .unwrap();
    for n in 1..=4 {
        ex.submit(Row::Span(span(n)));
    }
    wait_for("a recorded flush error", || ex.stats().flush_errors >= 1);
    assert_eq!(count(&pg, "spans"), 0);
    assert_eq!(ex.stats().dropped, 0, "failed rows are kept, not dropped");
    // Restore and confirm every row arrives, once.
    admin(&pg)
        .batch_execute(&format!(
            "grant insert on episodes.spans to {}",
            pg.name("app_rw")
        ))
        .unwrap();
    wait_for("the retry to land", || count(&pg, "spans") == 4);
    assert!(ex.flush(Duration::from_secs(20)));
    assert_eq!(count(&pg, "spans"), 4);
    assert_eq!(ex.stats().written_spans, 4);
}

#[test]
fn the_disable_guard_builds_no_store_and_writes_nothing() {
    let pg = setup();
    let built = AtomicBool::new(false);
    let off = Config::from_pairs([(DISABLE_KEY, "1")]);
    let ex = Exporter::from_config(
        &off,
        || {
            built.store(true, Ordering::SeqCst);
            store(&pg)
        },
        ExporterConfig::default(),
    );
    assert!(!ex.is_enabled());
    assert!(
        !built.load(Ordering::SeqCst),
        "the store must not even be constructed"
    );
    for n in 1..=10 {
        ex.submit(Row::Span(span(n)));
        ex.submit(Row::Log(log(n)));
    }
    assert!(ex.flush(Duration::from_secs(1)));
    assert_eq!(ex.stats(), Default::default());
    ex.shutdown();
    assert_eq!(
        (count(&pg, "spans"), count(&pg, "logs")),
        (0, 0),
        "zero rows"
    );

    // Not set, or set to an empty string: telemetry is on.
    for on in [Config::default(), Config::from_pairs([(DISABLE_KEY, "")])] {
        let ex = Exporter::from_config(&on, || store(&pg), ExporterConfig::default());
        assert!(ex.is_enabled());
        ex.shutdown();
    }
}

#[test]
fn one_trace_id_runs_from_the_request_header_through_tracing_into_the_database() {
    use melt_telemetry::bridge::{context_of, TelemetryLayer};
    use tracing_subscriber::layer::SubscriberExt;

    let pg = setup();
    let ex = std::sync::Arc::new(Exporter::start(
        store(&pg),
        ExporterConfig {
            capacity: 1000,
            batch: 100,
            interval: Duration::from_secs(3600),
        },
    ));
    let sub = tracing_subscriber::Registry::default().with(TelemetryLayer::new(
        ex.clone(),
        "app",
        "orders",
    ));
    let incoming = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let (response_header, tagged) = tracing::subscriber::with_default(sub, || {
        let span = tracing::info_span!("request", traceparent = incoming, otel.kind = "server");
        let _g = span.enter();
        tracing::info!("charged ada@example.com");
        let ctx = context_of(&span).unwrap();
        (ctx.to_header(), ctx.tag_query("select 1::text"))
    });
    // The tagged query is real SQL to Postgres.
    let ran = admin(&pg).query(&tagged, &[]).unwrap().rows;
    assert_eq!(ran, vec![vec![Some("1".into())]]);
    assert!(ex.flush(Duration::from_secs(20)));

    let rows = admin(&pg)
        .query(
            "select s.trace_id, s.parent_span_id, s.kind::text, l.body from episodes.logs l join episodes.spans s using (trace_id)",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0][0].as_deref(),
        Some("4bf92f3577b34da6a3ce929d0e0e4736")
    );
    assert_eq!(rows[0][1].as_deref(), Some("00f067aa0ba902b7"));
    assert_eq!(rows[0][2].as_deref(), Some("2"));
    let body = rows[0][3].clone().unwrap();
    assert!(!body.contains("ada@example.com"), "{body}");
    assert!(response_header.contains("4bf92f3577b34da6a3ce929d0e0e4736"));
}

#[test]
fn hostile_rows_leave_no_personal_data_in_any_column_of_either_table() {
    let pg = setup();
    let st = store(&pg);
    let email = "ada.lovelace@example.com";
    let mut s = span(50);
    s.name = format!("GET /users/{email}");
    s.status_message = Some(format!("failed for {email} with card 4111111111111111"));
    s.attributes = json!({
        "url": "https://x.test/cb?access_token=abc123def456&email=ada.lovelace%40example.com",
        "headers": "Cookie: sid=abc123def; theme=dark\nAuthorization: Basic YWRhOnB3ZA==",
        "body": "{\"password\":\"hunter2-secret\",\"n\":1}",
        "amount": 4111111111111111u64,
        "ada.lovelace@example.com": 1,
        "jwt": "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJhZGEifQ.c2lnbmF0dXJlMTIzNDU2",
    });
    s.events = json!([{"name": "auth", "attributes": {"X-Api-Key": "k_abcdef123456", "note": format!("Login {{ password: \"hunter2-secret\" }} for {email}")}}]);
    let mut l = log(50);
    l.body = format!("panic: called unwrap on Err(Account {{ email: \"{email}\" }}) ssn 123-45-6789\n-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\n-----END PRIVATE KEY-----");
    l.attributes = json!({"error": format!("login failed for {email}"), "key": "sk_live_4eC39HqLyjWDarjtT1zdp7dc"});
    let (w, rejected) = st.write(&[Row::Span(s), Row::Log(l)]).unwrap();
    assert_eq!((w.spans, w.logs, rejected), (1, 1, 0));

    let dump = admin(&pg)
        .query(
            "select coalesce((select string_agg(name || coalesce(status_message, '') || attributes::text || events::text || resource::text, '|') from episodes.spans), '') || '|' || coalesce((select string_agg(body || attributes::text || resource::text, '|') from episodes.logs), '')",
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    for leak in [
        "ada.lovelace",
        "example.com",
        "4111111111111111",
        "abc123def",
        "YWRhOnB3ZA",
        "hunter2",
        "c2lnbmF0dXJl",
        "k_abcdef123456",
        "123-45-6789",
        "MIIEvQIBADANBg",
        "sk_live_4eC39",
        "ada%40",
    ] {
        assert!(!dump.contains(leak), "{leak} reached the database: {dump}");
    }
    assert!(dump.contains("[redacted]"), "the rows were written: {dump}");
    assert!(
        dump.contains("GET /users/")
            && dump.contains("login failed for")
            && dump.contains("melt.tier"),
        "harmless text around the secrets survives: {dump}"
    );
}

/// A model call's settle span, with the attributes `melt_inference::span` writes, keeps its token counts when read back
/// from `episodes.spans`. A bearer token under the same kind of key and an `access_token` count are still redacted
/// (melt/docs/design/telemetry.md, "Token counts").
#[test]
fn a_model_span_keeps_its_token_counts_in_the_episodes_store() {
    let pg = setup();
    let st = store(&pg);
    let mut call = span(7);
    call.name = "melt.inference.call".into();
    call.attributes = json!({
        "gen_ai.provider.name": "anthropic",
        "gen_ai.request.model": "model-a",
        "gen_ai.request.max_tokens": 10,
        "gen_ai.usage.input_tokens": 1234,
        "gen_ai.usage.output_tokens": 567,
        "gen_ai.usage.cache_read.input_tokens": "Bearer sk_live_123456789012abcdef",
        "access_token": 98765,
        "superfield.inference.settled_micros": 105,
    });
    let (w, rejected) = st.write(&[Row::Span(call)]).unwrap();
    assert_eq!((w.spans, rejected), (1, 0));

    let text = admin(&pg)
        .query(
            "select attributes::text from episodes.spans where name = 'melt.inference.call'",
            &[],
        )
        .unwrap()
        .rows[0][0]
        .clone()
        .unwrap();
    let attrs: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(attrs["gen_ai.usage.input_tokens"], 1234, "{text}");
    assert_eq!(attrs["gen_ai.usage.output_tokens"], 567, "{text}");
    assert_eq!(attrs["gen_ai.request.max_tokens"], 10, "{text}");
    assert_eq!(attrs["superfield.inference.settled_micros"], 105, "{text}");
    assert_eq!(
        attrs["gen_ai.usage.cache_read.input_tokens"], "[redacted]",
        "{text}"
    );
    assert_eq!(attrs["access_token"], "[redacted]", "{text}");
    assert!(
        !text.contains("sk_live") && !text.contains("98765"),
        "{text}"
    );
}
