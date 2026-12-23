//! The Stage 5 hosting checks (`docs/engineering-strategy.md`, Stage 5 item 2; the
//! `platform-app-hosting-acceptance` feature, M7). Platform is deployed by `melt deploy` onto melt-runtime's
//! unprivileged tier with its Postgres beside it, and a real `git` client uses it.
//!
//! 1. A deployment survives a restart: the edge is killed with SIGKILL, the next `melt deploy` of the same release
//!    brings a new process up on the same image, and the repository pushed before the kill is still served from the
//!    volume and still in the deployed database.
//! 2. A deployment rolls back to the previous release: release 1 and then release 2 are good, release 3 cannot
//!    start. The run exits 1, release 2 (the previous release, not the first) is back and healthy, its repositories
//!    are served, and the deployment log ends in `rolled-back`.
//! 3. A deployment exposes tenant-scoped telemetry: two tenants deploy through melt-runtime with a telemetry sink
//!    on the `episodes` store. Each tenant's caller reads its own deploy trace by id, with every lifecycle step.
//!    The other tenant's caller reads none of it. A caller without the read role is refused.
//!
//! This third check keeps driving the runtime library in process, on the same tier, the way melt-telemetry's own
//! `runtime_spans` test does. `melt deploy` now takes a `telemetry` section and exports to Platform's collector
//! (`platform-customer-telemetry`, `tests/customer_telemetry.rs`), but no deployed run of it is observed here. The runtime emits the spans, the
//! exporter writes them to Postgres, and the query is anomaly's trace query.
//!
//! The suite runs as an ordinary user and never skips. A host that cannot give the unprivileged tier fails by name.
//! See `deploy.rs` for the tier and `common/deployed.rs` for how a run is built and torn down.

