// throwaway_watchdog.rs — the throwaway server starts and holds its domain
// watchdog, so a timed job is admitted (feature
// `fastenv-throwaway-starts-domain-watchdog`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("Starting the domain watchdog", and
//     "The independent domain watchdog, as implemented")
//   - docs/technical/runtime-architecture/03-architecture.md (one watchdog per
//     domain; losing it closes timed-job admission)
//   - docs/technical/runtime-architecture/11-testing.md (kill the watchdog and
//     verify admission closes and the serving process reconciles)
//
// What runs here. A throwaway version 1 server launches jobs with the
// fastenv-ns named by `FASTENV_THROWAWAY_NS` (or built from this workspace),
// in a delegated cgroup, and starts the domain watchdog as its own process.
// A real `/bin/sh` job with `limits.wall_clock_secs` is admitted and the
// watchdog ends it at its deadline, through a pidfd, by its own record. The
// watchdog is then ended with SIGKILL, and a new timed job is refused
// `watchdog-unavailable` by field and capability. Where the host allows no
// throwaway server, each test prints `not run:` with the refusal's name.
// Evidence tier: grant evidence from an unprotected developer host, advisory.
//
// The defeat run. `Defeat::NoIndependentDeadline` drops the admission check
// for a timed job (`admit_deadline`) and the enrollment. With the watchdog
// ended, the same timed job is then admitted, which is exactly what the
// refusal assertion of the first test fails on.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fastenv::backend::{
    Backend, BackendError, Credentials, DeploymentId, Envelope, Generation, ImageRef,
    IncarnationId, Limits, Mutation, NetworkSpec, Operation, OperationState, Refusal, RequestId,
    Scope, ServiceId, ServiceSpec, SessionId, UnixTransport, WireBackend, PROTOCOL_VERSION,
};
use fastenv::socket_grant::Grant;
use fastenv::throwaway::{Hooks, Integrations, Launcher, Options, ThrowawayServer};
use fastenv::watchdog::{Outcome, Supervision, Verdict, WatchdogObservation};
use fastenv::wire_serve::HostBind;
use fastenv::wire_server::Defeat;
use serde_json::Value;

const PRINCIPAL: &str = "caller";
const DEPLOYMENT: &str = "shop";
const SERVICES: [&str; 4] = ["timed", "after-loss", "running", "defeated"];
/// The deadline of the job the watchdog must end.
const DEADLINE_SECS: u64 = 2;

fn parent() -> PathBuf {
    match std::env::var_os("FASTENV_THROWAWAY_PARENT") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp/ft"),
    }
}

fn launcher() -> Launcher {
    match std::env::var_os("FASTENV_THROWAWAY_NS") {
        Some(p) => Launcher::Named(PathBuf::from(p)),
        None => Launcher::Workspace {
            workspace: Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .unwrap()
                .to_path_buf(),
            target_dir: Path::new(env!("CARGO_TARGET_TMPDIR")).join("fastenv-ns-build"),
        },
    }
}

fn start(hooks: &Hooks) -> Option<ThrowawayServer> {
    let opts = Options {
        launcher: launcher(),
        parent: parent(),
        integrations: Integrations {
            host_binds: ["/usr", "/bin", "/lib", "/lib64"]
                .iter()
                .filter(|p| Path::new(p).exists())
                .map(|p| HostBind {
                    source: PathBuf::from(p),
                    target: PathBuf::from(p),
                })
                .collect(),
            ..Integrations::default()
        },
    };
    match ThrowawayServer::start_with(&opts, hooks) {
        Ok(s) => Some(s),
        Err(e) => {
            println!(
                "not run: the throwaway server's domain watchdog: {}",
                e.name()
            );
            None
        }
    }
}

fn digest() -> String {
    format!("sha256:{}", "d".repeat(64))
}

fn scope(service: &str) -> Scope {
    Scope {
        deployment_id: DeploymentId::parse(DEPLOYMENT).unwrap(),
        service_id: ServiceId::parse(service).unwrap(),
    }
}

