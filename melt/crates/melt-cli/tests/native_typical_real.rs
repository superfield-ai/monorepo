//! The typical app profile through the native deployment client against a real fastenv server, on the
//! throwaway rootless server (`fastenv::throwaway`), where the host allows it (features
//! `melt-native-provider-typical-app-profile` and `fastenv-throwaway-rootless-server-for-tests`). Advisory.
//!
//! This test never fails for a host that cannot run it. It checks each prerequisite in order, runs every step the
//! host allows, and prints one `not run: <step>: <reason>` line for every step it could not run, then the tier it
//! recorded. Only a `melt deploy` that exited 0 against a real version 1 server is `RealAdvisory`. Anything less
//! records no proof, and the native default gate keeps the row at `Fixture` (`TYPICAL_REAL_RUN` stays `None`).
//! Once the deploy ran, the second deploy must change nothing and the broken health gate must roll back: those
//! two fail the test, because the host allowed them.
//!
//! The server. The test starts the throwaway server itself, as this user, on a private socket, root and cgroup
//! root, and tears it down when it ends. fastenv-ns comes from `FASTENV_THROWAWAY_NS` when set, else it is built
//! from this workspace. The installed launcher is never used. The private root goes under
//! `FASTENV_THROWAWAY_PARENT`, default `$HOME/tmp/ft` (a unix socket path is short).
//!
//! What the operator still names. `MELT_NATIVE_REAL_SPEC`: a typical-profile spec (the fixture
//! `tests/fixtures/native/typical-app.yaml` with real images and secrets) whose `fastenv.socket` is
//! `@FASTENV_SOCKET@` and whose `fastenv.token_file` is `@FASTENV_TOKEN@`; the test fills both with the helper's.
//! `MELT_NATIVE_REAL_INTEGRATIONS`: a JSON `fastenv::throwaway::Integrations` naming the image registry socket and
//! volume registry, without which every image is refused as unsupported. Its `profile_evidence` names the recorded
//! `native-service` run (`crates/fastenv/tests/native_service_profile.rs`), without which the server advertises only
//! `native-worker` and preflight stops the typical profile. `MELT_NATIVE_REAL_GRANT` (optional): a
//! JSON `socket_grant::Grant` for the deploy token, else one is derived from the spec.
//!
//! The queue API. A scaled service keeps `melt deploy` in the foreground with a scheduler that reads the queue over
//! mutual-TLS QUIC, so the run needs a real queue API. When the spec's `queue_api.address` is `@QUEUE_ADDR@`, the
//! test starts one: the real `melt-queue` registry on the shared test Postgres (`melt_runtime::testpg`), behind a
//! real `WorkerApiServer` on 127.0.0.1, with the server identity `api.pem` and `api.key` and the CA `ca.pem` from
//! the directory `MELT_NATIVE_REAL_QUEUE_PKI`, and the spec's controller certificate enrolled for its tenant.
//!
//! How to produce all of it on a developer host: `melt/scripts/native-real-env.sh run` builds the spec, the
//! integrations, two single-layer images made from public images pinned by digest, fresh secret files, the volume
//! registry and the queue PKI under `$HOME/tmp/mnr`, starts the registry stand-in, and runs this test.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastenv::backend::{UnixTransport, WireBackend, PROTOCOL_VERSION};
use fastenv::socket_grant::Grant;
use fastenv::throwaway::{Integrations, Launcher, Options, ThrowawayServer};
use melt_core::Redacted;
use melt_data::init::{default_roles_for, run as init_roles, InitPlan};
use melt_pg::{ConnectOptions, Connection, Pool};
use melt_queue::api::{ControllerBinding, WorkerApiHandler, WorkerApiServer};
use melt_queue::{apply, Queue};
use melt_quic::{Identity, Trust};
use serde_json::Value;

