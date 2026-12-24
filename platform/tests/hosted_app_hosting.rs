//! Customer apps hosted on the host-neutral target (feature `platform-app-hosting-on-hosted-platform`, the M7 exit,
//! owner decision of 15 November 2026: the production host is optional and swappable,
//! `docs/engineering-strategy.md`, "Optional external items").
//!
//! `melt deploy` runs Platform on the HOST TARGET of `common/host_target.rs`: the edge binds every address, its
//! certificate comes from a deploy-configured authority, and clients reach it over TLS with verification on.
//! Two tenants then each have a customer app, a real process in a digest-pinned image (`fixtures/hosted_customer_app.rs`)
//! that `melt deploy` runs beside the edge. Each app exports its own spans to the Platform's collector over TLS,
//! trusting only the deploy's authority, with the ingest token of the incarnation Platform enrolled for its
//! tenant. The one run:
//!
//! 1. Platform is deployed alone. Two tenants claim an agent through the `sf` CLI, enable the `app` service of a
//!    project, and enroll a deployment with the `collector` egress. Each gets an ingest token once.
//! 2. The release `apphost-v1` adds the two customer apps. Each tenant reads its own app's spans through the
//!    public telemetry API.
//! 3. A host restart: every workload process (the edge and both apps) is killed with SIGKILL, and the same release
//!    is deployed again. New processes serve, the data and the enrollments survived, and each tenant reads the spans
//!    of both incarnations.
//! 4. A broken release (`apphost-v2-broken`, one app's health route answers 503) is rolled back by its health
//!    check. The previous release is back in place, the other app and the edge were not touched, and the tenant
//!    reads the rolled-back release's new process.
//! 5. Defeat run, inside the same test: each tenant tries to read the other's telemetry by project, by trace id, by
//!    log and by metric, and every attempt is refused (404, audited as `telemetry.query_denied`). A bootstrap
//!    token cannot read telemetry at all. The tests that prove a tenant reads its own spans in steps 2 to 4 show the
//!    refusals are not a blind query.
//!
//! The `HOST-TARGET-RECORD` line names the target and the tier. Not proven here: a run at a real production
//! address, a non-loopback target unless `PLATFORM_HOST_TARGET_ADDR` names one, and Platform's own deploy executor
//! launching the customer app (its provider is a fixture in `deploy_requests.rs`, and the real native server mounts
//! no volume yet). The apps here are launched by `melt deploy`, the runtime Platform itself runs on. The test runs as
//! an ordinary user on the unprivileged tier and never skips.

mod common;
#[path = "common/deployed.rs"]
mod deployed;
#[allow(dead_code)]
#[path = "common/host_target.rs"]
mod host_target;
#[path = "../../melt/crates/melt-runtime/tests/support/mod.rs"]
mod support;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::acceptance::{tenants, Target};
use common::ccsd::Ccsd;
use deployed::*;
use host_target::*;
use melt_runtime::Digest;
use serde_json::{json, Value};
use support::*;

/// The image of a customer app: Platform's image (the libraries the app needs are already in it) with the app's
/// binary added, and the app as the entrypoint. `release` makes each release's digest its own.
fn app_image(release: &str) -> Image {
    let app = PathBuf::from(
        &*std::env::var("CARGO_BIN_EXE_hosted-customer-app")
            .unwrap()
            .leak(),
    );
    let mut image = platform_image(&format!("app-{release}"));
    image.layers.push(vec![file(
        "usr/bin/hosted-customer-app",
        &fs::read(&app).unwrap(),
        0o755,
    )]);
    image.entrypoint = vec!["/usr/bin/hosted-customer-app".into()];
    image
}

/// One tenant of the run: a claimed agent, its project, the trace its app joins, and the ingest token.
struct Tenant {
    name: &'static str,
    token: String,
    id: String,
    project: String,
    trace: String,
    ingest: PathBuf,
    port: PortLease,
}

