// wire_replace.rs — `replace` on the version 1 lifecycle server, driven end to
// end over a real unix socket by the real client (feature
// `fastenv-native-server-replace`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("Service identities", the
//     Generation row, and "replace, as implemented")
//   - docs/technical/runtime-architecture/04-fastenv-service.md (`replace`)
//
// What is real and what is a fixture is the same as in wire_lifecycle.rs: the
// daemon is a separate process, the socket carries SO_PASSCRED, every line
// presents a signed job token, the journal is fsynced, the barrier is a real
// pipe and the service is a real `/bin/sh` that execs `sleep`. cgroup v2
// delegation is the one fixture (`wire_server::fixture`). This is advisory
// developer-host evidence, never grant-tier proof.
//
// The defeat run, at the end of this file:
//   - `defeat_run_without_the_generation_compare_a_stale_replace_overwrites_the_spec`
//     turns off `replace`'s compare-and-swap. A replace naming a stale
//     generation then allocates the next one. With the compare on it is refused
//     by name and nothing changes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastenv::backend::{
    Backend, BackendError, Credentials, DeploymentId, Envelope, Generation, ImageRef,
    IncarnationId, Lifecycle, Limits, Mutation, NetworkSpec, Operation, OperationState, RequestId,
    Scope, ServiceId, ServiceSpec, SessionId, UnixTransport, WireBackend,
};
use fastenv::journal::{IncarnationView, Journal, Options};
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::socket_grant::{Enrollment, Grant, Peer};
use fastenv::wire_server::{self, fixture, CrashPoint};
use serde_json::{json, Value};

const PRINCIPAL: &str = "caller";
const JOB: &str = "job-wire-replace";
const DEPLOYMENT: &str = "shop";
const SERVICE: &str = "render";