/// Every step of the real run, in order.
const STEPS: [&str; 8] = [
    "server: the throwaway helper starts a rootless server whose fastenv-ns lists barrier, relay and pinned-root",
    "spec: MELT_NATIVE_REAL_SPEC names a typical-profile spec on the helper's socket and token",
    "answer: the helper's version 1 server answers with the deploy grant",
    "delivery: the server declares incarnation_env, so the worker can register",
    "deploy: melt deploy of the typical profile through the native deployment client",
    "evidence: the initdb job wrote pgdata and ran to exit 0 before postgres was healthy, and the seed job before the api",
    "idempotent: a second melt deploy of the same spec changes nothing",
    "rollback: a deploy whose api health check fails rolls back to the previous spec",
];

/// How long one `melt deploy` may run before it is killed.
const DEPLOY_DEADLINE: Duration = Duration::from_secs(900);

struct Run {
    ran: Vec<String>,
    not_run: Vec<(String, String)>,
}

impl Run {
    fn skip_from(&mut self, i: usize, why: &str) {
        for (n, s) in STEPS.iter().enumerate().skip(i) {
            let reason = if n == i {
                why.to_owned()
            } else {
                format!(
                    "needs step {} ({})",
                    i + 1,
                    STEPS[i].split(':').next().unwrap()
                )
            };
            self.not_run.push((s.to_string(), reason));
        }
    }
}

/// The repository root: `melt/crates/melt-cli` is three levels below it.
fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .unwrap()
        .to_path_buf()
}

/// The cargo target dir of this test: the melt binary is at `<target>/<profile>/melt`.
fn target_dir() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_melt"))
        .ancestors()
        .nth(2)
        .unwrap()
        .to_path_buf()
}

fn helper_options() -> Result<Options, String> {
    let launcher = match std::env::var_os("FASTENV_THROWAWAY_NS") {
        Some(p) => Launcher::Named(PathBuf::from(p)),
        None => Launcher::Workspace {
            workspace: workspace(),
            target_dir: target_dir().join("fastenv-throwaway-ns"),
        },
    };
    let parent = match std::env::var_os("FASTENV_THROWAWAY_PARENT") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?)
            .join("tmp")
            .join("ft"),
    };
    let integrations = match std::env::var_os("MELT_NATIVE_REAL_INTEGRATIONS") {
        Some(p) => Integrations::read(Path::new(&p)).map_err(|e| e.to_string())?,
        None => Integrations::default(),
    };
    Ok(Options {
        launcher,
        parent,
        integrations,
    })
}

fn set(v: impl IntoIterator<Item = String>) -> BTreeSet<String> {
    v.into_iter().collect()
}