mod common;
#[path = "common/deployed.rs"]
mod deployed;
#[path = "../../melt/crates/melt-runtime/tests/support/mod.rs"]
mod support;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use deployed::*;
use melt_core::Redacted;
use melt_data::init::{default_roles_for, run, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_runtime::testchild::in_child;
use melt_runtime::testpg::{shared, Scope, DATABASE, USER};
use melt_runtime::{
    Digest, HealthCheck, Runtime, RuntimeConfig, ServiceSpec, SpanSink, TelemetryConfig, TIER_CAP,
};
use melt_telemetry::exporter::{Exporter, ExporterConfig};
use melt_telemetry::model::{Row, SpanRow};
use melt_telemetry::query::{Caller, QueryError, READ_ROLE};
use melt_telemetry::store::{apply, trace_query, Store};
use support::*;

/// Wait until `pid` is gone, so its port is free for the next process.
fn wait_gone(pid: &str) {
    let end = Instant::now() + Duration::from_secs(20);
    while std::path::Path::new(&format!("/proc/{pid}")).exists() {
        if Instant::now() >= end {
            let state = std::fs::read_to_string(format!("/proc/{pid}/status"))
                .ok()
                .and_then(|t| {
                    t.lines()
                        .find(|l| l.starts_with("State:"))
                        .map(str::to_string)
                })
                .unwrap_or_default();
            let hint = if state.contains('Z') {
                " It is a zombie: nothing reaped it. A container with no init needs `docker run --init` (AGENTS.md recipe)."
            } else {
                ""
            };
            panic!("process {pid} did not die ({state}).{hint}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_deployment_survives_a_restart_with_its_data() {
    let h = Host::new();
    let work = h.dir.join("work");
    let Secrets { token } = init_host(&h);
    let image = write_image(&h.layout, &platform_image("1")).digest;
    let release = h.spec(
        "platform-1",
        &h.seed_job(&image),
        &[h.edge(&image, &token, "")],
    );
    let run = h.deploy(&release);
    assert_eq!(run.code, 0, "{}", run.text);
    let (state, first_pid, current) = h.service(&release, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image.to_string().as_str())
    );
    let agent = push_and_clone(&h.base(), None, &work, "survivor", "before the kill\n");

    // The edge dies without warning. The record says it should run, and nothing is serving.
    // SAFETY: kill takes a pid and a signal and touches no memory.
    let killed = unsafe { libc::kill(first_pid.parse().unwrap(), libc::SIGKILL) };
    assert_eq!(killed, 0, "could not kill the edge");
    wait_gone(&first_pid);
    let down = h.service(&release, "platform");
    assert_ne!(down.0, "healthy", "a killed edge reports healthy: {down:?}");

    // The next deploy of the same release is the restart: a new process, the same image.
    let run = h.deploy(&release);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(
        run.text.contains("release platform-1 is running"),
        "{}",
        run.text
    );
    let (state, second_pid, current) = h.service(&release, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image.to_string().as_str())
    );
    assert_ne!(second_pid, first_pid, "the edge was not restarted");

    // What was pushed before the kill is served from the volume, and its row is in the database.
    clone_and_read(
        &h.base(),
        None,
        &work,
        &agent,
        "survivor",
        "survivor-after-restart",
        "before the kill\n",
    );
    let mut conn = Connection::connect(&h.db_options("superfield_app")).unwrap();
    let rows = conn
        .query(
            "select owner, name from repos where name = $1",
            &[Some("survivor")],
        )
        .unwrap();
    assert_eq!(
        rows.rows,
        vec![vec![Some("acme".to_string()), Some("survivor".to_string())]]
    );
    // And it still takes new work.
    push_and_clone(&h.base(), None, &work, "after", "after the restart\n");
    h.stop(&release);
}

#[test]
fn a_failed_release_rolls_back_to_the_previous_release_and_not_the_first() {
    let h = Host::new();
    let work = h.dir.join("work");
    let Secrets { token } = init_host(&h);
    let release = |name: &str, digest: &Digest, env: &str| {
        h.spec(name, &h.seed_job(digest), &[h.edge(digest, &token, env)])
    };
    let image1 = write_image(&h.layout, &platform_image("1")).digest;
    let image2 = write_image(&h.layout, &platform_image("2")).digest;
    let image3 = write_image(&h.layout, &platform_image("3")).digest;
    assert!(
        image1 != image2 && image2 != image3,
        "the images must differ"
    );

    let r1 = release("platform-1", &image1, "");
    assert_eq!(h.deploy(&r1).code, 0);
    let agent = push_and_clone(&h.base(), None, &work, "kept", "kept across releases\n");
    let r2 = release("platform-2", &image2, "");
    let run = h.deploy(&r2);
    assert_eq!(run.code, 0, "{}", run.text);
    assert_eq!(h.service(&r2, "platform").2, image2.to_string());

    // Release 3 cannot start. Its health check never passes.
    let broken = release(
        "platform-3-broken",
        &image3,
        "      PLATFORM_PAIRING_TTL_SECS: not-a-number\n",
    );
    let run = h.deploy(&broken);
    assert_eq!(run.code, 1, "{}", run.text);
    assert!(
        run.text.contains("platform: rolled back to"),
        "{}",
        run.text
    );
    assert!(
        run.text.contains("release platform-2 is back in place"),
        "the previous release is release 2: {}",
        run.text
    );
    assert!(
        !run.text.contains("release platform-1 is back"),
        "{}",
        run.text
    );
    let (state, _, current) = h.service(&r2, "platform");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", image2.to_string().as_str()),
        "the edge runs release 2's image, not release 3's or release 1's"
    );
    clone_and_read(
        &h.base(),
        None,
        &work,
        &agent,
        "kept",
        "kept-after-rollback",
        "kept across releases\n",
    );
    let log = fs::read_to_string(h.root.join("deploy/deployments.jsonl")).unwrap();
    assert!(log.lines().last().unwrap().contains("rolled-back"), "{log}");
    // The rolled-back run changed what the next run sees as current: release 2 again is a no-op.
    let again = h.deploy(&r2);
    assert_eq!(again.code, 0, "{}", again.text);
    assert!(again.text.contains("nothing to change"), "{}", again.text);
    h.stop(&r2);
}

/// melt-runtime's hello service, built as one static binary from its fixture. `support::hello_binary` finds the
/// fixture relative to melt-runtime's own manifest, so this crate names the path itself.
fn hello_service_image(version: &str) -> Image {
    let src = std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../melt/crates/melt-runtime/tests/fixtures/hello_service.rs");
    let out_dir = std::path::Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join(format!("hello-{}", std::process::id()));
    fs::create_dir_all(&out_dir).unwrap();
    let out = out_dir.join("hello");
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let status = std::process::Command::new(&rustc)
        .args([
            "--edition",
            "2021",
            "-C",
            "opt-level=1",
            "-C",
            "panic=abort",
        ])
        .args(["-C", "target-feature=+crt-static", "-o"])
        .arg(&out)
        .arg(&src)
        .status()
        .unwrap_or_else(|e| panic!("cannot run {rustc} to build the hello service: {e}"));
    assert!(status.success(), "building the hello service failed");
    let mut image = Image::new(vec![vec![
        Entry::Dir("bin"),
        file("bin/hello", &fs::read(&out).unwrap(), 0o755),
    ]]);
    image.entrypoint = vec!["/bin/hello".into()];
    image.env = vec![format!("HELLO_VERSION={version}"), "PATH=/bin".into()];
    image
}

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

fn pool(pg: &Scope) -> Pool {
    Pool::new(
        opts(pg, &pg.name("app_rw"), "pw", &pg.name("superfield_app")),
        2,
    )
}

#[test]
fn a_deployment_exposes_its_lifecycle_to_its_own_tenant_only() {
    let scratch = PathBuf::from(std::env::var_os("HOME").expect("HOME"))
        .join("tmp")
        .join(format!("platform-stage5-spans-{}", std::process::id()));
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
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("cache")).unwrap();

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

    let exporter = Arc::new(ToEpisodes(Exporter::start(
        Store::new(pool(&pg)),
        ExporterConfig {
            capacity: 1000,
            batch: 100,
            interval: Duration::from_secs(3600),
        },
    )));
    let layout = dir.join("layout");
    let built = write_image(&layout, &hello_service_image("a"));

    // Two tenants, each with its own runtime root and its own service. Both write to the one `episodes` store.
    let mut traces = Vec::new();
    for (tenant, name) in [("acme", "shop"), ("globex", "ledger")] {
        let rt = Runtime::open(RuntimeConfig {
            root: dir.join(format!("runtime-{tenant}")),
            cgroup_root: PathBuf::from("/sys/fs/cgroup/unused-by-this-tier"),
        })
        .unwrap_or_else(|e| panic!("{e}"))
        .with_telemetry(TelemetryConfig::new(exporter.clone(), tenant, name));
        let image = rt
            .store()
            .import_layout(&layout, &built.reference("hello"))
            .unwrap();
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut spec = ServiceSpec::new(name, image, HealthCheck::http(port, "/healthz"));
        spec.env = vec![("PORT".into(), port.to_string())];
        spec.weak_isolation_ok = true;
        spec.stop_grace = Duration::from_secs(5);
        rt.deploy(&spec).unwrap();
        assert!(exporter.0.flush(Duration::from_secs(20)));
        let rows = admin
            .query(
                "select trace_id from episodes.spans where name = 'melt.runtime.deploy' and tenant = $1",
                &[Some(tenant)],
            )
            .unwrap()
            .rows;
        assert_eq!(rows.len(), 1, "{tenant}: {rows:?}");
        traces.push((tenant, name, rows[0][0].clone().unwrap()));
        rt.stop(name).unwrap();
    }

    let q = trace_query(pool(&pg));
    for (i, (tenant, service, trace_id)) in traces.iter().enumerate() {
        let (other, _, other_trace) = &traces[1 - i];
        let trace = q
            .trace(&Caller::tenant(*tenant, [READ_ROLE]), trace_id)
            .unwrap();
        let names: Vec<&str> = trace.spans.iter().map(|s| s.name.as_str()).collect();
        for step in ["unpack", "start", "healthy", "deploy"] {
            let want = format!("melt.runtime.{step}");
            assert_eq!(
                names.iter().filter(|n| **n == want).count(),
                1,
                "{tenant}: {step} in {names:?}"
            );
        }
        assert!(trace.spans.iter().all(|s| s.trace_id == *trace_id
            && s.attributes["melt.tenant"] == *tenant
            && s.attributes["melt.service"] == *service));
        // The tenant cannot read the other tenant's trace, and the other tenant cannot read this one.
        let cross = q
            .trace(&Caller::tenant(*tenant, [READ_ROLE]), other_trace)
            .map(|t| t.spans.len());
        assert!(matches!(cross, Ok(0)), "{tenant} read {other}: {cross:?}");
        // A caller without the read role is refused outright.
        assert!(matches!(
            q.trace(&Caller::tenant(*tenant, ["other"]), trace_id),
            Err(QueryError::Forbidden(_))
        ));
    }
    drop(admin);
    let _ = fs::remove_dir_all(&dir);
}