fn grant() -> Grant {
    let set = |v: &[&str]| -> BTreeSet<String> { v.iter().map(|s| s.to_string()).collect() };
    Grant {
        ops: set(&[
            "capabilities",
            "create",
            "prepare",
            "activate",
            "status",
            "operation",
            "stop",
            "remove",
        ]),
        deployments: set(&[DEPLOYMENT]),
        services: set(&SERVICES),
        images: set(&[&digest()]),
        endpoints: BTreeSet::new(),
        mounts: BTreeSet::new(),
        tiers: set(&["grant"]),
        profiles: set(&["native-worker"]),
        ceilings: [
            ("memory_bytes", 1u64 << 40),
            ("cpus", 8_000),
            ("pids", 4_096),
            ("disk_bytes", 1 << 40),
            ("wall_clock_secs", 86_400),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
        mutation_budget: None,
        // SCOUT(fastenv-one-verb-reader-for-gate-and-server) REMOVE: drop this `delegate` field when Grant.delegate is deleted.
        delegate: false,
    }
}

/// A job that would run for five minutes, bounded by `wall_clock_secs`.
fn timed_spec(wall_clock_secs: u64) -> ServiceSpec {
    ServiceSpec {
        image: ImageRef {
            repository: "acme/timed".into(),
            digest: digest(),
        },
        command: vec!["/bin/sh".into(), "-c".into(), "exec sleep 300".into()],
        env: BTreeMap::new(),
        network: NetworkSpec::default(),
        limits: Limits {
            memory_bytes: Some(64 << 20),
            cpus: Some(0.5),
            pids: Some(64),
            disk_bytes: Some(64 << 20),
            wall_clock_secs: Some(wall_clock_secs),
        },
        tier: "grant".into(),
        profile: "native-worker".into(),
        credentials: Credentials {
            mode: "none".into(),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
    }
}

fn session() -> SessionId {
    SessionId::parse("00000000-0000-4000-8000-000000000002").unwrap()
}

fn envelope(
    request: u64,
    service: &str,
    generation: Option<u64>,
    incarnation: Option<&IncarnationId>,
    body: Mutation,
) -> Envelope {
    Envelope {
        protocol: 1,
        session: session(),
        request: RequestId::parse(&format!("00000000-0000-4000-8000-{request:012x}")).unwrap(),
        scope: scope(service),
        expected_generation: generation.and_then(Generation::new),
        incarnation: incarnation.cloned(),
        body,
    }
}

fn succeeded(op: &Operation) -> &Value {
    match &op.state {
        OperationState::Succeeded { result } => result,
        other => panic!("expected success, got {other:?}"),
    }
}

fn connect(s: &ThrowawayServer, token: &str) -> WireBackend<UnixTransport> {
    let t = UnixTransport::connect(s.socket()).expect("connect to the throwaway server");
    WireBackend::connect_with_token(t, &[PROTOCOL_VERSION], token).expect("negotiate version 1")
}

fn alive(pid: u32) -> bool {
    matches!(
        fastenv::recovery::observe_proc(Path::new("/proc"), pid),
        Ok(Some(_))
    )
}

fn gone_within(pid: u32, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    !alive(pid)
}

/// Create the service and prepare it. `Ok` is the admitted incarnation; `Err` is the refusal.
fn create_and_prepare(
    c: &WireBackend<UnixTransport>,
    request: u64,
    service: &str,
    wall_clock_secs: u64,
) -> Result<IncarnationId, Refusal> {
    let created = c
        .submit(&envelope(
            request,
            service,
            None,
            None,
            Mutation::Create {
                spec: timed_spec(wall_clock_secs),
            },
        ))
        .expect("create");
    succeeded(&created);
    match c.submit(&envelope(
        request + 1,
        service,
        Some(1),
        None,
        Mutation::Prepare,
    )) {
        Ok(op) => Ok(IncarnationId::parse(
            succeeded(&op)["incarnation"]
                .as_str()
                .expect("prepare names the incarnation"),
        )
        .unwrap()),
        Err(BackendError::Refused(r)) => Err(r),
        Err(other) => panic!("prepare failed other than by a refusal: {other:?}"),
    }
}

fn activate(
    c: &WireBackend<UnixTransport>,
    request: u64,
    service: &str,
    inc: &IncarnationId,
) -> u32 {
    let activated = c
        .submit(&envelope(
            request,
            service,
            Some(1),
            Some(inc),
            Mutation::Activate,
        ))
        .expect("activate");
    succeeded(&activated)["pid"]
        .as_u64()
        .expect("activate reports the pid") as u32
}

/// Wait for the watchdog's terminal record of `inc`. The job's process goes before the record: the
/// watchdog waits for the job's cgroup to empty before it writes it.
fn wait_outcome(s: &ThrowawayServer, inc: &IncarnationId, limit: Duration) -> Outcome {
    let deadline = Instant::now() + limit;
    loop {
        match s.server().deadlines().outcome(inc) {
            Ok(Some(o)) => return o,
            other if Instant::now() >= deadline => {
                let log =
                    std::fs::read_to_string(s.root().join("watchdog.log")).unwrap_or_default();
                panic!("the watchdog never recorded the end of {inc}: {other:?}; its log: {log}")
            }
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Assert the refusal a timed job gets while no watchdog holds the domain.
fn assert_watchdog_unavailable(r: &Refusal) {
    assert_eq!(r.field, "limits.wall_clock_secs", "{r}");
    assert!(r.reason.starts_with("watchdog-unavailable"), "{r}");
    assert_eq!(r.missing_capability.as_deref(), Some("deadline"), "{r}");
}

/// The throwaway server's watchdog is its own live process, and the server reads it as live.
fn assert_watchdog_held(s: &ThrowawayServer) -> u32 {
    let pid = s
        .watchdog_pid()
        .expect("the throwaway server holds a watchdog");
    assert_ne!(pid, std::process::id(), "the watchdog is its own process");
    assert!(alive(pid), "the watchdog {pid} runs");
    match s.server().deadlines().supervision() {
        Supervision::Live { pid: live, .. } => {
            assert_eq!(live, pid, "the server reads this watchdog")
        }
        other => panic!("the server reads no live watchdog: {other:?}"),
    }
    pid
}

#[test]
fn a_timed_job_is_admitted_and_ended_at_its_deadline_then_refused_once_the_watchdog_is_gone() {
    let Some(s) = start(&Hooks::default()) else {
        return;
    };
    let dog = assert_watchdog_held(&s);
    let token = s
        .enroll_self(PRINCIPAL, &grant())
        .expect("enroll this process");
    let c = connect(&s, &token);

    // Admitted: the deadline is enrolled and acknowledged before the job may run.
    let inc = create_and_prepare(&c, 1, SERVICES[0], DEADLINE_SECS)
        .unwrap_or_else(|r| panic!("a timed job under a live watchdog was refused: {r}"));
    assert!(
        matches!(
            s.server().deadlines().observation(&inc),
            WatchdogObservation::Acknowledged { .. }
        ),
        "{:?}",
        s.server().deadlines().observation(&inc)
    );
    let pid = activate(&c, 3, SERVICES[0], &inc);
    assert!(alive(pid), "the timed job runs once activated");

    // Ended at its deadline by the watchdog, not by the server and not by its own exit.
    assert!(
        gone_within(pid, Duration::from_secs(DEADLINE_SECS + 20)),
        "the timed job {pid} outlived its {DEADLINE_SECS}s deadline"
    );
    let outcome = wait_outcome(&s, &inc, Duration::from_secs(20));
    assert!(
        matches!(outcome.verdict, Verdict::Enforced { pinned: true, .. }),
        "the watchdog must have ended the pinned process: {outcome:?}"
    );

    // The watchdog dies. Timed-job admission closes, by field and capability.
    assert_eq!(s.stop_watchdog(), Some(dog));
    assert!(
        gone_within(dog, Duration::from_secs(5)),
        "the watchdog {dog} is gone"
    );
    let refused = create_and_prepare(&c, 10, SERVICES[1], DEADLINE_SECS)
        .expect_err("a timed job with no live watchdog must be refused");
    assert_watchdog_unavailable(&refused);
}

#[test]
fn losing_the_watchdog_under_a_running_timed_job_never_reads_as_a_met_deadline() {
    let Some(s) = start(&Hooks::default()) else {
        return;
    };
    let dog = assert_watchdog_held(&s);
    let token = s
        .enroll_self(PRINCIPAL, &grant())
        .expect("enroll this process");
    let c = connect(&s, &token);
    let inc = create_and_prepare(&c, 1, SERVICES[2], 300).expect("admit a timed job");
    let pid = activate(&c, 3, SERVICES[2], &inc);

    s.stop_watchdog();
    assert!(
        gone_within(dog, Duration::from_secs(5)),
        "the watchdog {dog} is gone"
    );
    // The loss alone ends nothing, and the admitted deadline reads unavailable, never met.
    assert!(
        alive(pid),
        "losing the watchdog does not by itself end a running job"
    );
    match s.server().deadlines().observation(&inc) {
        WatchdogObservation::Unavailable { reason } => {
            assert!(reason.contains("watchdog"), "{reason}")
        }
        other => panic!("an unsupervised deadline must read unavailable: {other:?}"),
    }
    let refused = create_and_prepare(&c, 10, SERVICES[1], 300)
        .expect_err("a timed job with no live watchdog must be refused");
    assert_watchdog_unavailable(&refused);
    drop(c);

    // The server dies with no watchdog. The job ends with its server, and the next server
    // reconciles the deadline it admitted: released or terminated, never supervised or met.
    let view = s.restart(&Hooks::default()).expect("restart the server");
    assert!(
        gone_within(pid, Duration::from_secs(10)),
        "the timed job {pid} outlived its server"
    );
    assert!(
        view.deadlines_terminated_unsupervised.contains(&inc)
            || view.deadlines_released.contains(&inc),
        "the restart did not reconcile the unsupervised deadline: {view:?}"
    );
    assert!(!view.deadlines_supervised.contains(&inc), "{view:?}");
    if let Ok(Some(o)) = s.server().deadlines().outcome(&inc) {
        assert!(
            !matches!(o.verdict, Verdict::Enforced { .. }),
            "no watchdog ran, so none enforced the deadline: {o:?}"
        );
    }

    // A new generation takes the domain, and timed jobs are admitted again.
    let epoch = s.start_watchdog().expect("start the next watchdog");
    assert!(
        epoch >= 2,
        "the next watchdog takes a new epoch, got {epoch}"
    );
    // The restarted server has its own authority, so this process is enrolled again.
    let token = s
        .enroll_self(PRINCIPAL, &grant())
        .expect("enroll this process again");
    let c = connect(&s, &token);
    let inc = create_and_prepare(&c, 20, SERVICES[3], 300)
        .unwrap_or_else(|r| panic!("a timed job under the new watchdog was refused: {r}"));
    assert!(matches!(
        s.server().deadlines().observation(&inc),
        WatchdogObservation::Acknowledged { epoch: e } if e == epoch
    ));
}

#[test]
fn defeat_a_timed_job_is_admitted_with_no_live_watchdog() {
    let hooks = Hooks {
        defeat: Some(Defeat::NoIndependentDeadline),
        ..Hooks::default()
    };
    let Some(s) = start(&hooks) else {
        return;
    };
    assert_watchdog_held(&s);
    s.stop_watchdog();
    let token = s
        .enroll_self(PRINCIPAL, &grant())
        .expect("enroll this process");
    let c = connect(&s, &token);
    // With the admission check dropped, the refusal the first test asserts does not happen.
    let admitted = create_and_prepare(&c, 1, SERVICES[3], DEADLINE_SECS);
    assert!(
        admitted.is_ok(),
        "defeated, a timed job with no live watchdog must be admitted: {admitted:?}"
    );
}