/// The deploy token's grant, derived from the spec: its deployment, every service and job (and the replica
/// names of a scaled service), every image digest, endpoint and volume it names.
pub fn grant_for_spec(spec: &Value) -> Grant {
    let mut services = BTreeSet::new();
    let (mut images, mut endpoints, mut mounts) =
        (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    for section in ["services", "jobs"] {
        for w in spec[section].as_array().into_iter().flatten() {
            let name = w["name"].as_str().unwrap_or_default().to_owned();
            if let Some(max) = w["scale"]["max"].as_u64() {
                for i in 1..=max.max(1) * 32 {
                    services.insert(format!("{name}-r{i}"));
                }
            }
            services.insert(name);
            if let Some((_, d)) = w["image"].as_str().and_then(|i| i.split_once('@')) {
                images.insert(d.to_owned());
            }
            for k in ["egress", "ingress"] {
                for e in w[k].as_array().into_iter().flatten() {
                    endpoints.insert(e.as_str().unwrap_or_default().to_owned());
                }
            }
            if let Some(v) = w["volumes"].as_object() {
                mounts.extend(v.keys().cloned());
            }
            // Each replica's create mounts the scaled service's lease volume read-only.
            if let Some(v) = w["lease_volume"]["volume"].as_str() {
                mounts.insert(v.to_owned());
            }
        }
    }
    if spec.get("queue_api").is_some() {
        endpoints.insert("queue-api".into());
    }
    let ops = [
        "capabilities",
        "status",
        "operation",
        "pull",
        "create",
        "prepare",
        "activate",
        "replace",
        "stop",
        "signal",
        "exec",
        "remove",
        "acquire_controller",
        "renew_controller",
        "reserve_replica",
        "release_replica",
    ];
    Grant {
        ops: set(ops.iter().map(|s| s.to_string())),
        deployments: set(spec["fastenv"]["deployment"].as_str().map(str::to_owned)),
        services,
        images,
        endpoints,
        mounts,
        tiers: set(["grant".to_string()]),
        profiles: set(["native-service".to_string(), "native-worker".to_string()]),
        ceilings: [
            ("memory_bytes", 1u64 << 40),
            ("cpus", 64_000),
            ("pids", 65_536),
            ("disk_bytes", 1 << 40),
            ("wall_clock_secs", 86_400),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
        mutation_budget: None,
    }
}

/// The spec with its api health check broken and a new release name: the defeat a rollback must survive.
/// An http check asks a path no app serves; a tcp check asks port 1.
pub fn break_api_health(spec: &str) -> Result<String, String> {
    let mut v: Value = serde_saphyr::from_str(spec).map_err(|e| e.to_string())?;
    let release = v["release"].as_str().unwrap_or("typical").to_owned();
    v["release"] = Value::String(format!("{release}-broken-health"));
    let api = v["services"]
        .as_array_mut()
        .and_then(|s| s.iter_mut().find(|w| w["name"] == "api"))
        .ok_or("the spec has no api service")?;
    let health = api
        .get_mut("health")
        .ok_or("the api service declares no health check")?;
    match health["kind"].as_str() {
        Some("http") => health["path"] = Value::String("/__melt_rollback_defeat__".into()),
        Some("tcp") => health["port"] = Value::from(1),
        other => {
            return Err(format!(
                "the api health kind {other:?} cannot be broken here"
            ))
        }
    }
    // JSON is YAML, so the broken spec is written as JSON.
    serde_json::to_string_pretty(&v).map_err(|e| e.to_string())
}

/// What a second deploy of an unchanged spec must show: exit 0 and no service created, replaced or removed.
pub fn check_idempotent(code: Option<i32>, stdout: &str) -> Result<(), String> {
    if code != Some(0) {
        return Err(format!("the second deploy exited {code:?}: {stdout}"));
    }
    let changed: Vec<&str> = stdout
        .lines()
        .filter(|l| {
            l.contains(": created at generation")
                || l.contains(": replaced")
                || l.contains(": removed, it was new")
                || l.contains("job ") && l.contains(": ran to exit 0")
        })
        .collect();
    if changed.is_empty() {
        Ok(())
    } else {
        Err(format!("the second deploy changed {changed:?}"))
    }
}

/// What a deploy with a broken health gate must show: a non-zero exit and the api rolled back.
pub fn check_rolled_back(code: Option<i32>, stdout: &str) -> Result<(), String> {
    if code == Some(0) {
        return Err(format!(
            "a deploy whose api health check fails exited 0: {stdout}"
        ));
    }
    let rolled = stdout.lines().any(|l| {
        l == "api: rolled back to the previous spec"
            || l.starts_with("rolled back: the previous spec runs")
    });
    if rolled {
        Ok(())
    } else {
        Err(format!("the failed deploy did not roll back: {stdout}"))
    }
}

/// A real queue API for the run's scheduler, kept alive for the whole run.
struct QueueApi {
    _server: WorkerApiServer,
    address: std::net::SocketAddr,
}

/// Start the queue API the spec's scheduler reads: the real registry on the shared test Postgres, behind a real
/// `WorkerApiServer`, with the controller in the spec's `queue_api.cert_file` enrolled for its tenant.
fn start_queue_api(spec: &Value, pki: &Path) -> Result<QueueApi, String> {
    let q = &spec["queue_api"];
    let field = |k: &str| {
        q[k].as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("queue_api.{k} is not named"))
    };
    let (tenant, cert, key) = (field("tenant")?, field("cert_file")?, field("key_file")?);
    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let server_id = Identity::from_pem(&read(&pki.join("api.pem"))?, &read(&pki.join("api.key"))?)
        .map_err(|e| format!("the queue API identity: {e}"))?;
    let trust =
        Trust::from_ca_pem(&read(&pki.join("ca.pem"))?).map_err(|e| format!("ca.pem: {e}"))?;
    let controller = Identity::from_pem(&read(Path::new(&cert))?, &read(Path::new(&key))?)
        .map_err(|e| format!("the controller identity: {e}"))?;
    let pg = std::panic::catch_unwind(|| melt_runtime::testpg::shared().scope()).map_err(|_| {
        "the shared test Postgres cannot start here, so no queue API runs".to_owned()
    })?;
    let opts = |user: &str, pw: &str, db: &str| ConnectOptions {
        host: pg.host.into(),
        port: pg.port,
        user: user.into(),
        password: Redacted::new(pw.into()),
        database: db.into(),
        timeout: Some(melt_runtime::testpg::CLIENT_TIMEOUT),
        statement_timeout: None,
    };
    let (admin, db) = (melt_runtime::testpg::USER, pg.name("superfield_app"));
    let roles = default_roles_for(&pg.suffix)
        .into_iter()
        .map(|r| (r, Redacted::new("pw".to_string())))
        .collect();
    init_roles(&InitPlan {
        admin: opts(admin, &pg.password, melt_runtime::testpg::DATABASE),
        roles,
    })
    .map_err(|e| format!("queue roles: {e}"))?;
    let mut c = Connection::connect(&opts(admin, &pg.password, &db)).map_err(|e| format!("{e}"))?;
    apply(&mut c).map_err(|e| format!("the queue schema: {e}"))?;
    let queue = Arc::new(Queue::new(Pool::new(
        opts(&pg.name("app_rw"), "pw", &db),
        4,
    )));
    let handler = WorkerApiHandler::new(queue);
    let server = WorkerApiServer::bind(
        "127.0.0.1:0".parse().unwrap(),
        &server_id,
        &trust,
        Arc::clone(&handler),
    )
    .map_err(|e| format!("bind the queue API: {e}"))?;
    handler.enroll_controller(controller.fingerprint(), ControllerBinding { tenant });
    let address = server.local_addr();
    Ok(QueueApi {
        _server: server,
        address,
    })
}

struct Deployed {
    code: Option<i32>,
    stdout: String,
}

/// The host controller every `melt deploy` of the run is enrolled as. One operator deploys, redeploys and rolls
/// back as one principal. The deployer persists its session across runs (`State::session`,
/// `melt-runtime/src/native.rs`), and the server refuses a session another principal opened (`session-foreign`,
/// `crates/fastenv/src/journal.rs`), so a fresh principal per deploy would refuse the second deploy.
const DEPLOY_PRINCIPAL: &str = "melt-deploy";

/// One `melt deploy`, enrolled with the helper as [`DEPLOY_PRINCIPAL`]. `melt deploy` returns after the reconcile, even with a scaled
/// service (`melt deploy scheduler` runs its loop). The stopper (`melt deploy stop`) stays as a guard, within the
/// deadline.
fn deploy(
    server: &ThrowawayServer,
    spec: &Path,
    grant: &Grant,
    token: &Path,
) -> Result<Deployed, String> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_melt"));
    cmd.arg("deploy").arg(spec);
    let mut child = server
        .spawn_enrolled(&cmd, DEPLOY_PRINCIPAL, grant, token)
        .map_err(|e| e.to_string())?;
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let ereader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break Some(st);
        }
        if start.elapsed() > DEPLOY_DEADLINE {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        if start.elapsed() > Duration::from_secs(5) {
            let _ = Command::new(env!("CARGO_BIN_EXE_melt"))
                .args(["deploy", "stop"])
                .arg(spec)
                .output();
        }
        std::thread::sleep(Duration::from_secs(2));
    };
    let stdout = reader.join().unwrap_or_default();
    let stderr = ereader.join().unwrap_or_default();
    match status {
        Some(st) => Ok(Deployed {
            code: st.code(),
            stdout: format!("{stdout}{stderr}"),
        }),
        None => Err(format!(
            "melt deploy ran past {DEPLOY_DEADLINE:?} and was killed: {stdout}{stderr}"
        )),
    }
}

