//! The snapshot reports the health a declared readiness probe measured, against a real throwaway
//! server (feature `fastenv-snapshot-reports-health`).
//!
//! What runs here. A `NativeHarness` starts a throwaway version 1 server launched with the fastenv-ns
//! named by `FASTENV_THROWAWAY_NS` (or built from this workspace), with its relay table declaring one
//! ingress and one health endpoint for a job server (`NativeHarness::start_with_ingress`). Each test
//! creates, prepares and activates one job and reads the service's health from the snapshot:
//!
//! - a job that listens, probed by a plain `tcp` connect, reads `healthy`, and so does one probed by
//!   an `http` GET of a scoped path;
//! - a job that never listens, probed by `tcp`, reads `unhealthy`;
//! - a job with no probe declared reads `unobserved`;
//! - a job that listens only after six seconds, probed far more than 64 times, reads `healthy`: a
//!   probe that found nothing accepting spends no relay pair.
//!
//! The slow start needs a fastenv-ns whose relay agent keeps a refused probe pair open, which is this
//! workspace's. A launcher built before it spends the pair and the slow start reads unhealthy.
//!
//! Each change is an event: a reader resuming from the cursor the snapshot gave before `activate`
//! sees a `health` event for the incarnation.
//!
//! The defeat run. A server that reports a job healthy without probing it
//! (`wire_server::Defeat::HealthyWithoutProbe`) makes the never-ready check fail: the job that never
//! listens reads `healthy`. A relay that spends a pair on every refused probe
//! (`wire_server::Defeat::RelayRefusedProbeSpendsPair`) makes the slow start read unhealthy. Where
//! the host does not allow a throwaway server, each test prints `not run:` with the refusal's name. Evidence tier: grant evidence from an unprotected developer
//! host, advisory.
//!
//! Canonical document: "Health" in `crates/fastenv/docs/service-seam.md`.

use std::path::{Path, PathBuf};
use std::time::Duration;

#[path = "support/launcher.rs"]
mod launcher_rule;

use fastenv::backend::{
    Credentials, Cursor, DeploymentId, Envelope, Event, Generation, HealthState, IncarnationId,
    Lifecycle, Mutation, NetworkSpec, Next, OperationState, ReadinessProbe, RequestId, Scope,
    ServiceId, ServiceSpec, ServiceView, SessionId, StreamItem, PROTOCOL_VERSION,
};
use fastenv::conformance::native::{Integrated, NativeHarness, NativeOptions, HEALTH_PATH};
use fastenv::conformance::{Harness, Workload};
use fastenv::throwaway::{Integrations, Launcher, Options};
use fastenv::wire_serve::HostBind;
use fastenv::wire_server::Defeat;

fn parent() -> PathBuf {
    // A unix socket path is short, so the live root goes under FASTENV_THROWAWAY_PARENT or $HOME/tmp/ft.
    match std::env::var_os("FASTENV_THROWAWAY_PARENT") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp/ft"),
    }
}

fn launcher() -> Launcher {
    launcher_rule::launcher()
}

/// The job root a job with no admitted image sees: the host's read-only `/usr`, `/bin` and libraries,
/// so `/usr/bin/python3` runs in it.
fn job_root() -> Integrations {
    Integrations {
        host_binds: ["/usr", "/bin", "/lib", "/lib64"]
            .iter()
            .filter(|p| Path::new(p).exists())
            .map(|p| HostBind {
                source: PathBuf::from(p),
                target: PathBuf::from(p),
            })
            .collect(),
        ..Integrations::default()
    }
}

fn options() -> NativeOptions {
    NativeOptions {
        server: Options {
            launcher: launcher(),
            parent: parent(),
            integrations: job_root(),
        },
        workload: Workload::default(),
        client: None,
        authorized_image: None,
    }
}

/// The harness with an ingress and a health endpoint declared for a job server, optionally with a
/// protection turned off.
fn start(defeat: Option<Defeat>) -> Option<NativeHarness> {
    if !Path::new("/usr/bin/python3").exists() {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            "native health: the job server needs /usr/bin/python3 on the host",
        );
        return None;
    }
    match NativeHarness::start_integrated(
        &options(),
        Integrated {
            ingress: true,
            defeat,
            ..Integrated::default()
        },
    ) {
        Ok(h) => Some(h),
        Err(e) => {
            fastenv::conformance::record_skip(
                env!("CARGO_CRATE_NAME"),
                &format!("native health: {e}"),
            );
            None
        }
    }
}

