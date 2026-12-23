//! `melt telemetry trace` as a real process against real Postgres. Covers the acceptance criteria (one
//! trace's spans and logs come back joined by trace id, across tiers), the authority paths (no read role, a
//! tenant-bound caller, a database role without the grant), and the failure paths (a malformed id, an unknown
//! id, a bad flag, and missing database settings). These runs reach Postgres over TCP with a password, so they set
//! the lower-security opt-in `MELT_DB_CREDENTIALS=ccsd-env-lower-security`.

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::ConnectOptions;
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_telemetry::collector::seed;
use melt_telemetry::model::{LogRow, Row, SpanRow, TENANT_KEY};
use melt_telemetry::query::READ_ROLE;
use melt_telemetry::store::Store;
use serde_json::{json, Value};
use std::process::{Command, Output};

const TRACE_A: &str = "0123456789abcdef0123456789abcdef";
const TRACE_B: &str = "fedcba98fedcba98fedcba98fedcba98";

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

fn resource(service: &str, tenant: &str) -> Value {
    json!({ "service.name": service, TENANT_KEY: tenant })
}

fn span(trace: &str, n: u64, parent: Option<u64>, start: i64, service: &str, tenant: &str) -> Row {
    Row::Span(SpanRow {
        trace_id: trace.into(),
        span_id: format!("{n:016x}"),
        parent_span_id: parent.map(|p| format!("{p:016x}")),
        name: format!("step-{n}"),
        kind: 1,
        start_unix_nano: start,
        end_unix_nano: start + 1_000,
        status_code: 0,
        status_message: None,
        attributes: json!({ "workctl.step": n }),
        resource: resource(service, tenant),
        events: json!([]),
    })
}

fn log(trace: &str, n: u64, time: i64, body: &str, service: &str, tenant: &str) -> Row {
    Row::Log(LogRow {
        time_unix_nano: time,
        severity_number: 9,
        severity_text: "INFO".into(),
        body: body.into(),
        trace_id: Some(trace.into()),
        span_id: Some(format!("{n:016x}")),
        attributes: json!({}),
        resource: resource(service, tenant),
    })
}

/// Roles from `melt-data`, the `episodes` schema seeded for `app_rw`, a login role with no grant on it, and two
/// tenants' telemetry: trace A spans three tiers under `loop-dev`, trace B belongs to `loop-ci`.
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
    let db = pg.name("superfield_app");
    seed(&opts(&pg, USER, &pg.password, &db), &pg.name("app_rw")).unwrap();
    let nogrant = pg.name("nogrant");
    pg.psql(&format!("create role {nogrant} login password 'pw'"))
        .unwrap();
    pg.psql(&format!("grant connect on database {db} to {nogrant}"))
        .unwrap();

    let store = Store::new(melt_pg::Pool::new(
        opts(&pg, &pg.name("app_rw"), "pw", &db),
        1,
    ));
    let (written, rejected) = store
        .write(&[
            span(TRACE_A, 3, Some(2), 300, "ci-runner", "loop-dev"),
            span(TRACE_A, 1, None, 100, "app", "loop-dev"),
            span(TRACE_A, 2, Some(1), 200, "worker", "loop-dev"),
            span(TRACE_B, 9, None, 100, "app", "loop-ci"),
            log(TRACE_A, 2, 250, "worker started", "worker", "loop-dev"),
            log(TRACE_A, 1, 150, "request in", "app", "loop-dev"),
            log(TRACE_B, 9, 150, "other tenant", "app", "loop-ci"),
        ])
        .unwrap();
    assert_eq!((written.spans, written.logs, rejected), (4, 3, 0));
    pg
}

/// `user` is a role stem, such as `app_rw`. It runs as the scope's role of that name, in the scope's database, over
/// TCP with a password, so in the lower-security opt-in. `tests/telemetry_broker.rs` covers the default broker mode.
fn melt(pg: &Scope, user: &str, scopes: &str, args: &[&str]) -> Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .arg("telemetry")
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("MELT_DB_HOST", pg.host)
        .env("MELT_DB_PORT", pg.port.to_string())
        .env("MELT_DB_USER", pg.name(user))
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_PASSWORD", "pw")
        .env("MELT_DB_NAME", pg.name("superfield_app"))
        .env("MELT_OPERATOR_SCOPES", scopes)
        .output()
        .unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn trace_json(o: &Output) -> Value {
    assert!(o.status.success(), "stderr: {}", err(o));
    serde_json::from_str(out(o).trim()).unwrap()
}