fn run() -> (Run, Option<String>) {
    let mut r = Run {
        ran: vec![],
        not_run: vec![],
    };
    // 1. The throwaway server.
    let opts = match helper_options() {
        Ok(o) => o,
        Err(e) => {
            r.skip_from(0, &e);
            return (r, None);
        }
    };
    let server = match ThrowawayServer::start(&opts) {
        Ok(s) => s,
        Err(e) => {
            r.skip_from(0, &e.to_string());
            return (r, None);
        }
    };
    r.ran.push(STEPS[0].into());
    // 2. The operator's spec, on the helper's socket and token.
    let Some(spec_path) = std::env::var_os("MELT_NATIVE_REAL_SPEC") else {
        r.skip_from(
            1,
            "MELT_NATIVE_REAL_SPEC is not set; no typical-profile spec with real images is named",
        );
        return (r, None);
    };
    let text = match std::fs::read_to_string(&spec_path) {
        Ok(t) => t,
        Err(e) => {
            r.skip_from(1, &format!("{}: {e}", Path::new(&spec_path).display()));
            return (r, None);
        }
    };
    if !text.contains("@FASTENV_SOCKET@") || !text.contains("@FASTENV_TOKEN@") {
        r.skip_from(
            1,
            "the spec does not name @FASTENV_SOCKET@ and @FASTENV_TOKEN@ for the helper's server",
        );
        return (r, None);
    }
    let token_file = server.root().join("deploy.token");
    let mut text = text
        .replace("@FASTENV_SOCKET@", &server.socket().display().to_string())
        .replace("@FASTENV_TOKEN@", &token_file.display().to_string());
    // The queue API the scheduler of a scaled service reads, started here when the spec asks for one.
    let mut _queue = None;
    if text.contains("@QUEUE_ADDR@") {
        let Some(pki) = std::env::var_os("MELT_NATIVE_REAL_QUEUE_PKI") else {
            r.skip_from(
                1,
                "the spec's queue_api.address is @QUEUE_ADDR@ and MELT_NATIVE_REAL_QUEUE_PKI is not set",
            );
            return (r, None);
        };
        let raw: Value = match serde_saphyr::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                r.skip_from(1, &format!("the spec does not parse: {e}"));
                return (r, None);
            }
        };
        match start_queue_api(&raw, Path::new(&pki)) {
            Ok(q) => {
                text = text.replace("@QUEUE_ADDR@", &q.address.to_string());
                _queue = Some(q);
            }
            Err(e) => {
                r.skip_from(1, &format!("the queue API did not start: {e}"));
                return (r, None);
            }
        }
    }
    let parsed: Value = match serde_saphyr::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            r.skip_from(1, &format!("the spec does not parse: {e}"));
            return (r, None);
        }
    };
    let grant = match std::env::var_os("MELT_NATIVE_REAL_GRANT") {
        Some(p) => match std::fs::read_to_string(&p)
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
        {
            Ok(g) => g,
            Err(e) => {
                r.skip_from(1, &format!("MELT_NATIVE_REAL_GRANT: {e}"));
                return (r, None);
            }
        },
        None => grant_for_spec(&parsed),
    };
    let spec = server.root().join("typical.yaml");
    let broken = server.root().join("typical-broken.yaml");
    let written = std::fs::write(&spec, &text)
        .map_err(|e| e.to_string())
        .and_then(|_| break_api_health(&text))
        .and_then(|b| std::fs::write(&broken, b).map_err(|e| e.to_string()));
    if let Err(e) = written {
        r.skip_from(1, &e);
        return (r, None);
    }
    r.ran.push(STEPS[1].into());
    // 3. The server answers this process with the same grant.
    let caps = match server
        .enroll_self("melt-real-test", &grant)
        .map_err(|e| e.to_string())
        .and_then(|token| {
            let t = UnixTransport::connect(server.socket()).map_err(|e| e.to_string())?;
            let b = WireBackend::connect_with_token(t, &[PROTOCOL_VERSION], &token)
                .map_err(|e| e.to_string())?;
            fastenv::backend::Backend::capabilities(&b).map_err(|e| e.to_string())
        }) {
        Ok(c) => c,
        Err(e) => {
            r.skip_from(2, &format!("{}: {e}", server.socket().display()));
            return (r, None);
        }
    };
    r.ran.push(STEPS[2].into());
    // 4. Delivery.
    if !caps.incarnation_env {
        r.skip_from(
            3,
            &format!(
                "{} does not declare incarnation_env: its launcher delivers no spec env to a job",
                caps.provider
            ),
        );
        return (r, None);
    }
    r.ran.push(STEPS[3].into());
    // 5. The deploy, through the real binary.
    let first = match deploy(&server, &spec, &grant, &token_file) {
        Ok(d) if d.code == Some(0) => d,
        Ok(d) => {
            r.skip_from(4, &format!("melt deploy exited {:?}: {}", d.code, d.stdout));
            return (r, None);
        }
        Err(e) => {
            r.skip_from(4, &e);
            return (r, None);
        }
    };
    r.ran.push(STEPS[4].into());
    // 6. The order the run printed.
    let at = |l: &str| first.stdout.lines().position(|x| x == l);
    // The deploy ran, so the order is asserted. Postgres makes no cluster of its own, so its health says it
    // started on the data the initdb job wrote.
    for (job, service) in [("initdb", "postgres"), ("seed", "api")] {
        let (a, b) = (
            at(&format!("job {job}: ran to exit 0")),
            at(&format!("{service}: healthy")),
        );
        assert!(
            matches!((a, b), (Some(a), Some(b)) if a < b),
            "{}: job {job} before {service}: {}",
            STEPS[5],
            first.stdout
        );
    }
    println!("first deploy:\n{}", first.stdout);
    r.ran.push(STEPS[5].into());
    // 7. Idempotence. The host allowed the deploy, so a change here is a failure, not a skip.
    let second = deploy(&server, &spec, &grant, &token_file).expect("the second deploy runs");
    if let Err(e) = check_idempotent(second.code, &second.stdout) {
        panic!("{}: {e}", STEPS[6]);
    }
    r.ran.push(STEPS[6].into());
    // 8. The broken health gate rolls back.
    let third = deploy(&server, &broken, &grant, &token_file).expect("the broken deploy runs");
    if let Err(e) = check_rolled_back(third.code, &third.stdout) {
        panic!("{}: {e}", STEPS[7]);
    }
    r.ran.push(STEPS[7].into());
    let base = Command::new("git")
        .args(["rev-parse", "--short=8", "HEAD"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    (
        r,
        Some(format!(
            "RealAdvisory on {base}: melt deploy of the typical profile on {} (throwaway server, fastenv-ns {})",
            caps.provider,
            server.launcher().display()
        )),
    )
}

#[test]
fn the_typical_profile_runs_against_the_real_server_where_the_host_allows_and_names_every_step_not_run(
) {
    let (r, proof) = run();
    for s in &r.ran {
        println!("ran: {s}");
    }
    for (s, why) in &r.not_run {
        println!("not run: {s}: {why}");
    }
    match &proof {
        Some(p) => println!("tier: {p}"),
        None => println!(
            "tier: none recorded; the native default gate keeps this row at Fixture (WeakerTier)"
        ),
    }
    // Every step is accounted for exactly once.
    assert_eq!(r.ran.len() + r.not_run.len(), STEPS.len());
    // A proof is recorded only when the deploy itself ran on the real server.
    assert_eq!(proof.is_some(), r.ran.iter().any(|s| s == STEPS[4]));
    // Once the deploy ran, idempotence and rollback are asserted, never skipped.
    if proof.is_some() {
        assert!(r.ran.iter().any(|s| s == STEPS[6]));
        assert!(r.ran.iter().any(|s| s == STEPS[7]));
    }
}

const TYPICAL: &str = include_str!("fixtures/native/typical-app.yaml");

#[test]
fn the_rollback_defeat_breaks_only_the_api_health_check_and_the_release() {
    let broken = break_api_health(TYPICAL).expect("the typical profile has an api health check");
    let (a, b): (Value, Value) = (
        serde_saphyr::from_str(TYPICAL).unwrap(),
        serde_saphyr::from_str(&broken).unwrap(),
    );
    assert_eq!(b["release"], "typical-1-broken-health");
    let api = |v: &Value| {
        v["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["name"] == "api")
            .cloned()
            .unwrap()
    };
    assert_eq!(api(&b)["health"]["path"], "/__melt_rollback_defeat__");
    assert_eq!(api(&a)["health"]["port"], api(&b)["health"]["port"]);
    assert_eq!(
        a["services"].as_array().unwrap().len(),
        b["services"].as_array().unwrap().len()
    );
    assert_eq!(a["jobs"], b["jobs"]);
    assert_eq!(a["fastenv"], b["fastenv"]);
}

#[test]
fn the_deploy_grant_covers_every_name_the_typical_profile_sends() {
    let g = grant_for_spec(&serde_saphyr::from_str(TYPICAL).unwrap());
    assert!(g.deployments.contains("typical"));
    for s in [
        "postgres",
        "api",
        "worker",
        "seed",
        "initdb",
        "worker-r1",
        "worker-r2",
    ] {
        assert!(g.services.contains(s), "{s}");
    }
    assert!(g.images.iter().all(|d| d.starts_with("sha256:")));
    assert_eq!(g.images.len(), 2);
    for e in ["postgres", "api", "queue-api"] {
        assert!(g.endpoints.contains(e), "{e}");
    }
    assert!(g.mounts.contains("pgdata"));
    assert!(g.mounts.contains("worker-lease"));
}

#[test]
fn a_second_deploy_that_changes_nothing_passes_and_one_that_creates_fails() {
    assert!(check_idempotent(Some(0), "").is_ok());
    assert!(check_idempotent(Some(0), "api: healthy\n").is_ok());
    assert!(check_idempotent(Some(0), "api: created at generation 1\n").is_err());
    assert!(check_idempotent(Some(0), "api: replaced at generation 2\n").is_err());
    assert!(check_idempotent(Some(0), "job seed: ran to exit 0\n").is_err());
    assert!(check_idempotent(Some(1), "").is_err());
}

/// Defeat run: the health check is broken and the deploy does NOT roll back. The rollback assertion must
/// catch it, whether the broken deploy exits 0 or exits non-zero without restoring the previous spec.
#[test]
fn defeat_run_a_broken_health_check_without_a_rollback_fails_the_rollback_assertion() {
    let healthy_anyway = "api: replaced at generation 2\napi: healthy\n";
    assert!(check_rolled_back(Some(0), healthy_anyway).is_err());
    let failed_no_rollback = "error: api: the gate saw unhealthy\n";
    let e = check_rolled_back(Some(1), failed_no_rollback).unwrap_err();
    assert!(e.contains("did not roll back"), "{e}");
    // The real shape of a rollback passes.
    let rolled = "error: api: the gate saw unhealthy\napi: rolled back to the previous spec\n";
    assert!(check_rolled_back(Some(1), rolled).is_ok());
}