fn uuid() -> String {
    fastenv::journal::fresh_uuid().expect("uuid")
}

fn envelope(
    s: &SessionId,
    scope: &Scope,
    gen: Option<u64>,
    inc: Option<&IncarnationId>,
    body: Mutation,
) -> Envelope {
    Envelope {
        protocol: PROTOCOL_VERSION,
        session: s.clone(),
        request: RequestId::parse(&uuid()).unwrap(),
        scope: scope.clone(),
        expected_generation: gen.and_then(Generation::new),
        incarnation: inc.cloned(),
        body,
    }
}

/// A spec the native server admits: the harness's workload image and limits, the server's own tier,
/// profile and credential mode.
fn spec(h: &NativeHarness, command: Vec<String>, readiness: Option<ReadinessProbe>) -> ServiceSpec {
    let caps = h.backend().capabilities().expect("capabilities");
    let w = h.workload();
    ServiceSpec {
        image: w.image.clone(),
        command,
        env: Default::default(),
        network: NetworkSpec::default(),
        limits: fastenv::backend::Limits {
            disk_bytes: w.limits.disk_bytes.filter(|_| caps.disk.is_some()),
            ..w.limits.clone()
        },
        tier: caps
            .tiers
            .first()
            .cloned()
            .unwrap_or_else(|| "grant".into()),
        profile: caps.profiles.first().cloned().expect("a profile"),
        credentials: Credentials {
            mode: caps
                .credential_modes
                .first()
                .cloned()
                .unwrap_or_else(|| "none".into()),
        },
        volumes: vec![],
        files: vec![],
        readiness,
        incarnation_env: None,
        image_user: None,
    }
}

/// One activated job and what the snapshot and the event stream said about it.
struct Observed {
    view: ServiceView,
    events: Vec<Event>,
    /// The incarnation's relay refusals by reason, read from the in-process server before the stop.
    refusals: std::collections::BTreeMap<String, u64>,
}

fn view(h: &NativeHarness, scope: &Scope) -> ServiceView {
    h.backend()
        .snapshot(scope)
        .expect("snapshot")
        .services
        .into_iter()
        .find(|v| &v.scope == scope)
        .expect("the service is in the snapshot")
}

fn drain(h: &NativeHarness, scope: &Scope, after: Cursor) -> Vec<Event> {
    let s = h.backend().events(scope, after).expect("events");
    let mut out = Vec::new();
    while let Next::Item(item) = s.next(Duration::from_millis(500)) {
        match item {
            StreamItem::Item(e) => out.push(e),
            other => panic!("an unexpected gap: {other:?}"),
        }
    }
    out
}

/// Create, prepare and activate the job, read its health, then stop and remove it.
fn run(h: &NativeHarness, prefix: &str, sp: ServiceSpec) -> Observed {
    let s = SessionId::parse(&uuid()).unwrap();
    let scope = Scope {
        deployment_id: DeploymentId::parse("conformance").unwrap(),
        service_id: ServiceId::parse(&format!("{prefix}-{}", &uuid()[..8])).unwrap(),
    };
    let b = h.backend();
    let ok = |e: &Envelope| {
        let op = b.submit(e).expect("submit");
        assert!(op.is_succeeded(), "{}: {:?}", e.body.op(), op.state);
        op
    };
    ok(&envelope(
        &s,
        &scope,
        None,
        None,
        Mutation::Create { spec: sp },
    ));
    ok(&envelope(&s, &scope, Some(1), None, Mutation::Prepare));
    let inc = view(h, &scope).incarnation.expect("an incarnation");
    let base = b.snapshot(&scope).expect("snapshot").cursor;
    let op = ok(&envelope(
        &s,
        &scope,
        Some(1),
        Some(&inc),
        Mutation::Activate,
    ));
    if let OperationState::Succeeded { result } = &op.state {
        println!("{prefix}: activate: {result}");
    }
    let v = view(h, &scope);
    let events = drain(h, &scope, base);
    let refusals = h
        .server()
        .server()
        .relay_of(&inc)
        .map(|r| r.stats().reasons)
        .unwrap_or_default();
    let _ = b.submit(&envelope(
        &s,
        &scope,
        None,
        Some(&inc),
        Mutation::Stop { grace_secs: 1 },
    ));
    let _ = b.submit(&envelope(&s, &scope, None, Some(&inc), Mutation::Remove));
    assert_eq!(v.incarnation.as_ref(), Some(&inc));
    assert_eq!(v.lifecycle, Lifecycle::Running, "{prefix}: {v:?}");
    println!("{prefix}: health {:?}", v.health);
    println!("{prefix}: relay refusals {refusals:?}");
    Observed {
        view: v,
        events,
        refusals,
    }
}

