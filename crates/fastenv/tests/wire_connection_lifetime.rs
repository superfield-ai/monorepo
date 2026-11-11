// wire_connection_lifetime.rs — a native job outlives the connection that
// prepared it (feature `fastenv-job-outlives-preparing-connection`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("A job's lifetime is the server's,
//     not a connection's")
//   - docs/technical/runtime-architecture/03-architecture.md (clients reconnect;
//     daemon death)
//
// What runs here. A throwaway version 1 server launches jobs with the
// fastenv-ns named by `FASTENV_THROWAWAY_NS` (or built from this workspace),
// in a delegated cgroup. One connection creates, prepares and activates a real
// `/bin/sh` job and is then closed. A second connection sees the job running,
// the job's process is still alive, and the second connection stops and
// removes it: the process is gone and its cgroup with it. A restart of the
// server, which is a daemon death in this process, still ends a job the old
// server started. Where the host allows no throwaway server, each test prints
// `not run:` with the refusal's name. Evidence tier: grant evidence from an
// unprotected developer host, advisory.
//
// The defeat run. `Defeat::LaunchOnConnectionThread` starts fastenv-ns from
// the thread serving the connection that sent `prepare` again. fastenv-ns sets
// a parent-death signal, which Linux sends when that thread ends, so the job
// dies when the first connection closes and the test fails.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fastenv::backend::{
    Backend, Credentials, DeploymentId, Envelope, Generation, ImageRef, IncarnationId, Lifecycle,
    Limits, Mutation, NetworkSpec, Operation, OperationState, RequestId, Scope, ServiceId,
    ServiceSpec, SessionId, UnixTransport, WireBackend, PROTOCOL_VERSION,
};
use fastenv::journal::cgroup_name;
use fastenv::recovery::cgroup_members;
use fastenv::socket_grant::Grant;
use fastenv::throwaway::{Hooks, Integrations, Launcher, Options, ThrowawayServer};
use fastenv::wire_serve::HostBind;
use fastenv::wire_server::Defeat;
use serde_json::Value;

const PRINCIPAL: &str = "caller";
const DEPLOYMENT: &str = "shop";
const SERVICE: &str = "lifetime";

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
                "not run: a job outlives its preparing connection: {}",
                e.name()
            );
            None
        }
    }
}

fn digest() -> String {
    format!("sha256:{}", "c".repeat(64))
}

