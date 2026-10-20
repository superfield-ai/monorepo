//! The runtime's lifecycle spans, through the buffered exporter into the `episodes` store, and back out of
//! `anomaly`'s trace query by trace id, scoped to the tenant.

#[path = "../../melt-runtime/tests/support/mod.rs"]
mod support;

use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testchild::in_child;
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_runtime::{
    HealthCheck, Runtime, RuntimeConfig, ServiceSpec, SpanSink, TelemetryConfig, TIER_CAP,
};
use melt_telemetry::exporter::{Exporter, ExporterConfig};
use melt_telemetry::model::{Row, SpanRow};
use melt_telemetry::query::{Caller, QueryError, READ_ROLE};
use melt_telemetry::store::{apply, trace_query, Store};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use support::*;

/// The seam `melt-runtime` owns, on the exporter that writes to `episodes`.
struct ToEpisodes(Exporter);

impl SpanSink for ToEpisodes {
    fn emit(&self, span: SpanRow) {
        self.0.submit(Row::Span(span));
    }
}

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
    let mut admin =
        Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap();
    apply(&mut admin, &pg.name("app_rw")).unwrap();
    pg
}

fn pool(pg: &Scope) -> Pool {
    Pool::new(
        opts(pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
        2,
    )
}

#[test]
fn the_spans_of_one_deploy_come_back_together_by_trace_id_scoped_to_the_tenant() {
    let scratch = PathBuf::from(std::env::var_os("HOME").expect("HOME"))
        .join("tmp")
        .join(format!("melt-runtime-spans-{}", std::process::id()));
    if !in_child(|c| {
        c.env("XDG_CACHE_HOME", scratch.join("cache"))
            .env(TIER_CAP, "unprivileged");
    }) {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("XDG_CACHE_HOME").unwrap())
        .parent()
        .unwrap()
        .to_path_buf();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("cache")).unwrap();

    let pg = setup();
    let exporter = Arc::new(ToEpisodes(Exporter::start(
        Store::new(pool(&pg)),
        ExporterConfig {
            capacity: 1000,
            batch: 100,
            interval: Duration::from_secs(3600),
        },
    )));
    let rt = Runtime::open(RuntimeConfig {
        root: dir.join("runtime"),
        cgroup_root: PathBuf::from("/sys/fs/cgroup/unused-by-this-tier"),
    })
    .unwrap_or_else(|e| panic!("{e}"))
    .with_telemetry(TelemetryConfig::new(exporter.clone(), "acme", "shop"));
    let layout = dir.join("layout");
    let built = write_image(&layout, &hello_image("a"));
    let image = rt
        .store()
        .import_layout(&layout, &built.reference("hello"))
        .unwrap();
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut spec = ServiceSpec::new("hello", image, HealthCheck::http(port, "/healthz"));
    spec.env = vec![("PORT".into(), port.to_string())];
    spec.weak_isolation_ok = true;
    spec.stop_grace = Duration::from_secs(5);
    rt.deploy(&spec).unwrap();
    assert!(exporter.0.flush(Duration::from_secs(20)));

    // Find the deploy's trace id from the database, then read the whole trace back through `anomaly`.
    let mut admin =
        Connection::connect(&opts(&pg, USER, &pg.password, &pg.name("superfield_app"))).unwrap();
    let rows = admin
        .query(
            "select trace_id from episodes.spans where name = 'melt.runtime.deploy' and tenant = 'acme'",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let trace_id = rows[0][0].clone().unwrap();

    let q = trace_query(pool(&pg));
    let trace = q
        .trace(&Caller::tenant("acme", [READ_ROLE]), &trace_id)
        .unwrap();
    let names: Vec<&str> = trace.spans.iter().map(|s| s.name.as_str()).collect();
    for step in ["unpack", "start", "healthy", "deploy"] {
        let name = format!("melt.runtime.{step}");
        assert_eq!(
            names.iter().filter(|n| **n == name).count(),
            1,
            "{step} in {names:?}"
        );
    }
    assert_eq!(trace.spans.len(), 4, "{names:?}");
    for s in &trace.spans {
        let problems = melt_telemetry::conventions::check_span(s);
        assert!(
            problems.is_empty(),
            "{}: {}",
            s.name,
            melt_telemetry::conventions::report(&problems)
        );
    }
    assert!(trace.spans.iter().all(|s| s.trace_id == trace_id));
    assert!(trace
        .spans
        .iter()
        .all(|s| s.attributes["melt.service"] == "hello" && s.attributes["melt.tenant"] == "acme"));

    // Another tenant sees nothing of it.
    let other = q
        .trace(&Caller::tenant("globex", [READ_ROLE]), &trace_id)
        .map(|t| t.spans.len());
    assert!(matches!(other, Ok(0)), "{other:?}");
    assert!(matches!(
        q.trace(&Caller::tenant("acme", ["other"]), &trace_id),
        Err(QueryError::Forbidden(_))
    ));
    rt.stop("hello").unwrap();
    drop(rt);
    let _ = std::fs::remove_dir_all(&dir);
}