#[test]
fn trace_returns_spans_and_logs_joined_by_trace_id_and_refuses_callers_without_the_read_role() {
    let pg = setup();
    let scopes = format!("runbook.step,{READ_ROLE}");

    // Acceptance: one trace, three tiers, two logs, in time order, as one JSON object.
    let o = melt(&pg, "app_rw", &scopes, &["trace", "--raw", TRACE_A]);
    let j = trace_json(&o);
    assert_eq!(j["trace_id"], TRACE_A);
    assert_eq!(j["truncated"], false);
    let services: Vec<&str> = j["spans"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["resource"]["service.name"].as_str().unwrap())
        .collect();
    assert_eq!(services, ["app", "worker", "ci-runner"]);
    assert_eq!(j["spans"][1]["parent_span_id"], format!("{:016x}", 1));
    assert_eq!(j["spans"][2]["attributes"]["workctl.step"], 3);
    let bodies: Vec<&str> = j["logs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["body"].as_str().unwrap())
        .collect();
    assert_eq!(bodies, ["request in", "worker started"]);
    assert!(j["logs"]
        .as_array()
        .unwrap()
        .iter()
        .all(|l| l["trace_id"] == TRACE_A));
    // Uppercase input is folded to the stored id.
    let j = trace_json(&melt(
        &pg,
        "app_rw",
        &scopes,
        &["trace", "--raw", &TRACE_A.to_uppercase()],
    ));
    assert_eq!(j["spans"].as_array().unwrap().len(), 3);

    // Authority: no read role is refused, with nothing on stdout, whatever else the operator holds.
    for scopes in ["", "runbook.step", "telemetry.write", "TELEMETRY.READ"] {
        let o = melt(&pg, "app_rw", scopes, &["trace", "--raw", TRACE_A]);
        assert_eq!(o.status.code(), Some(3), "scopes {scopes:?}: {}", err(&o));
        assert!(
            err(&o).contains("refused") && err(&o).contains(READ_ROLE),
            "{}",
            err(&o)
        );
        assert_eq!(out(&o), "");
    }

    // Authority: a tenant-bound caller sees its own trace and nothing of the other tenant's.
    let j = trace_json(&melt(
        &pg,
        "app_rw",
        &scopes,
        &["trace", "--raw", TRACE_A, "--tenant", "loop-dev"],
    ));
    assert_eq!(j["spans"].as_array().unwrap().len(), 3);
    let o = melt(
        &pg,
        "app_rw",
        &scopes,
        &["trace", "--raw", TRACE_B, "--tenant", "loop-dev"],
    );
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    assert!(
        err(&o).contains("no span or log carries trace"),
        "{}",
        err(&o)
    );
    let j = trace_json(&melt(
        &pg,
        "app_rw",
        &scopes,
        &["trace", "--raw", TRACE_B, "--tenant", "loop-ci"],
    ));
    assert_eq!(j["logs"][0]["body"], "other tenant");

    // Authority: a database role without the grant is refused the same way, even with the read role.
    let o = melt(&pg, "nogrant", &scopes, &["trace", "--raw", TRACE_A]);
    assert_eq!(o.status.code(), Some(3), "{}", err(&o));
    assert!(
        err(&o).contains("refused") && err(&o).contains("42501"),
        "{}",
        err(&o)
    );
    assert_eq!(out(&o), "");

    // Bound: a trace over --max-rows is truncated and says so.
    let j = trace_json(&melt(
        &pg,
        "app_rw",
        &scopes,
        &["trace", "--raw", TRACE_A, "--max-rows", "2"],
    ));
    assert_eq!(j["truncated"], true);
    assert_eq!(j["spans"].as_array().unwrap().len(), 2);

    // Failure: unknown id, malformed id, bad flag.
    let o = melt(&pg, "app_rw", &scopes, &["trace", "--raw", &"c".repeat(32)]);
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    let o = melt(&pg, "app_rw", &scopes, &["trace", "--raw", "not-a-trace"]);
    assert_eq!(o.status.code(), Some(2), "{}", err(&o));
    assert!(err(&o).contains("32 lowercase hex"), "{}", err(&o));
    let o = melt(
        &pg,
        "app_rw",
        &scopes,
        &["trace", "--raw", TRACE_A, "--bogus"],
    );
    assert_eq!(o.status.code(), Some(2), "{}", err(&o));
    assert!(
        err(&o).contains("usage: melt telemetry trace"),
        "{}",
        err(&o)
    );
    let o = melt(&pg, "app_rw", &scopes, &["spans", TRACE_A]);
    assert_eq!(o.status.code(), Some(2), "{}", err(&o));

    // Failure: the database is unreachable, which is an error and not a refusal.
    let o = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .args(["telemetry", "trace", "--raw", TRACE_A])
        .env_clear()
        .env("MELT_DB_HOST", "127.0.0.1")
        .env("MELT_DB_PORT", "1")
        .env("MELT_DB_USER", pg.name("app_rw"))
        .env("MELT_DB_CREDENTIALS", "ccsd-env-lower-security")
        .env("MELT_DB_PASSWORD", "pw")
        .env("MELT_DB_NAME", pg.name("superfield_app"))
        .env("MELT_OPERATOR_SCOPES", &scopes)
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2), "{}", err(&o));
    assert!(err(&o).starts_with("error: store:"), "{}", err(&o));
}