fn scope() -> Scope {
    Scope {
        deployment_id: DeploymentId::parse(DEPLOYMENT).unwrap(),
        service_id: ServiceId::parse(SERVICE).unwrap(),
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
        services: set(&[SERVICE]),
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

fn spec() -> ServiceSpec {
    ServiceSpec {
        image: ImageRef {
            repository: "acme/lifetime".into(),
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
            wall_clock_secs: None,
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
    SessionId::parse("00000000-0000-4000-8000-000000000001").unwrap()
}

fn envelope(
    request: u64,
    generation: Option<u64>,
    incarnation: Option<&IncarnationId>,
    body: Mutation,
) -> Envelope {
    Envelope {
        protocol: 1,
        session: session(),
        request: RequestId::parse(&format!("00000000-0000-4000-8000-{request:012x}")).unwrap(),
        scope: scope(),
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

/// A fresh connection to the server, negotiated with this process's token.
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

/// True when `pid` is gone within `limit`.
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

/// Create, prepare and activate the service on one connection, then close it. Returns the
/// incarnation and the job's host pid.
fn run_on_a_connection_then_close_it(s: &ThrowawayServer, token: &str) -> (IncarnationId, u32) {
    let first = connect(s, token);
    let created = first
        .submit(&envelope(1, None, None, Mutation::Create { spec: spec() }))
        .expect("create");
    succeeded(&created);
    let prepared = first
        .submit(&envelope(2, Some(1), None, Mutation::Prepare))
        .expect("prepare");
    let inc = IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    let activated = first
        .submit(&envelope(3, Some(1), Some(&inc), Mutation::Activate))
        .expect("activate");
    let pid = succeeded(&activated)["pid"]
        .as_u64()
        .expect("activate reports the pid") as u32;
    assert!(alive(pid), "the job runs once activated");
    // The connection that prepared and activated the job closes here.
    drop(first);
    (inc, pid)
}

fn service(c: &WireBackend<UnixTransport>) -> fastenv::backend::ServiceView {
    let snap = c.snapshot(&scope()).expect("snapshot");
    assert_eq!(snap.services.len(), 1, "{snap:?}");
    snap.services[0].clone()
}

#[test]
fn a_job_outlives_the_connection_that_prepared_it_and_ends_at_its_stop() {
    let Some(s) = start(&Hooks::default()) else {
        return;
    };
    let token = s
        .enroll_self(PRINCIPAL, &grant())
        .expect("enroll this process");
    let (inc, pid) = run_on_a_connection_then_close_it(&s, &token);

    // Linux sends a parent-death signal at once when the forking thread ends. A job tied to the closed
    // connection is dead well inside this window.
    assert!(
        !gone_within(pid, Duration::from_secs(3)),
        "the job {pid} died when the connection that prepared it closed"
    );

    let second = connect(&s, &token);
    let view = service(&second);
    assert_eq!(view.incarnation.as_ref(), Some(&inc), "{view:?}");
    assert_eq!(view.lifecycle, Lifecycle::Running, "{view:?}");
    assert!(
        alive(pid),
        "the job still runs, seen from a second connection"
    );

    // No process outlives its incarnation's stop or remove.
    let stopped = second
        .submit(&envelope(
            4,
            Some(1),
            Some(&inc),
            Mutation::Stop { grace_secs: 1 },
        ))
        .expect("stop");
    succeeded(&stopped);
    assert!(
        gone_within(pid, Duration::from_secs(10)),
        "the job {pid} outlived its stop"
    );
    let dir = s.cgroup().join(cgroup_name(&inc));
    let members = cgroup_members(&dir).expect("read the incarnation's cgroup");
    assert!(
        members.as_deref().unwrap_or_default().is_empty(),
        "a process is left in the stopped incarnation's cgroup: {members:?}"
    );
    let removed = second
        .submit(&envelope(5, Some(1), Some(&inc), Mutation::Remove))
        .expect("remove");
    succeeded(&removed);
    assert_eq!(
        cgroup_members(&dir).expect("read the removed cgroup"),
        None,
        "remove leaves no cgroup behind"
    );
}

#[test]
fn a_job_still_ends_when_its_server_dies() {
    let Some(s) = start(&Hooks::default()) else {
        return;
    };
    let token = s
        .enroll_self(PRINCIPAL, &grant())
        .expect("enroll this process");
    let (inc, pid) = run_on_a_connection_then_close_it(&s, &token);
    assert!(
        !gone_within(pid, Duration::from_secs(1)),
        "the job {pid} died with its connection"
    );
    // A restart stops the server as a daemon death does. The launch thread ends with it, and the
    // parent-death signal ends the job: the server is what the job's lifetime is tied to.
    s.restart(&Hooks::default()).expect("restart the server");
    assert!(
        gone_within(pid, Duration::from_secs(10)),
        "the job {pid} ({inc}) outlived the server that started it"
    );
}

#[test]
fn defeat_a_job_launched_from_the_connection_thread_dies_with_that_connection() {
    let hooks = Hooks {
        defeat: Some(Defeat::LaunchOnConnectionThread),
        ..Hooks::default()
    };
    let Some(s) = start(&hooks) else {
        return;
    };
    let token = s
        .enroll_self(PRINCIPAL, &grant())
        .expect("enroll this process");
    let (_inc, pid) = run_on_a_connection_then_close_it(&s, &token);
    assert!(
        gone_within(pid, Duration::from_secs(10)),
        "launched from the connection's thread, the job {pid} must die when that connection closes"
    );
}