fn digest() -> String {
    format!("sha256:{}", "c".repeat(64))
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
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
            "replace",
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

/// One service spec. `tag` names the directory its entrypoint records into, so
/// two generations' specs differ and a test can tell which spec a process ran.
fn spec(job_dir: &Path, tag: &str) -> ServiceSpec {
    std::fs::create_dir_all(job_dir.join(tag)).unwrap();
    ServiceSpec {
        image: ImageRef {
            repository: "acme/render".into(),
            digest: digest(),
        },
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!(
                "echo ran >> {}/ran; exec sleep 300",
                job_dir.join(tag).display()
            ),
        ],
        env: BTreeMap::new(),
        network: NetworkSpec::default(),
        limits: Limits {
            memory_bytes: Some(256 << 20),
            cpus: Some(1.0),
            pids: Some(64),
            disk_bytes: Some(64 << 20),
            wall_clock_secs: Some(0),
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

fn envelope(
    session: &SessionId,
    request: u64,
    generation: Option<u64>,
    incarnation: Option<&IncarnationId>,
    body: Mutation,
) -> Envelope {
    Envelope {
        protocol: 1,
        session: session.clone(),
        request: RequestId::parse(&uuid(request)).unwrap(),
        scope: scope(),
        expected_generation: generation.and_then(Generation::new),
        incarnation: incarnation.cloned(),
        body,
    }
}

// ---- the fixture ------------------------------------------------------------

struct Fixture {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    job: PathBuf,
    sock: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        // A short base: a unix socket path is bounded well under PATH_MAX.
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix(&format!("fe-repl-{tag}-"))
            .tempdir_in(&base)
            .unwrap();
        let dir = tmp.path().to_path_buf();
        let job = dir.join("job");
        std::fs::create_dir_all(&job).unwrap();
        Fixture {
            _tmp: tmp,
            sock: dir.join("s"),
            dir,
            job,
        }
    }

    /// Start a daemon over this fixture's state, writing its token to
    /// `<dir>/<name>`, and wait until it serves. The caller it enrolls is this
    /// test process.
    fn daemon(&self, name: &str, extra: &[(&str, &str)]) -> Daemon {
        let token_path = self.dir.join(name);
        let _ = std::fs::remove_file(&token_path);
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "wire_replace_daemon_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FASTENV_WIRE_DAEMON", "1")
        .env("FASTENV_WIRE_DIR", &self.dir)
        .env("FASTENV_WIRE_JOB", &self.job)
        .env("FASTENV_WIRE_SOCKET", &self.sock)
        .env("FASTENV_WIRE_TOKEN", &token_path)
        .env("FASTENV_WIRE_CLIENT_PID", std::process::id().to_string())
        .stdin(Stdio::null());
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let child = cmd.spawn().expect("spawn the daemon");
        let deadline = Instant::now() + Duration::from_secs(30);
        let token = loop {
            if let Ok(t) = std::fs::read_to_string(&token_path) {
                if !t.trim().is_empty() {
                    break t.trim().to_owned();
                }
            }
            assert!(
                Instant::now() < deadline,
                "the daemon never issued a token; see its output above"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        Daemon {
            child,
            token,
            sock: self.sock.clone(),
        }
    }

    /// Every incarnation the journal holds. Only call it with no daemon running.
    fn incarnations(&self) -> Vec<IncarnationView> {
        let (j, _) = Journal::open(
            &self.dir.join("state").join("journal"),
            Options::new(&host_boot_id().unwrap(), "/fastenv-fixture"),
        )
        .expect("open the journal for reading");
        j.all_incarnations()
    }

    /// The generation and spec digests the journal holds. Only call it with no
    /// daemon running.
    fn generations(&self) -> (Option<Generation>, Vec<Option<String>>) {
        let (j, _) = Journal::open(
            &self.dir.join("state").join("journal"),
            Options::new(&host_boot_id().unwrap(), "/fastenv-fixture"),
        )
        .expect("open the journal for reading");
        let current = j.current_generation(PRINCIPAL, &scope());
        let digests = (1..=current.map(Generation::get).unwrap_or(0))
            .map(|g| j.spec_digest_of(PRINCIPAL, &scope(), Generation::new(g).unwrap()))
            .collect();
        (current, digests)
    }

    fn stored_specs(&self) -> usize {
        std::fs::read_dir(self.dir.join("state").join("specs"))
            .map(|it| {
                it.filter_map(Result::ok)
                    .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                    .count()
            })
            .unwrap_or(0)
    }

    fn ran_lines(&self, tag: &str) -> usize {
        std::fs::read_to_string(self.job.join(tag).join("ran"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    fn wait_ran(&self, tag: &str) -> usize {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.ran_lines(tag) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.ran_lines(tag)
    }
}

struct Daemon {
    child: Child,
    token: String,
    sock: PathBuf,
}

impl Daemon {
    fn client(&self) -> WireBackend<UnixTransport> {
        let t = UnixTransport::connect(&self.sock).expect("connect to the daemon");
        WireBackend::connect_with_token(t, &[1], &self.token).expect("negotiate version 1")
    }

    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn wait_for_crash(mut self) -> i32 {
        self.child
            .wait()
            .expect("wait for the daemon")
            .code()
            .unwrap_or(-1)
    }
}

fn alive(pid: u32) -> bool {
    matches!(
        fastenv::recovery::observe_proc(Path::new("/proc"), pid),
        Ok(Some(_))
    )
}

fn wait_gone(pid: u32, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    !alive(pid)
}

fn succeeded(op: &Operation) -> &Value {
    match &op.state {
        OperationState::Succeeded { result } => result,
        other => panic!("expected success, got {other:?}"),
    }
}

fn session() -> SessionId {
    SessionId::parse(&uuid(1)).unwrap()
}

/// Create the service at generation 1 with spec `tag`, prepare and activate it.
/// Returns the incarnation and its host pid.
fn running(
    c: &WireBackend<UnixTransport>,
    f: &Fixture,
    tag: &str,
    first: u64,
) -> (IncarnationId, u32) {
    let s = session();
    let created = c
        .submit(&envelope(
            &s,
            first,
            None,
            None,
            Mutation::Create {
                spec: spec(&f.job, tag),
            },
        ))
        .expect("create");
    assert_eq!(succeeded(&created)["generation"], json!(1));
    start(c, 1, first + 1)
}

/// Prepare and activate the current generation `g`.
fn start(c: &WireBackend<UnixTransport>, g: u64, first: u64) -> (IncarnationId, u32) {
    let s = session();
    let prepared = c
        .submit(&envelope(&s, first, Some(g), None, Mutation::Prepare))
        .expect("prepare");
    let inc = IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    let activated = c
        .submit(&envelope(
            &s,
            first + 1,
            Some(g),
            Some(&inc),
            Mutation::Activate,
        ))
        .expect("activate");
    let pid = succeeded(&activated)["pid"].as_u64().unwrap() as u32;
    (inc, pid)
}

fn replace(
    c: &WireBackend<UnixTransport>,
    f: &Fixture,
    request: u64,
    expected: Option<u64>,
    tag: &str,
) -> Result<Operation, BackendError> {
    c.submit(&envelope(
        &session(),
        request,
        expected,
        None,
        Mutation::Replace {
            spec: spec(&f.job, tag),
        },
    ))
}

fn service(c: &WireBackend<UnixTransport>) -> fastenv::backend::ServiceView {
    let snap = c.snapshot(&scope()).expect("snapshot");
    assert_eq!(snap.services.len(), 1, "{snap:?}");
    snap.services[0].clone()
}

// ---- the daemon, re-executed from this binary --------------------------------

/// The daemon. It runs only when a test starts this binary again with
/// FASTENV_WIRE_DAEMON=1, and it never returns.
#[test]
fn wire_replace_daemon_helper() {
    if std::env::var("FASTENV_WIRE_DAEMON").as_deref() != Ok("1") {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("FASTENV_WIRE_DIR").unwrap());
    let job = PathBuf::from(std::env::var_os("FASTENV_WIRE_JOB").unwrap());
    let sock = PathBuf::from(std::env::var_os("FASTENV_WIRE_SOCKET").unwrap());
    let token_path = PathBuf::from(std::env::var_os("FASTENV_WIRE_TOKEN").unwrap());
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    assert_ne!(uid, 0, "the version 1 server never runs as host root");

    let host = fixture::Host::new(&dir.join("host")).expect("the fixture host");
    let boot = host_boot_id().expect("boot id");
    let mut cfg = wire_server::Config::new(
        dir.join("state"),
        &boot,
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.crash_at = match std::env::var("FASTENV_WIRE_CRASH_AT").as_deref() {
        Ok("after-intent") => Some(CrashPoint::AfterIntent),
        Ok("before-result") => Some(CrashPoint::BeforeResult),
        _ => None,
    };
    cfg.crash_op = std::env::var("FASTENV_WIRE_CRASH_OP").ok();
    #[cfg(debug_assertions)]
    {
        cfg.defeat = match std::env::var("FASTENV_WIRE_DEFEAT").as_deref() {
            Ok("no-generation-compare") => wire_server::Defeat::NoGenerationCompare,
            _ => wire_server::Defeat::None,
        };
    }
    let launcher = Arc::new(PlainHold {
        dir: job.clone(),
        defeat: None,
    });
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe()))
        .expect("open the version 1 server");
    eprintln!("daemon: recovery {:?}", server.recovery());

    let pid: u32 = std::env::var("FASTENV_WIRE_CLIENT_PID")
        .expect("FASTENV_WIRE_CLIENT_PID")
        .parse()
        .unwrap();
    let seen = fastenv::recovery::observe_proc(Path::new("/proc"), pid)
        .expect("observe the caller")
        .expect("the caller is gone");
    let peer = Peer {
        uid,
        pid,
        start_time: seen.start_time,
        cgroup: seen.cgroup,
    };
    server
        .authority()
        .enroll(Enrollment::controller(PRINCIPAL, &peer, &boot))
        .expect("enroll the caller");
    let issued = server
        .authority()
        .issue_root(PRINCIPAL, JOB, grant(), None, None)
        .expect("issue the caller's token");

    let listener = fastenv::service::bind(&sock).expect("bind the socket");
    let tmp = token_path.with_extension("tmp");
    std::fs::write(&tmp, issued.token.expose()).unwrap();
    std::fs::rename(&tmp, &token_path).unwrap();
    server.serve(listener).expect("serve");
}

// ---- replace ------------------------------------------------------------------

/// `replace` is served and advertised. It allocates generation 2 with its own
/// immutable spec and touches no incarnation: the generation 1 process keeps
/// running until it is stopped by its exact incarnation, through its pidfd, and
/// the generation 2 incarnation runs the new spec.
#[test]
fn replace_advances_the_generation_and_the_old_incarnation_is_stopped_through_its_pidfd() {
    let f = Fixture::new("adv");
    let d = f.daemon("token", &[]);
    let c = d.client();
    let caps = c.capabilities().unwrap();
    assert!(
        caps.operations.iter().any(|o| o == "replace"),
        "replace is served, so it is advertised: {:?}",
        caps.operations
    );
    assert!(caps.generations);

    let (inc1, pid1) = running(&c, &f, "one", 10);
    assert_eq!(f.wait_ran("one"), 1, "generation 1 never ran");

    let replaced = replace(&c, &f, 20, Some(1), "two").expect("replace");
    assert_eq!(succeeded(&replaced)["generation"], json!(2));
    // The same request ID is answered from the record: one allocation.
    let again = replace(&c, &f, 20, Some(1), "two").expect("the retry is answered");
    assert_eq!(succeeded(&again)["generation"], json!(2));

    // Nothing running was touched: the old incarnation is the one named and runs on.
    let v = service(&c);
    assert_eq!(v.generation, Generation::new(2));
    assert_eq!(v.incarnation.as_ref(), Some(&inc1));
    assert_eq!(v.lifecycle, Lifecycle::Running);
    assert!(alive(pid1), "replace ended the running incarnation");
    assert_eq!(f.ran_lines("two"), 0, "replace launched the new spec");

    // Generation 1 can no longer prepare; generation 2 can, and runs the new spec.
    let stale = c.submit(&envelope(&session(), 30, Some(1), None, Mutation::Prepare));
    assert!(
        matches!(&stale, Err(BackendError::Refused(r))
            if r.field == "expected_generation" && r.reason == "stale-generation"),
        "{stale:?}"
    );
    let (inc2, pid2) = start(&c, 2, 31);
    assert_ne!(inc1, inc2, "an incarnation ID was reused");
    assert_eq!(
        f.wait_ran("two"),
        1,
        "generation 2 did not run its own spec"
    );
    assert_eq!(
        f.ran_lines("one"),
        1,
        "generation 2 ran generation 1's spec"
    );

    // The old incarnation is stopped by its exact ID, through its pidfd. The new one runs on.
    let stopped = c
        .submit(&envelope(
            &session(),
            40,
            None,
            Some(&inc1),
            Mutation::Stop { grace_secs: 2 },
        ))
        .expect("stop the old incarnation");
    assert!(succeeded(&stopped)["exit"].is_object(), "{stopped:?}");
    assert!(
        wait_gone(pid1, Duration::from_secs(10)),
        "the old process lives"
    );
    assert!(
        alive(pid2),
        "stopping the old incarnation ended the new one"
    );
    let v = service(&c);
    assert_eq!(v.incarnation.as_ref(), Some(&inc2));
    assert_eq!(v.lifecycle, Lifecycle::Running);
    assert_eq!(v.generation, Generation::new(2));
    let _ = c.submit(&envelope(
        &session(),
        41,
        None,
        Some(&inc2),
        Mutation::Stop { grace_secs: 1 },
    ));
    drop(c);
    d.kill();

    // The journal holds two generations with different immutable specs, and
    // one incarnation in each.
    let (current, digests) = f.generations();
    assert_eq!(current, Generation::new(2));
    assert_eq!(digests.len(), 2);
    assert!(digests.iter().all(Option::is_some), "{digests:?}");
    assert_ne!(
        digests[0], digests[1],
        "the new generation reused the old spec"
    );
    let mut incs = f.incarnations();
    incs.sort_by_key(|i| i.generation);
    assert_eq!(
        incs.iter()
            .map(|i| (i.id.clone(), i.generation.get()))
            .collect::<Vec<_>>(),
        vec![(inc1, 1), (inc2, 2)]
    );
    assert_eq!(incs[0].lifecycle, Lifecycle::Exited);
}

/// A replace that names a stale generation, or none, is refused by field with
/// `stale-generation`. Nothing changes: no generation, no spec, no operation,
/// and the current generation still runs its own spec.
#[test]
fn a_stale_generation_is_refused_by_name_and_nothing_changes() {
    let f = Fixture::new("stale");
    let d = f.daemon("token", &[]);
    let c = d.client();
    let (inc1, pid1) = running(&c, &f, "one", 10);
    replace(&c, &f, 20, Some(1), "two").expect("replace to generation 2");
    let specs = f.stored_specs();

    for (request, expected) in [(21, Some(1)), (22, None), (23, Some(3))] {
        let r = replace(&c, &f, request, expected, "three");
        assert!(
            matches!(&r, Err(BackendError::Refused(x))
                if x.field == "expected_generation" && x.reason == "stale-generation"),
            "a replace expecting {expected:?} at generation 2: {r:?}"
        );
        let op = c.operation(&session(), &RequestId::parse(&uuid(request)).unwrap());
        assert!(
            !matches!(&op, Ok(o) if o.is_succeeded()),
            "a refused replace left an operation: {op:?}"
        );
    }
    assert_eq!(f.stored_specs(), specs, "a refused replace stored a spec");
    let v = service(&c);
    assert_eq!(v.generation, Generation::new(2), "{v:?}");
    assert_eq!(v.incarnation.as_ref(), Some(&inc1));
    assert!(alive(pid1));

    // Generation 2 is still the spec the successful replace stored.
    let _ = c.submit(&envelope(
        &session(),
        30,
        None,
        Some(&inc1),
        Mutation::Stop { grace_secs: 1 },
    ));
    let (inc2, _) = start(&c, 2, 31);
    assert_eq!(f.wait_ran("two"), 1);
    assert_eq!(f.ran_lines("three"), 0, "the refused spec ran");
    let _ = c.submit(&envelope(
        &session(),
        40,
        None,
        Some(&inc2),
        Mutation::Stop { grace_secs: 1 },
    ));
    drop(c);
    d.kill();
    let (current, digests) = f.generations();
    assert_eq!(current, Generation::new(2));
    assert_eq!(digests.len(), 2);
}

/// The daemon dies once replace's generation is durable and before its result
/// is. The next daemon leaves the journal consistent: the operation is
/// `unknown` and never driven again, generation 2 is allocated with its spec
/// readable, the generation 1 process is adopted and still running, and the
/// new generation prepares and activates.
#[test]
fn a_daemon_that_dies_between_allocate_and_activate_leaves_a_consistent_journal() {
    let f = Fixture::new("alloc");
    let d = f.daemon(
        "token",
        &[
            ("FASTENV_WIRE_CRASH_AT", "before-result"),
            ("FASTENV_WIRE_CRASH_OP", "replace"),
        ],
    );
    let c = d.client();
    let (inc1, pid1) = running(&c, &f, "one", 10);
    assert_eq!(f.wait_ran("one"), 1);
    let lost = replace(&c, &f, 20, Some(1), "two").expect("the reply is lost, not refused");
    assert!(lost.is_unknown(), "{lost:?}");
    drop(c);
    assert_eq!(d.wait_for_crash(), wire_server::CRASH_EXIT);
    assert!(alive(pid1), "the daemon's death ended the running service");

    // On disk, with no daemon: generation 2 is durable and names a spec.
    let (current, digests) = f.generations();
    assert_eq!(current, Generation::new(2));
    assert!(digests.iter().all(Option::is_some), "{digests:?}");

    let d = f.daemon("token2", &[]);
    assert!(alive(pid1), "restart signalled a running process");
    let c = d.client();
    let op = c
        .operation(&session(), &RequestId::parse(&uuid(20)).unwrap())
        .expect("operation");
    assert!(op.is_unknown(), "{op:?}");
    // The retry is answered from the record and allocates nothing.
    let retried = replace(&c, &f, 20, Some(1), "two").expect("answered");
    assert!(retried.is_unknown(), "{retried:?}");
    let v = service(&c);
    assert_eq!(v.generation, Generation::new(2), "{v:?}");
    assert_eq!(v.incarnation.as_ref(), Some(&inc1));
    assert_eq!(v.lifecycle, Lifecycle::Running);
    // The compare runs against the durable generation.
    let stale = replace(&c, &f, 21, Some(1), "three");
    assert!(
        matches!(&stale, Err(BackendError::Refused(r)) if r.reason == "stale-generation"),
        "{stale:?}"
    );

    // Generation 2's spec survived the death: it prepares, activates and runs.
    let (inc2, pid2) = start(&c, 2, 30);
    assert_eq!(f.wait_ran("two"), 1, "generation 2's spec did not run");
    let stopped = c
        .submit(&envelope(
            &session(),
            40,
            None,
            Some(&inc1),
            Mutation::Stop { grace_secs: 2 },
        ))
        .expect("stop the adopted old incarnation");
    assert!(stopped.is_succeeded(), "{stopped:?}");
    assert!(wait_gone(pid1, Duration::from_secs(10)));
    assert!(alive(pid2));
    let _ = c.submit(&envelope(
        &session(),
        41,
        None,
        Some(&inc2),
        Mutation::Stop { grace_secs: 1 },
    ));
    drop(c);
    d.kill();
    assert_eq!(f.incarnations().len(), 2);
    assert_eq!(f.ran_lines("three"), 0);
}

/// The daemon dies once replace's intent is durable and before anything is
/// allocated. The next daemon makes the operation `unknown`, the generation is
/// unchanged, and a replace under a new request ID allocates generation 2.
#[test]
fn a_daemon_that_dies_before_replace_allocates_leaves_the_generation_unchanged() {
    let f = Fixture::new("intent");
    let d = f.daemon(
        "token",
        &[
            ("FASTENV_WIRE_CRASH_AT", "after-intent"),
            ("FASTENV_WIRE_CRASH_OP", "replace"),
        ],
    );
    let c = d.client();
    let (inc1, pid1) = running(&c, &f, "one", 10);
    let lost = replace(&c, &f, 20, Some(1), "two").expect("the reply is lost, not refused");
    assert!(lost.is_unknown(), "{lost:?}");
    drop(c);
    assert_eq!(d.wait_for_crash(), wire_server::CRASH_EXIT);
    let (current, _) = f.generations();
    assert_eq!(
        current,
        Generation::new(1),
        "a generation with no allocation"
    );

    let d = f.daemon("token2", &[]);
    let c = d.client();
    assert!(replace(&c, &f, 20, Some(1), "two").unwrap().is_unknown());
    assert_eq!(service(&c).generation, Generation::new(1));
    let fresh = replace(&c, &f, 21, Some(1), "two").expect("a new request may act");
    assert_eq!(succeeded(&fresh)["generation"], json!(2));
    let _ = c.submit(&envelope(
        &session(),
        30,
        None,
        Some(&inc1),
        Mutation::Stop { grace_secs: 1 },
    ));
    assert!(wait_gone(pid1, Duration::from_secs(10)));
    drop(c);
    d.kill();
}

// ---- the defeat run -------------------------------------------------------------

/// Run replace to generation 2, then a replace that still expects generation 1.
/// Returns whether the stale replace was refused with nothing changed.
fn stale_replace_is_refused(tag: &str, defeat: Option<&str>) -> bool {
    let f = Fixture::new(tag);
    let extra: Vec<(&str, &str)> = defeat
        .map(|d| vec![("FASTENV_WIRE_DEFEAT", d)])
        .unwrap_or_default();
    let d = f.daemon("token", &extra);
    let c = d.client();
    c.submit(&envelope(
        &session(),
        10,
        None,
        None,
        Mutation::Create {
            spec: spec(&f.job, "one"),
        },
    ))
    .expect("create");
    replace(&c, &f, 11, Some(1), "two").expect("replace to generation 2");
    let stale = replace(&c, &f, 12, Some(1), "three");
    let generation = service(&c).generation;
    drop(c);
    d.kill();
    eprintln!("defeat {defeat:?}: stale replace {stale:?}, generation {generation:?}");
    matches!(&stale, Err(BackendError::Refused(r))
        if r.field == "expected_generation" && r.reason == "stale-generation")
        && generation == Generation::new(2)
}

#[test]
#[cfg(debug_assertions)]
fn defeat_run_without_the_generation_compare_a_stale_replace_overwrites_the_spec() {
    assert!(
        stale_replace_is_refused("cas-on", None),
        "with the compare on, a stale replace is refused and generation 2 stays"
    );
    assert!(
        !stale_replace_is_refused("cas-off", Some("no-generation-compare")),
        "with the compare off, the stale replace must allocate a generation, \
         or the compare is not what refuses it"
    );
}