fn enroll_tenant(
    h: &Host,
    api: &Target,
    ccsd: &Ccsd,
    sf: &Path,
    name: &'static str,
    trace: &str,
) -> Tenant {
    let agent = tenants::enroll(api, sf, ccsd, &h.scratch, name);
    let ok = |r: common::acceptance::Reply, want: u16| {
        assert_eq!(r.status, want, "{name}: {}", r.text());
        r.json()
    };
    let p = ok(
        api.call(
            "POST",
            "/v1/projects",
            Some(&agent.token),
            Some(&json!({ "name": name })),
        ),
        201,
    );
    let project = p["project_id"].as_str().unwrap().to_string();
    ok(
        api.call(
            "POST",
            &format!("/v1/projects/{project}/services/app/enable"),
            Some(&agent.token),
            None,
        ),
        200,
    );
    // No collector grant mints nothing, so the egress is explicit.
    let refused = api.call(
        "POST",
        &format!("/v1/projects/{project}/deployments"),
        Some(&agent.token),
        Some(&json!({ "name": "web" })),
    );
    assert_eq!(refused.status, 409, "{}", refused.text());
    let dep = ok(
        api.call(
            "POST",
            &format!("/v1/projects/{project}/deployments"),
            Some(&agent.token),
            Some(&json!({ "name": "web", "egress": ["collector"] })),
        ),
        201,
    );
    assert_eq!(dep["tenant_id"], agent.tenant);
    let ingest = h.secret(
        &format!("{name}-ingest-token"),
        dep["ingest"]["token"].as_str().unwrap(),
    );
    Tenant {
        name,
        token: agent.token,
        id: agent.tenant,
        project,
        trace: trace.to_string(),
        ingest,
        port: lease_port(),
    }
}

/// The spans a tenant's agent reads of `trace` in `project`, or the status that refused it.
fn read_trace(api: &Target, agent: &str, project: &str, trace: &str) -> Result<Vec<Value>, u16> {
    let r = api.call(
        "GET",
        &format!("/v1/projects/{project}/telemetry/traces/{trace}"),
        Some(agent),
        None,
    );
    match r.status {
        200 => Ok(r.json()["spans"].as_array().cloned().unwrap_or_default()),
        s => Err(s),
    }
}

/// The distinct `(version, pid)` pairs among the app spans of a trace: one pair per incarnation of the app.
fn incarnations(spans: &[Value]) -> BTreeSet<(String, String)> {
    spans
        .iter()
        .filter(|s| s["name"] == "customer.app.alive")
        .map(|s| {
            (
                s["attributes"]["app.version"]
                    .as_str()
                    .unwrap_or("?")
                    .to_string(),
                s["attributes"]["app.pid"].to_string(),
            )
        })
        .collect()
}