/// The health the snapshot reported is `want`, and a reader resuming from the cursor before
/// `activate` saw it as a `health` event of the incarnation (none for `unobserved`).
fn reads(o: &Observed, want: HealthState) -> Result<(), String> {
    if o.view.health != want {
        return Err(format!(
            "the snapshot reported {:?}, not {want:?}",
            o.view.health
        ));
    }
    let wire = serde_json::to_value(want).unwrap();
    let seen: Vec<&Event> = o
        .events
        .iter()
        .filter(|e| e.kind == "health" && e.incarnation == o.view.incarnation)
        .collect();
    match want {
        HealthState::Unobserved if seen.is_empty() => Ok(()),
        HealthState::Unobserved => Err(format!("a health event for an unprobed job: {seen:?}")),
        _ if seen.iter().any(|e| e.data.get("health") == Some(&wire)) => Ok(()),
        _ => Err(format!(
            "no health event {wire} after the cursor: {:?}",
            o.events
        )),
    }
}

fn job_port(h: &NativeHarness) -> u16 {
    fastenv::conformance::IngressControl::job_port(h)
}

fn server_argv(h: &NativeHarness) -> Vec<String> {
    fastenv::conformance::IngressControl::server_argv(h, &format!("health-{}", &uuid()[..12]))
}

fn never_ready(h: &NativeHarness) -> Observed {
    let port = job_port(h);
    let sp = spec(
        h,
        vec!["/bin/sleep".into(), "300".into()],
        Some(ReadinessProbe::Tcp {
            deadline_secs: None,
            port,
        }),
    );
    run(h, "never-ready", sp)
}

#[test]
fn a_job_that_answers_its_tcp_probe_reads_healthy() {
    let Some(h) = start(None) else {
        return;
    };
    let port = job_port(&h);
    let sp = spec(
        &h,
        server_argv(&h),
        Some(ReadinessProbe::Tcp {
            deadline_secs: None,
            port,
        }),
    );
    let o = run(&h, "tcp-ready", sp);
    reads(&o, HealthState::Healthy).unwrap();
}

#[test]
fn a_job_that_answers_its_http_probe_reads_healthy() {
    let Some(h) = start(None) else {
        return;
    };
    let port = job_port(&h);
    let sp = spec(
        &h,
        server_argv(&h),
        Some(ReadinessProbe::Http {
            deadline_secs: None,
            port,
            path: HEALTH_PATH.to_owned(),
        }),
    );
    let o = run(&h, "http-ready", sp);
    reads(&o, HealthState::Healthy).unwrap();
}

#[test]
fn a_job_that_never_answers_its_probe_reads_unhealthy() {
    let Some(h) = start(None) else {
        return;
    };
    let o = never_ready(&h);
    reads(&o, HealthState::Unhealthy).unwrap();
}

#[test]
fn a_job_with_no_probe_reads_unobserved() {
    let Some(h) = start(None) else {
        return;
    };
    let sp = spec(&h, server_argv(&h), None);
    let o = run(&h, "no-probe", sp);
    reads(&o, HealthState::Unobserved).unwrap();
}

/// The defeat run: a server that reports healthy without probing fails the never-ready check.
#[test]
fn defeat_healthy_without_a_probe_fails_the_never_ready_check() {
    let Some(h) = start(Some(Defeat::HealthyWithoutProbe)) else {
        return;
    };
    let o = never_ready(&h);
    let got = reads(&o, HealthState::Unhealthy);
    println!("defeat: {got:?}");
    assert!(
        matches!(&got, Err(e) if e.contains("Healthy")),
        "a job that never listens must not pass the never-ready check when the server skips the probe: {got:?}"
    );
}

/// True when the server's launcher lists `relay-probe-reuse`: its relay agent keeps a refused probe
/// pair open, so the server gives the pair back. A launcher installed before it cannot run the slow
/// start, and the test says so.
fn reuses_probe_pairs(h: &NativeHarness) -> bool {
    let out = std::process::Command::new(h.server().launcher())
        .arg("features")
        .output();
    let listed = out.as_ref().is_ok_and(|o| {
        String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .any(|f| f == "relay-probe-reuse")
    });
    if !listed {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!(
                "native health slow start: the launcher {} does not list relay-probe-reuse; \
             install this workspace's fastenv-ns (scripts/build-fastenv-ns.sh) to run it",
                h.server().launcher().display()
            ),
        );
    }
    listed
}

/// A job that starts listening only after six seconds. Probes retry every 50 ms with nothing accepting,
/// so `activate` probes it well over 64 times (the most pairs a job holds) and over the harness's 48
/// health pairs before it answers.
fn slow_start(h: &NativeHarness) -> Observed {
    let port = job_port(h);
    let mut argv = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        "sleep 6; exec \"$@\"".to_owned(),
        "sh".to_owned(),
    ];
    argv.extend(server_argv(h));
    let sp = spec(
        h,
        argv,
        Some(ReadinessProbe::Tcp {
            deadline_secs: None,
            port,
        }),
    );
    let started = std::time::Instant::now();
    let o = run(h, "slow-start", sp);
    println!("slow-start: activate and read in {:?}", started.elapsed());
    o
}

/// A job that starts listening after `delay` seconds, probed with `deadline_secs`.
fn delayed_start(h: &NativeHarness, delay: u32, deadline_secs: Option<u64>) -> Observed {
    let port = job_port(h);
    let mut argv = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        format!("sleep {delay}; exec \"$@\""),
        "sh".to_owned(),
    ];
    argv.extend(server_argv(h));
    let sp = spec(
        h,
        argv,
        Some(ReadinessProbe::Tcp {
            deadline_secs,
            port,
        }),
    );
    run(h, "delayed-start", sp)
}

/// A service that declares a 40 s deadline is given it, per service: it listens after 13 s, past the
/// daemon's 10 s default, and still reads healthy (`melt-deploy-carries-health-deadline-to-fastenv`).
#[test]
fn a_per_service_deadline_beyond_the_daemon_default_lets_a_slow_service_read_healthy() {
    let Some(h) = start(None) else {
        return;
    };
    let o = delayed_start(&h, 13, Some(40));
    reads(&o, HealthState::Healthy).unwrap();
}

/// The defeat run: the same service with no deadline gets the daemon's 10 s and reads unhealthy.
#[test]
fn defeat_a_service_with_no_deadline_gets_the_daemon_default_and_reads_unhealthy() {
    let Some(h) = start(None) else {
        return;
    };
    let o = delayed_start(&h, 13, None);
    let got = reads(&o, HealthState::Healthy);
    assert!(
        matches!(&got, Err(e) if e.contains("Unhealthy")),
        "no deadline keeps the 10 s default: {got:?}"
    );
}

/// A probe that found nothing accepting spends no relay pair, so a slow start probed more than 64
/// times still reads healthy (`relay::Relay::give_back`).
#[test]
fn a_slow_start_probed_more_than_64_times_still_reads_healthy() {
    let Some(h) = start(None) else {
        return;
    };
    if !reuses_probe_pairs(&h) {
        return;
    }
    let o = slow_start(&h);
    reads(&o, HealthState::Healthy).unwrap();
    let probes = o
        .refusals
        .get("destination-unreachable")
        .copied()
        .unwrap_or(0);
    assert!(
        probes > 64,
        "the slow start was probed only {probes} times before it answered: {:?}",
        o.refusals
    );
    assert!(
        !o.refusals.contains_key("slots-exhausted") && !o.refusals.contains_key("agent-gone"),
        "a refused probe spent its pair: {:?}",
        o.refusals
    );
}

/// The defeat run: a relay that spends a pair on every refused probe runs out of pairs before the slow
/// start listens, and the job reads unhealthy.
#[test]
fn defeat_a_refused_probe_that_spends_its_pair_fails_the_slow_start() {
    let Some(h) = start(Some(Defeat::RelayRefusedProbeSpendsPair)) else {
        return;
    };
    if !reuses_probe_pairs(&h) {
        return;
    }
    let o = slow_start(&h);
    let got = reads(&o, HealthState::Healthy);
    println!("defeat: {got:?}");
    assert!(
        matches!(&got, Err(e) if e.contains("Unhealthy")),
        "a relay that spends a pair per refused probe must fail the slow start: {got:?}"
    );
}