/// Poll until the tenant's app has exported spans satisfying `ok`, and return them.
fn wait_spans(
    api: &Target,
    t: &Tenant,
    what: &str,
    ok: impl Fn(&BTreeSet<(String, String)>) -> bool,
) -> Vec<Value> {
    let end = Instant::now() + Duration::from_secs(90);
    loop {
        let got = read_trace(api, &t.token, &t.project, &t.trace);
        if let Ok(spans) = &got {
            if ok(&incarnations(spans)) {
                return spans.clone();
            }
        }
        assert!(
            Instant::now() < end,
            "{}: {what}; the tenant reads {:?}",
            t.name,
            got.map(|s| incarnations(&s))
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Wait until `pid` is gone, so a restart is seen as one.
fn wait_gone(pid: &str) {
    let end = Instant::now() + Duration::from_secs(20);
    while Path::new(&format!("/proc/{pid}")).exists() {
        assert!(Instant::now() < end, "process {pid} did not die");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[allow(clippy::too_many_arguments)]
fn app_entry(
    h: &Host,
    t: &HostTarget,
    digest: &Digest,
    tenant: &Tenant,
    version: &str,
    healthy: bool,
) -> String {
    let ca = &h.tls.as_ref().unwrap().ca;
    h.platform_entry_ports(
        tenant.name,
        digest,
        &format!(
            "    env:\n      PORT: {port}\n      APP_VERSION: \"{version}\"\n      APP_HEALTHY: \"{}\"\n      APP_TRACE_ID: {trace}\n      OTEL_EXPORTER_OTLP_ENDPOINT: https://{addr}:{edge}/v1/telemetry\n      OTEL_TOKEN_FILE: /run/secrets/token\n{connect}      OTEL_CA_FILE: /run/secrets/ca\n    secrets: {{token: {}, ca: {}}}\n    health: {{kind: http, port: {port}, path: /healthz, deadline_secs: 20}}\n    stop_grace_secs: 2\n",
            u8::from(healthy),
            tenant.ingest.display(),
            ca.display(),
            port = tenant.port.port,
            trace = tenant.trace,
            addr = t.host(),
            edge = h.edge_port,
            // On the ACME tier the endpoint names the DNS name, which TLS verifies, and the app connects to the
            // address, since a workload on the unprivileged tier reaches no DNS server.
            connect = if t.acme.is_some() {
                format!("      OTEL_EXPORTER_OTLP_CONNECT: {}:{}\n", t.addr, h.edge_port)
            } else {
                String::new()
            },
        ),
        &[h.edge_port],
    )
}

#[test]
fn customer_apps_on_the_host_target_survive_a_restart_roll_back_and_export_telemetry_per_tenant() {
    let (h, t) = host_target();
    assert_ne!(
        t.addr, "127.0.0.1",
        "the host target must not be the runner's default loopback address"
    );
    let Secrets { token } = init_host(&h);
    let platform = write_image(&h.layout, &platform_image("1")).digest;
    let app1 = write_image(&h.layout, &app_image("1")).digest;
    let app2 = write_image(&h.layout, &app_image("2")).digest;
    assert!(platform != app1 && app1 != app2, "the images must differ");

    // The edge's public origin is the host target's address, which `sf` and the apps reach without a resolver.
    // The DNS name is probed by name below. On the `local-acme-separate-host` tier the origin is the DNS name, which
    // the host's resolver answers, since the ACME certificate names only the name.
    let edge = h
        .edge(
            &platform,
            &token,
            &format!(
                "      PLATFORM_PUBLIC_ORIGIN: https://{}:{}\n",
                t.host(),
                t.port
            ),
        )
        .replace(
            &format!("PLATFORM_BIND: 127.0.0.1:{}", t.port),
            &format!("PLATFORM_BIND: 0.0.0.0:{}", t.port),
        );
    let seed = h.seed_job(&platform);
    let release = |name: &str, apps: &[String]| {
        let mut services = vec![edge.clone()];
        services.extend_from_slice(apps);
        h.spec(name, &seed, &services)
    };

    // 1. Platform alone, then two tenants with an enrolled collector grant each.
    let alone = release("apphost-platform", &[]);
    let run = h.deploy(&alone);
    assert_eq!(run.code, 0, "{}", run.text);
    assert_eq!(h.service(&alone, "platform").0, "healthy");
    let mut api: Target = h.target("platform", h.edge_port, &platform);
    api.origin = format!("https://{}:{}", t.host(), t.port);
    api.ca = Some(t.ca.clone());
    let (s, body) = t.curl(&t.ca, "GET", "/health", "", "").unwrap();
    assert_eq!(s, 200, "{body}");

    let ccsd = Ccsd::start();
    let sf = PathBuf::from(&*std::env::var("CARGO_BIN_EXE_sf").unwrap().leak());
    let acme = enroll_tenant(&h, &api, &ccsd, &sf, "acme", &"a1".repeat(16));
    // The seed made the `episodes` store and made `app_rw`, the login `melt init-host` created, a member of
    // `platform_app` (`seed.rs`). The collector stores the first span with no step by the operator.
    let probe = json!({ "resourceSpans": [{ "scopeSpans": [{ "spans": [{
        "traceId": "c3".repeat(16), "spanId": "d4".repeat(8), "name": "operator.probe", "kind": 1,
        "startTimeUnixNano": "1700000000000000000", "endTimeUnixNano": "1700000000000001000",
    }]}]}]});
    let ingest = token_text(&acme.ingest);
    let r = api.call(
        "POST",
        "/v1/telemetry/v1/traces",
        Some(&ingest),
        Some(&probe),
    );
    assert_eq!(r.status, 200, "{}", r.text());
    let globex = enroll_tenant(&h, &api, &ccsd, &sf, "globex", &"b2".repeat(16));
    assert_ne!(acme.id, globex.id);

    // 2. Release 1: both customer apps run, and each tenant reads its own app's spans.
    let apps = |digest: &Digest, broken_acme: bool| {
        [
            app_entry(&h, &t, digest, &acme, "1", !broken_acme),
            app_entry(&h, &t, &app1, &globex, "1", true),
        ]
    };
    let v1 = release("apphost-v1", &apps(&app1, false));
    let run = h.deploy(&v1);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(
        run.text.contains("release apphost-v1 is running"),
        "{}",
        run.text
    );
    for name in ["platform", "acme", "globex"] {
        assert_eq!(h.service(&v1, name).0, "healthy", "{name}");
    }
    for tenant in [&acme, &globex] {
        let spans = wait_spans(&api, tenant, "its app's first span", |i| i.len() == 1);
        let own = &spans[0];
        assert_eq!(own["resource"]["tenant.id"], tenant.id.as_str());
        assert_eq!(own["resource"]["project"], tenant.project.as_str());
        assert_eq!(own["attributes"]["app.version"], "1");
    }

    // 3. The host restarts: every workload process dies without warning, then the same release is deployed again.
    let before: Vec<(String, String)> = ["platform", "acme", "globex"]
        .iter()
        .map(|n| (n.to_string(), h.service(&v1, n).1))
        .collect();
    let first_pids: BTreeSet<(String, String)> =
        incarnations(&read_trace(&api, &acme.token, &acme.project, &acme.trace).unwrap());
    for (name, pid) in &before {
        // SAFETY: kill takes a pid and a signal and touches no memory.
        let killed = unsafe { libc::kill(pid.parse().unwrap(), libc::SIGKILL) };
        assert_eq!(killed, 0, "could not kill {name}");
    }
    for (_, pid) in &before {
        wait_gone(pid);
    }
    for (name, _) in &before {
        let down = h.service(&v1, name);
        assert_ne!(down.0, "healthy", "a killed {name} reports healthy");
    }
    let refused = t.curl(&t.ca, "GET", "/health", "", "");
    assert!(
        refused.is_err(),
        "the dead host answered the probe: {refused:?}"
    );
    let run = h.deploy(&v1);
    assert_eq!(run.code, 0, "{}", run.text);
    assert!(
        run.text.contains("release apphost-v1 is running"),
        "{}",
        run.text
    );
    for (name, old) in &before {
        let (state, pid, _) = h.service(&v1, name);
        assert_eq!(state, "healthy", "{name} after the restart");
        assert_ne!(&pid, old, "{name} was not restarted");
    }
    let (s, body) = t.curl(&t.ca, "GET", "/health", "", "").unwrap();
    assert_eq!(
        s, 200,
        "the target does not answer after the restart: {body}"
    );
    for tenant in [&acme, &globex] {
        // The spans of the first incarnation survived in the database, and the enrollment survived too, because the
        // restarted app exported again with the same token.
        let spans = wait_spans(&api, tenant, "spans of both incarnations", |i| i.len() == 2);
        assert!(incarnations(&spans).iter().all(|(v, _)| v == "1"));
    }
    let after = incarnations(&read_trace(&api, &acme.token, &acme.project, &acme.trace).unwrap());
    assert!(
        first_pids.is_subset(&after),
        "the spans before the restart are gone: {first_pids:?} vs {after:?}"
    );

    // 4. A broken release of acme's app: its health route answers 503, so the health check rolls it back.
    let platform_pid = h.service(&v1, "platform").1;
    let globex_pid = h.service(&v1, "globex").1;
    let broken = release("apphost-v2-broken", &apps(&app2, true));
    let run = h.deploy(&broken);
    assert_eq!(run.code, 1, "{}", run.text);
    assert!(run.text.contains("acme: rolled back to"), "{}", run.text);
    assert!(
        run.text.contains("release apphost-v1 is back in place"),
        "{}",
        run.text
    );
    let (state, _, current) = h.service(&v1, "acme");
    assert_eq!(
        (state.as_str(), current.as_str()),
        ("healthy", app1.to_string().as_str()),
        "acme runs release 1's image again"
    );
    assert_eq!(h.service(&v1, "platform").1, platform_pid, "edge touched");
    assert_eq!(h.service(&v1, "globex").1, globex_pid, "globex touched");
    let log = fs::read_to_string(h.root.join("deploy/deployments.jsonl")).unwrap();
    assert!(log.lines().last().unwrap().contains("rolled-back"), "{log}");
    let (s, _) = t.curl(&t.ca, "GET", "/health", "", "").unwrap();
    assert_eq!(s, 200);
    // Acme's app serves again, and its tenant reads a third release-1 incarnation: the rolled-back process. The
    // broken release may be stopped before its first export, so no span of it is required.
    let spans = wait_spans(&api, &acme, "the rolled-back release's new process", |i| {
        i.iter().filter(|(v, _)| v == "1").count() >= 3
    });
    assert!(spans
        .iter()
        .all(|s| s["resource"]["tenant.id"] == acme.id.as_str()));
    // Globex was not touched, so it saw no release 2.
    let g = incarnations(&read_trace(&api, &globex.token, &globex.project, &globex.trace).unwrap());
    assert!(g.iter().all(|(v, _)| v == "1"), "{g:?}");

    // 5. Defeat run: each tenant tries to read the other's telemetry. Every attempt is refused and audited.
    let mut denied = 0;
    for (me, other) in [(&acme, &globex), (&globex, &acme)] {
        // By trace id, in the other's project and in its own.
        assert_eq!(
            read_trace(&api, &me.token, &other.project, &other.trace),
            Err(404),
            "{} read {}'s trace by its project",
            me.name,
            other.name
        );
        denied += 1;
        assert_eq!(
            read_trace(&api, &me.token, &me.project, &other.trace),
            Err(404),
            "{} read {}'s trace through its own project",
            me.name,
            other.name
        );
        // By log and by metric, naming the other's project.
        for kind in ["logs", "metrics?name=customer.app.up"] {
            let r = api.call(
                "GET",
                &format!("/v1/projects/{}/telemetry/{kind}", other.project),
                Some(&me.token),
                None,
            );
            assert_eq!(r.status, 404, "{} read {}'s {kind}", me.name, other.name);
            denied += 1;
        }
        // The same trace is its owner's to read.
        assert!(
            read_trace(&api, &other.token, &other.project, &other.trace).is_ok(),
            "{} cannot read its own trace",
            other.name
        );
    }
    // The bootstrap token mints agents and reads no telemetry. An ingest token is not a session token.
    for bearer in [TOKEN.to_string(), tenant_ingest(&acme)] {
        let r = api.call(
            "GET",
            &format!(
                "/v1/projects/{}/telemetry/traces/{}",
                acme.project, acme.trace
            ),
            Some(&bearer),
            None,
        );
        assert!(
            matches!(r.status, 401 | 403 | 404),
            "a non-agent token read acme's trace: {} {}",
            r.status,
            r.text()
        );
    }
    let mut db = api.db().connect();
    let rows = db
        .query(
            "select count(*) from audit_log where action = 'telemetry.query_denied' and result = 'denied'",
            &[],
        )
        .unwrap()
        .rows;
    let audited: i64 = rows[0][0].clone().unwrap().parse().unwrap();
    assert!(
        audited >= denied,
        "{denied} cross-tenant reads were refused, and only {audited} were audited"
    );

    record(&format!(
        "target={} tier=\"{}\" {} tls=verified apps=2 app-export=\"{}\" tenants=2 restart=all-workloads-killed-and-redeployed telemetry=per-tenant cross-tenant-reads-refused={denied} broken-release=rolled-back not-proven=\"real production address, public DNS or authority, deploy executor launching the app\"",
        t.named(),
        t.tier(),
        t.chain_note(&h.scratch),
        if t.acme.is_some() {
            "to the address, TLS verified for the name: a workload on the unprivileged tier reaches no DNS server"
        } else {
            "to the address"
        }
    ));
    h.stop(&v1);
}

fn token_text(path: &Path) -> String {
    fs::read_to_string(path).unwrap().trim().to_string()
}

fn tenant_ingest(t: &Tenant) -> String {
    token_text(&t.ingest)
}
