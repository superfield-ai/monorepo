// runtime_watchdog.rs — the independent domain watchdog, driven against real
// processes (feature `fastenv-runtime-watchdog`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "The independent domain watchdog, as
//     implemented"
//   - docs/technical/runtime-architecture/03-architecture.md ("Service lifetime")
//   - docs/technical/runtime-architecture/04-fastenv-service.md
//   - docs/technical/runtime-architecture/11-testing.md ("Fault matrix")
//
// What is real here: three separate operating-system processes — this test, the
// version 1 lifecycle daemon and the domain watchdog — plus a real unix socket
// with SO_PASSCRED, signed job tokens bound to the kernel's view of the sender,
// an fsynced journal, an on-disk admission ledger, fsynced watchdog enrollment
// and acknowledgment records, a real barrier pipe the daemon alone holds the
// write end of, and a real `/bin/sh` that execs `sleep`. The daemon and the
// watchdog are ended with SIGKILL, independently and together, and the next
// daemon reconciles from the journal, the host and the watchdog's records.
// Start times, pidfds, signals and kills are the kernel's.
//
// What is a fixture: cgroup v2 delegation, the same one `wire_lifecycle.rs`
// uses. An ordinary uid on a host with a read-only `/sys/fs/cgroup` cannot make
// a cgroup, so `wire_server::fixture` lays the cgroup tree out as ordinary files
// and reports its membership in place of `/proc/<pid>/cgroup`; both the daemon
// and the watchdog read that same tree. This run therefore proves the
// supervision, the durability and the refusals; it proves no containment and no
// profile, and it is advisory developer-host evidence, never grant-tier proof.
//
// Defeat run, at the end of this file:
//   - `defeat_run_without_independent_deadline_enrollment_the_job_survives_its_deadline`
//     removes independent enrollment: the deadline is held by a thread of the
//     request-serving daemon instead. The daemon is killed, and the timed job
//     outlives its deadline, which the test detects. The same sequence with the
//     enrollment in place ends the job at its deadline.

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
use fastenv::journal::{IncarnationView, Journal, Options, SystemClock};
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::socket_grant::{Enrollment, Grant, Peer};
use fastenv::watchdog::{self, Supervision, WatchdogObservation};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

const PRINCIPAL: &str = "caller";
const JOB: &str = "job-runtime-watchdog";
const DEPLOYMENT: &str = "shop";
/// The timed job's service, and a second one so a test can ask for another
/// timed job while the first one is live.
const SERVICE: &str = "render";
const SERVICE_B: &str = "batch";

/// The wall clock every timed job in this suite asks for. Short enough that a
/// test waits for it, long enough that `prepare` and `activate` finish first.
const DEADLINE_SECS: u64 = 3;
/// How old the watchdog's heartbeat may be and still be live, for the daemon
/// and for this test. The watchdog's own pass interval is 50 ms.
const STALE_MS: u64 = 1_500;
/// How long `prepare` waits for an acknowledgment.
const ACK_WAIT_MS: u64 = 3_000;
/// What the watchdog gives a job between SIGTERM and SIGKILL.
const GRACE_MS: u64 = 100;
/// The longest any test waits for a deadline to be enforced: the deadline, the
/// grace, a watchdog pass and generous slack for a loaded machine.
const ENFORCE_BOUND: Duration = Duration::from_secs(20);

fn digest() -> String {
    format!("sha256:{}", "d".repeat(64))
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn scope_of(service: &str) -> Scope {
    Scope {
        deployment_id: DeploymentId::parse(DEPLOYMENT).unwrap(),
        service_id: ServiceId::parse(service).unwrap(),
    }
}

/// The grant the operator issues to the one enrolled caller. Every operation,
/// scope, image, tier, profile and per-request ceiling is named, including the
/// `wall_clock_secs` ceiling a timed job needs.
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
        services: set(&[SERVICE, SERVICE_B]),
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

/// One workload: a shell that records that it ran, then execs a long sleep, so
/// the held pid is the pid that runs the entrypoint. `wall_clock_secs` of zero
/// is a service; anything above it is a timed job.
fn spec(job_dir: &Path, mode: &str, wall_clock_secs: u64) -> ServiceSpec {
    ServiceSpec {
        image: ImageRef {
            repository: "acme/render".into(),
            digest: digest(),
        },
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            format!(
                "echo ran >> {}/ran; exec sleep 600",
                job_dir.join(mode).display()
            ),
        ],
        env: BTreeMap::new(),
        network: NetworkSpec::default(),
        limits: Limits {
            memory_bytes: Some(256 << 20),
            cpus: Some(1.0),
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

fn envelope(
    session: &SessionId,
    request: u64,
    service: &str,
    generation: Option<u64>,
    incarnation: Option<&IncarnationId>,
    body: Mutation,
) -> Envelope {
    Envelope {
        protocol: 1,
        session: session.clone(),
        request: RequestId::parse(&uuid(request)).unwrap(),
        scope: scope_of(service),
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
            .prefix(&format!("fe-wd-{tag}-"))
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

    fn host_dir(&self) -> PathBuf {
        self.dir.join("host")
    }

    fn state_dir(&self) -> PathBuf {
        self.dir.join("state")
    }

    /// Start the domain watchdog as its own process and wait until it has taken
    /// the domain, or until it has reported that it could not.
    fn watchdog(&self, pause_ack: bool) -> Dog {
        let epoch_path = self.dir.join(format!("wd-epoch-{}", fresh_tag()));
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "runtime_watchdog_watchdog_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FASTENV_WD_WATCHDOG", "1")
        .env("FASTENV_WD_DIR", &self.dir)
        .env("FASTENV_WD_REPORT", &epoch_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log_to(&epoch_path));
        if pause_ack {
            cmd.env("FASTENV_WD_PAUSE_ACK", "1");
        }
        let child = cmd.spawn().expect("spawn the watchdog");
        let deadline = Instant::now() + Duration::from_secs(30);
        let report = loop {
            if let Ok(t) = std::fs::read_to_string(&epoch_path) {
                if !t.trim().is_empty() {
                    break t.trim().to_owned();
                }
            }
            assert!(
                Instant::now() < deadline,
                "the watchdog never reported: {}",
                log_of(&epoch_path)
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        Dog { child, report }
    }

    /// Start a daemon over this fixture's state and wait until it has bound the
    /// socket and issued the caller's token.
    fn daemon(&self, extra: &[(&str, &str)]) -> Daemon {
        let token_path = self.dir.join(format!("token-{}", fresh_tag()));
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "runtime_watchdog_daemon_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FASTENV_WD_DAEMON", "1")
        .env("FASTENV_WD_DIR", &self.dir)
        .env("FASTENV_WD_JOB", &self.job)
        .env("FASTENV_WD_SOCKET", &self.sock)
        .env("FASTENV_WD_TOKEN", &token_path)
        .env("FASTENV_WD_CLIENT_PID", std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log_to(&token_path));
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
                "the daemon never issued a token: {}",
                log_of(&token_path)
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        Daemon {
            child,
            token,
            sock: self.sock.clone(),
        }
    }

    /// A reader of the watchdog's own records, with the same liveness bound the
    /// daemon uses. It takes no lock, so it works with either process gone.
    fn deadlines(&self) -> watchdog::Enroller {
        watchdog::Enroller::open(
            &self.state_dir().join(watchdog::DIR),
            &host_boot_id().unwrap(),
            Arc::new(SystemClock),
            Duration::from_millis(STALE_MS),
        )
        .expect("open the watchdog records")
    }

    /// What the last daemon's restart recovery decided.
    fn recovery(&self) -> Value {
        let text = std::fs::read_to_string(self.dir.join("recovery.json"))
            .expect("the daemon wrote no recovery report");
        serde_json::from_str(&text).expect("a JSON recovery report")
    }

    /// Every incarnation the journal holds. Only call it with no daemon
    /// running: the journal refuses a second holder of its lock.
    fn incarnations(&self) -> Vec<IncarnationView> {
        let (j, _) = Journal::open(
            &self.state_dir().join("journal"),
            Options::new(&host_boot_id().unwrap(), "/fastenv-fixture"),
        )
        .expect("open the journal for reading");
        j.all_incarnations()
    }

    /// The `inc-*` directories the fixture cgroup tree holds right now.
    fn reserved_cgroups(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(self.host_dir().join("cgroup"))
            .map(|it| {
                it.filter_map(Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with("inc-"))
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }

    fn ran_lines(&self, mode: &str) -> usize {
        std::fs::read_to_string(self.job.join(mode).join("ran"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
}

/// A name no other process of this test has used, so each daemon and watchdog
/// generation gets its own report file and no caller picks up a stale one.
fn fresh_tag() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!("{}", N.fetch_add(1, Ordering::SeqCst))
}

/// A helper's own log, beside its report file. The helpers write to a file
/// rather than inheriting this process's stderr: an orphan that outlived a
/// failing test would otherwise hold the harness's output pipe open and the
/// run would never end.
fn log_to(report: &Path) -> Stdio {
    let path = report.with_extension("log");
    Stdio::from(std::fs::File::create(path).expect("a helper log"))
}

/// What one helper said, for a failure message.
fn log_of(report: &Path) -> String {
    std::fs::read_to_string(report.with_extension("log")).unwrap_or_default()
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

    /// End the daemon the way a machine does: SIGKILL, no shutdown.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A test that fails part way through still leaves no daemon behind.
impl Drop for Daemon {
    fn drop(&mut self) {
        self.kill();
    }
}

struct Dog {
    child: Child,
    /// `epoch <n>` when it took the domain, `error <why>` when it did not.
    report: String,
}

impl Dog {
    fn epoch(&self) -> u64 {
        self.report
            .strip_prefix("epoch ")
            .unwrap_or_else(|| panic!("the watchdog did not take the domain: {}", self.report))
            .parse()
            .unwrap()
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Wait for a watchdog that was never going to take the domain.
    fn wait(&mut self) -> i32 {
        self.child
            .wait()
            .expect("wait for the watchdog")
            .code()
            .unwrap_or(-1)
    }
}

/// As for the daemon: no watchdog outlives the test that started it.
impl Drop for Dog {
    fn drop(&mut self) {
        self.kill();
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

/// Wait for the entrypoint to have recorded `want` runs. The shell runs after
/// the barrier is released, so the record appears a moment after `activate`.
fn wait_ran(f: &Fixture, mode: &str, want: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while f.ran_lines(mode) < want && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(f.ran_lines(mode), want, "the entrypoint of {mode} ran");
}

/// Wait for the `inc-*` directories of the fixture cgroup tree to be gone.
fn wait_no_cgroups(f: &Fixture) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f.reserved_cgroups().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        f.reserved_cgroups().is_empty(),
        "an incarnation's cgroup was left behind: {:?}",
        f.reserved_cgroups()
    );
}

/// Wait for the watchdog to have written a terminal record for this deadline.
/// The process dies before the record: the watchdog waits for the cgroup to
/// empty, then makes the verdict durable.
fn wait_verdict(f: &Fixture, inc: &IncarnationId, limit: Duration) -> watchdog::Verdict {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(o) = f.deadlines().outcome(inc).expect("read the outcome") {
            return o.verdict;
        }
        assert!(
            Instant::now() < deadline,
            "the watchdog never retired the deadline of {inc}; it reads {:?}",
            f.deadlines().observation(inc)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether the enrollment of `inc` is gone within `limit`. The watchdog
/// retires a deadline in order: it writes the outcome first, so a crash never
/// loses the verdict, and removes the enrollment after. A reader that has seen
/// the verdict can still see the enrollment for that moment, and under load
/// it did (`tests-flaky-under-load-round-two`), so the removal is waited for.
fn enrollment_retired(f: &Fixture, inc: &IncarnationId, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if f.deadlines().enrollment(inc).unwrap().is_none() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// End a process this test started and the runtime deliberately did not.
fn reap(pid: u32) {
    if alive(pid) {
        // SAFETY: kill with a pid this test owns and a valid signal number.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }
}

fn succeeded(op: &Operation) -> &Value {
    match &op.state {
        OperationState::Succeeded { result } => result,
        other => panic!("expected success, got {other:?}"),
    }
}

/// Request IDs are fresh per test process, so no two tests collide inside one
/// session and a replay is always deliberate.
fn next_request() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(1);
    N.fetch_add(8, Ordering::SeqCst)
}

/// Create a service and prepare one incarnation of it. Returns the session and
/// the prepared incarnation, or the refusal `prepare` answered with.
fn create_and_prepare(
    d: &Daemon,
    f: &Fixture,
    service: &str,
    mode: &str,
    wall_clock_secs: u64,
) -> (SessionId, Result<IncarnationId, BackendError>) {
    let c = d.client();
    let session = SessionId::parse(&uuid(1)).unwrap();
    let first = next_request();
    std::fs::create_dir_all(f.job.join(mode)).unwrap();
    let created = c
        .submit(&envelope(
            &session,
            first,
            service,
            None,
            None,
            Mutation::Create {
                spec: spec(&f.job, mode, wall_clock_secs),
            },
        ))
        .expect("create");
    let generation = succeeded(&created)["generation"].as_u64().unwrap();
    let prepared = c.submit(&envelope(
        &session,
        first + 1,
        service,
        Some(generation),
        None,
        Mutation::Prepare,
    ));
    let inc = prepared
        .map(|op| IncarnationId::parse(succeeded(&op)["incarnation"].as_str().unwrap()).unwrap());
    (session, inc)
}

/// Prepare another incarnation of a service that already exists.
fn prepare_again(
    d: &Daemon,
    session: &SessionId,
    service: &str,
    generation: u64,
) -> Result<IncarnationId, BackendError> {
    d.client()
        .submit(&envelope(
            session,
            next_request(),
            service,
            Some(generation),
            None,
            Mutation::Prepare,
        ))
        .map(|op| IncarnationId::parse(succeeded(&op)["incarnation"].as_str().unwrap()).unwrap())
}

fn activate(
    d: &Daemon,
    session: &SessionId,
    service: &str,
    generation: u64,
    inc: &IncarnationId,
) -> Result<u32, BackendError> {
    d.client()
        .submit(&envelope(
            session,
            next_request(),
            service,
            Some(generation),
            Some(inc),
            Mutation::Activate,
        ))
        .map(|op| succeeded(&op)["pid"].as_u64().unwrap() as u32)
}

/// Create, prepare and activate one timed job, and return its session, its
/// incarnation and the host pid of its entrypoint.
fn run_timed_job(d: &Daemon, f: &Fixture, mode: &str) -> (SessionId, IncarnationId, u32) {
    let (session, inc) = create_and_prepare(d, f, SERVICE, mode, DEADLINE_SECS);
    let inc = inc.expect("prepare a timed job");
    let pid = activate(d, &session, SERVICE, 1, &inc).expect("activate a timed job");
    (session, inc, pid)
}

/// The refusal a submit answered with. Anything else fails the test by name.
fn refusal(e: BackendError) -> fastenv::backend::Refusal {
    match e {
        BackendError::Refused(r) => r,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

// ---- the two helper processes, re-executed from this binary ------------------

/// The version 1 lifecycle daemon. Not a test: it runs only when the harness
/// above starts this binary again with FASTENV_WD_DAEMON=1, and never returns.
#[test]
fn runtime_watchdog_daemon_helper() {
    if std::env::var("FASTENV_WD_DAEMON").as_deref() != Ok("1") {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("FASTENV_WD_DIR").unwrap());
    let job = PathBuf::from(std::env::var_os("FASTENV_WD_JOB").unwrap());
    let sock = PathBuf::from(std::env::var_os("FASTENV_WD_SOCKET").unwrap());
    let token_path = PathBuf::from(std::env::var_os("FASTENV_WD_TOKEN").unwrap());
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
    cfg.watchdog_stale_after_ms = STALE_MS;
    cfg.deadline_ack_wait_ms = ACK_WAIT_MS;
    cfg.deadline_grace_ms = GRACE_MS;
    #[cfg(debug_assertions)]
    {
        cfg.defeat = match std::env::var("FASTENV_WD_DEFEAT").as_deref() {
            Ok("no-independent-deadline") => wire_server::Defeat::NoIndependentDeadline,
            _ => wire_server::Defeat::None,
        };
    }
    let launcher = Arc::new(PlainHold {
        dir: job.clone(),
        defeat: None,
    });
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe()))
        .expect("open the version 1 server");
    let r = server.recovery();
    eprintln!("daemon: recovery {r:?}");
    let ids = |v: &[IncarnationId]| -> Vec<String> { v.iter().map(|i| i.to_string()).collect() };
    let report = json!({
        "adopted": ids(&r.adopted),
        "exited_unobserved": ids(&r.exited_unobserved),
        "failed": ids(&r.failed),
        "killed_unactivated": ids(&r.killed_unactivated),
        "uncertain": r.uncertain.iter().map(|(i, w)| json!([i.to_string(), w])).collect::<Vec<_>>(),
        "killed_cgroups": r.killed_cgroups,
        "released_reservations": r.released_reservations,
        "deadlines_supervised": ids(&r.deadlines_supervised),
        "deadlines_terminated_unsupervised": ids(&r.deadlines_terminated_unsupervised),
        "deadlines_released": ids(&r.deadlines_released),
        "deadlines_unknown": r.deadlines_unknown,
    });
    let tmp = dir.join("recovery.json.tmp");
    std::fs::write(&tmp, report.to_string()).unwrap();
    std::fs::rename(&tmp, dir.join("recovery.json")).unwrap();

    // The operator enrolls one pinned host controller and issues it one
    // job-scoped token. Authority never comes from a request field.
    let pid: u32 = std::env::var("FASTENV_WD_CLIENT_PID")
        .expect("FASTENV_WD_CLIENT_PID")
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

/// The domain watchdog. Not a test either: it takes the domain, reports the
/// epoch it took, and supervises until it is killed.
#[test]
fn runtime_watchdog_watchdog_helper() {
    if std::env::var("FASTENV_WD_WATCHDOG").as_deref() != Ok("1") {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("FASTENV_WD_DIR").unwrap());
    let report_path = PathBuf::from(std::env::var_os("FASTENV_WD_REPORT").unwrap());
    // SAFETY: getuid cannot fail.
    assert_ne!(
        unsafe { libc::getuid() },
        0,
        "the watchdog is rootless, like every fastenv process"
    );
    let host = fixture::Host::new(&dir.join("host")).expect("the fixture host");
    let boot = host_boot_id().expect("boot id");
    let settings = watchdog::Settings {
        pause_acknowledgment: std::env::var("FASTENV_WD_PAUSE_ACK").as_deref() == Ok("1"),
        ..watchdog::Settings::default()
    };
    let report = |line: String| {
        let tmp = report_path.with_extension("tmp");
        std::fs::write(&tmp, &line).unwrap();
        std::fs::rename(&tmp, &report_path).unwrap();
    };
    let dog = match watchdog::Supervisor::open(
        &dir.join("state").join(watchdog::DIR),
        &boot,
        Box::new(host.probe()),
        Arc::new(SystemClock),
        settings,
    ) {
        Ok(d) => d,
        Err(e) => {
            report(format!("error {e}"));
            eprintln!("watchdog: {e}");
            std::process::exit(3);
        }
    };
    report(format!("epoch {}", dog.epoch()));
    dog.run();
}

// ---- the deadline survives the request-serving daemon -----------------------

/// The promise this feature exists for: the daemon that served the request dies,
/// and the timed job's deadline is still enforced, by a process that was never
/// part of the request path.
#[test]
fn a_timed_job_outlives_its_daemon_and_the_watchdog_still_ends_it_at_its_deadline() {
    let f = Fixture::new("survives");
    let mut dog = f.watchdog(false);
    let epoch = dog.epoch();
    let mut d = f.daemon(&[]);
    let (_session, inc, pid) = run_timed_job(&d, &f, "survives");
    wait_ran(&f, "survives", 1);

    // The deadline is durable and acknowledged by the watchdog that is live.
    let deadlines = f.deadlines();
    assert_eq!(
        deadlines.observation(&inc),
        WatchdogObservation::Acknowledged { epoch },
        "a timed job activates only against a live acknowledgment"
    );
    let enrolled = deadlines.enrollment(&inc).unwrap().expect("an enrollment");
    assert_eq!(
        enrolled.process.pid, pid,
        "the deadline pins the exact process"
    );
    assert_eq!(enrolled.cgroup, format!("inc-{inc}"));
    assert!(enrolled.deadline_unix_ms > enrolled.enrolled_unix_ms);

    // The request-serving daemon dies. A running service is not ended by that,
    // and the deadline is held by a process that is still here.
    d.kill();
    assert!(alive(pid), "daemon death does not end a running service");
    assert!(
        wait_gone(pid, ENFORCE_BOUND),
        "the watchdog did not end the timed job at its deadline"
    );
    match wait_verdict(&f, &inc, ENFORCE_BOUND) {
        watchdog::Verdict::Enforced {
            pinned,
            killed_at_unix_ms,
        } => {
            assert!(pinned, "the exact enrolled process was the one ended");
            assert!(killed_at_unix_ms >= enrolled.deadline_unix_ms);
        }
        other => panic!("the deadline was not enforced: {other:?}"),
    }
    assert!(
        enrollment_retired(&f, &inc, ENFORCE_BOUND),
        "an enforced deadline is retired"
    );
    assert!(matches!(
        deadlines.observation(&inc),
        WatchdogObservation::Enforced { pinned: true, .. }
    ));
    dog.kill();

    // The next daemon reconciles: the process is gone, its cgroup is swept and
    // nothing of the deadline is left to supervise.
    let mut d = f.daemon(&[]);
    let r = f.recovery();
    assert_eq!(
        r["exited_unobserved"],
        json!([inc.to_string()]),
        "an exit missed while the daemon was down is unobserved, not an invented code: {r}"
    );
    assert_eq!(r["deadlines_released"], json!([]), "{r}");
    assert_eq!(r["deadlines_terminated_unsupervised"], json!([]), "{r}");
    d.kill();
    wait_no_cgroups(&f);
    assert_eq!(
        f.incarnations()
            .iter()
            .filter(|v| v.id == inc)
            .map(|v| v.lifecycle)
            .collect::<Vec<_>>(),
        vec![Lifecycle::Exited]
    );
}

// ---- a timed job activates only after acknowledgment ------------------------

/// A watchdog that holds the domain and acknowledges nothing: the timed job is
/// never activated, it never runs image code, and `prepare` says which
/// capability is missing. With an acknowledging watchdog the same job runs.
#[test]
fn a_timed_job_is_not_activated_until_its_deadline_is_acknowledged() {
    let f = Fixture::new("ack");
    let mut silent = f.watchdog(true);
    assert_eq!(silent.epoch(), 1);
    let mut d = f.daemon(&[]);
    let (session, refused) = create_and_prepare(&d, &f, SERVICE, "ack-first", DEADLINE_SECS);
    let e = refusal(refused.expect_err("prepare must not pass an unacknowledged deadline"));
    assert_eq!(e.field, "limits.wall_clock_secs", "{e}");
    assert!(
        e.reason.starts_with("deadline-not-acknowledged"),
        "the refusal names what was missing: {e}"
    );
    assert_eq!(e.missing_capability.as_deref(), Some("deadline"), "{e}");
    assert_eq!(
        f.ran_lines("ack-first"),
        0,
        "the job stayed behind its barrier and ran no image code"
    );
    wait_no_cgroups(&f);

    // The silent watchdog goes, an acknowledging one takes the domain, and the
    // same service's next incarnation activates.
    silent.kill();
    let mut dog = f.watchdog(false);
    assert_eq!(dog.epoch(), 2, "each generation takes the next epoch");
    let inc = prepare_again(&d, &session, SERVICE, 1).expect("prepare under a live watchdog");
    assert_eq!(
        f.deadlines().observation(&inc),
        WatchdogObservation::Acknowledged { epoch: 2 }
    );
    let pid = activate(&d, &session, SERVICE, 1, &inc).expect("activate");
    wait_ran(&f, "ack-first", 1);
    assert!(alive(pid));
    d.kill();
    dog.kill();
    reap(pid);
}

// ---- losing the watchdog closes timed-job admission -------------------------

/// With no watchdog at all, a timed job is refused before anything is allocated
/// or charged, and an ordinary service still runs: closing timed-job admission
/// is not closing the service.
#[test]
fn a_timed_job_is_refused_while_no_watchdog_holds_the_domain_and_a_service_still_runs() {
    let f = Fixture::new("closed");
    let mut d = f.daemon(&[]);
    let (_s, refused) = create_and_prepare(&d, &f, SERVICE, "closed-timed", DEADLINE_SECS);
    let e = refusal(refused.expect_err("a timed job needs a watchdog"));
    assert_eq!(e.field, "limits.wall_clock_secs", "{e}");
    assert!(e.reason.starts_with("watchdog-unavailable"), "{e}");
    assert_eq!(e.missing_capability.as_deref(), Some("deadline"), "{e}");
    assert_eq!(f.ran_lines("closed-timed"), 0);

    // An ordinary service has no deadline to supervise, so nothing closes.
    let (session, inc) = create_and_prepare(&d, &f, SERVICE_B, "closed-service", 0);
    let inc = inc.expect("prepare a service");
    let pid = activate(&d, &session, SERVICE_B, 1, &inc).expect("activate a service");
    wait_ran(&f, "closed-service", 1);
    assert_eq!(
        f.deadlines().observation(&inc),
        WatchdogObservation::NotEnrolled,
        "a service with no wall clock enrolls no deadline"
    );
    assert_eq!(f.deadlines().supervision(), Supervision::Absent);
    d.kill();
    reap(pid);

    // The refused timed job allocated no incarnation at all.
    let live: Vec<String> = f
        .incarnations()
        .iter()
        .filter(|v| v.scope == scope_of(SERVICE))
        .map(|v| v.id.to_string())
        .collect();
    assert!(
        live.is_empty(),
        "a refusal before admission charges and allocates nothing: {live:?}"
    );
}

/// The watchdog dies under a running timed job. Admission for another timed job
/// closes at once, the running job is not killed by the loss alone, and the next
/// daemon terminates it rather than leave it running on a bound nobody holds.
#[test]
fn losing_the_watchdog_closes_admission_and_the_restart_terminates_the_timed_job() {
    let f = Fixture::new("lost-dog");
    let mut dog = f.watchdog(false);
    let mut d = f.daemon(&[]);
    // A long deadline, so nothing is enforced while this test runs.
    let (_session, inc) = create_and_prepare(&d, &f, SERVICE, "lost-dog", 24 * 60 * 60);
    let inc = inc.expect("prepare a timed job");
    let pid = activate(&d, &_session, SERVICE, 1, &inc).expect("activate");

    dog.kill();
    // Past the liveness bound the daemon sees no watchdog.
    std::thread::sleep(Duration::from_millis(STALE_MS + 500));
    let (_s2, refused) = create_and_prepare(&d, &f, SERVICE_B, "lost-dog-2", DEADLINE_SECS);
    let e = refusal(refused.expect_err("timed-job admission is closed"));
    assert!(e.reason.starts_with("watchdog-unavailable"), "{e}");
    assert_eq!(e.missing_capability.as_deref(), Some("deadline"), "{e}");
    assert!(
        alive(pid),
        "losing the watchdog does not by itself end a running job"
    );
    match f.deadlines().observation(&inc) {
        WatchdogObservation::Unavailable { reason } => {
            assert!(reason.contains("watchdog"), "{reason}")
        }
        other => panic!("an unsupervised deadline must read unavailable: {other:?}"),
    }

    // The daemon dies too, and the next one reconciles with still no watchdog:
    // job policy terminates the timed job.
    d.kill();
    let mut d = f.daemon(&[]);
    let r = f.recovery();
    assert_eq!(
        r["deadlines_terminated_unsupervised"],
        json!([inc.to_string()]),
        "{r}"
    );
    assert_eq!(r["deadlines_unknown"], json!([]), "{r}");
    assert!(
        wait_gone(pid, Duration::from_secs(10)),
        "the terminated job is gone"
    );
    d.kill();
    assert!(
        f.deadlines().outcome(&inc).unwrap().is_none(),
        "the watchdog never ran, so it claims no enforcement"
    );
    assert_eq!(
        f.incarnations()
            .iter()
            .filter(|v| v.id == inc)
            .map(|v| v.lifecycle)
            .collect::<Vec<_>>(),
        vec![Lifecycle::Exited]
    );
    wait_no_cgroups(&f);
    reap(pid);
}

/// Both supervisors are lost at once. The job outlives its deadline, which is an
/// availability failure, and every reading of that deadline says so: never that
/// it was met.
#[test]
fn losing_every_supervisor_reports_an_unavailable_deadline_and_never_a_met_one() {
    let f = Fixture::new("all-lost");
    let mut dog = f.watchdog(false);
    let mut d = f.daemon(&[]);
    let (_session, inc, pid) = run_timed_job(&d, &f, "all-lost");
    let enrolled = f.deadlines().enrollment(&inc).unwrap().expect("enrolled");

    // Nothing is left to supervise the deadline.
    d.kill();
    dog.kill();
    std::thread::sleep(Duration::from_millis(
        DEADLINE_SECS * 1000 + STALE_MS + 1_000,
    ));
    assert!(
        alive(pid),
        "with no supervision nothing ends the job; that is the availability failure"
    );
    let deadlines = f.deadlines();
    assert!(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            > enrolled.deadline_unix_ms,
        "the deadline has passed"
    );
    match deadlines.observation(&inc) {
        WatchdogObservation::Unavailable { reason } => {
            assert!(reason.contains("watchdog"), "{reason}")
        }
        other => panic!("an unsupervised passed deadline must read unavailable: {other:?}"),
    }
    assert!(
        deadlines.outcome(&inc).unwrap().is_none(),
        "nothing recorded an enforcement that never happened"
    );

    // Recovery reports the same thing by terminating the job, not by calling
    // the deadline met.
    let mut d = f.daemon(&[]);
    let r = f.recovery();
    assert_eq!(
        r["deadlines_terminated_unsupervised"],
        json!([inc.to_string()]),
        "{r}"
    );
    assert!(wait_gone(pid, Duration::from_secs(10)));
    d.kill();
    reap(pid);
}

/// Recovery after the job is already over, which is what a host reboot leaves
/// behind: the process inventory says gone, the deadline is released rather
/// than supervised or enforced, and the reservation and cgroup are cleaned up.
#[test]
fn a_recovered_daemon_releases_the_deadline_of_a_job_that_is_already_over() {
    let f = Fixture::new("recovered");
    let mut dog = f.watchdog(false);
    let mut d = f.daemon(&[]);
    // A long deadline, so nothing the watchdog does explains the outcome.
    let (_session, inc) = create_and_prepare(&d, &f, SERVICE, "recovered", 24 * 60 * 60);
    let inc = inc.expect("prepare a timed job");
    let pid = activate(&d, &_session, SERVICE, 1, &inc).expect("activate");
    wait_ran(&f, "recovered", 1);
    assert!(f.deadlines().enrollment(&inc).unwrap().is_some());

    // Both supervisors go, and so does the job: that is what the host takes
    // with it across a reboot.
    d.kill();
    dog.kill();
    reap(pid);
    assert!(wait_gone(pid, Duration::from_secs(10)));

    let mut d = f.daemon(&[]);
    let r = f.recovery();
    assert_eq!(
        r["exited_unobserved"],
        json!([inc.to_string()]),
        "the inventory says the process is gone, with no invented exit code: {r}"
    );
    assert_eq!(
        r["deadlines_released"],
        json!([inc.to_string()]),
        "a job that is over has no deadline to supervise: {r}"
    );
    assert_eq!(
        r["deadlines_terminated_unsupervised"],
        json!([]),
        "nothing needed terminating: {r}"
    );
    assert_eq!(r["deadlines_supervised"], json!([]), "{r}");
    assert_eq!(
        r["released_reservations"],
        json!([inc.to_string()]),
        "the workload reservation is given back: {r}"
    );
    assert_eq!(
        f.deadlines().observation(&inc),
        WatchdogObservation::NotEnrolled,
        "the released deadline claims nothing, met or otherwise"
    );
    d.kill();
    wait_no_cgroups(&f);
}

/// An enrollment a previous boot left behind, read by a real watchdog of this
/// boot. After a reboot the recorded PID belongs to whatever the new boot gave
/// it, so nothing of it may be signalled: the deadline is retired as
/// `HostRebooted`, the process holding that PID lives, and the deadline reads
/// unavailable rather than met. The deadline is a day away, so only the boot
/// check explains the outcome.
#[test]
fn an_enrollment_from_a_previous_boot_is_retired_without_signalling_anything() {
    let f = Fixture::new("prevboot");
    let mut dog = f.watchdog(false);
    let mut d = f.daemon(&[]);
    let (session, inc) = create_and_prepare(&d, &f, SERVICE, "prevboot", 24 * 60 * 60);
    let inc = inc.expect("prepare a timed job");
    let pid = activate(&d, &session, SERVICE, 1, &inc).expect("activate");
    wait_ran(&f, "prevboot", 1);

    // Both supervisors stop, and the durable enrollment is rewritten into the
    // one a previous boot would have left: the same record, naming another boot.
    d.kill();
    dog.kill();
    let path = f
        .state_dir()
        .join(watchdog::DIR)
        .join("enroll")
        .join(format!("{inc}.json"));
    let mut record: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the enrollment")).unwrap();
    record["process"]["boot_id"] = json!("boot-before-this-one");
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();

    // A watchdog of this boot retires it by name, and signals nothing at all.
    let mut dog = f.watchdog(false);
    let verdict = wait_verdict(&f, &inc, ENFORCE_BOUND);
    assert!(
        matches!(verdict, watchdog::Verdict::HostRebooted { .. }),
        "an enrollment of another boot is retired, never enforced: {verdict:?}"
    );
    assert!(
        alive(pid),
        "the process that now holds the recorded pid is never signalled"
    );
    assert!(
        enrollment_retired(&f, &inc, ENFORCE_BOUND),
        "the retired enrollment is gone"
    );
    assert!(
        matches!(
            f.deadlines().observation(&inc),
            WatchdogObservation::Unavailable { .. }
        ),
        "a reboot is an availability fact, never a met deadline: {:?}",
        f.deadlines().observation(&inc)
    );
    // The live job keeps its cgroup: a retirement that signals nothing never
    // forces a running process out of its placement either.
    assert_eq!(f.reserved_cgroups(), vec![format!("inc-{inc}")]);
    dog.kill();
    reap(pid);
}

// ---- the watchdog signals nothing it cannot prove ---------------------------

/// The journalled PID comes to name another process before the deadline. The
/// watchdog signals nothing, and records that it found nothing of its own to
/// end: a `Vanished` deadline, never an enforcement it did not perform.
#[test]
fn the_watchdog_never_signals_a_pid_that_is_no_longer_the_enrolled_process() {
    let f = Fixture::new("foreign");
    let mut dog = f.watchdog(false);
    let mut d = f.daemon(&[]);
    let (_session, inc, pid) = run_timed_job(&d, &f, "foreign");

    // From now on the host reports that PID as another process, in no cgroup of
    // this domain. The real process is untouched.
    fixture::report_as_reused(&f.host_dir(), pid).unwrap();
    d.kill();
    let verdict = wait_verdict(&f, &inc, ENFORCE_BOUND);
    assert!(
        matches!(verdict, watchdog::Verdict::Vanished { .. }),
        "a deadline with nothing of its own left to end is not an enforcement: {verdict:?}"
    );
    assert!(
        alive(pid),
        "the process that holds the PID is never signalled"
    );
    dog.kill();
    reap(pid);
}

/// One watchdog per domain. A second one refuses rather than supervising the
/// same deadlines twice, and the first keeps the domain.
#[test]
fn a_second_watchdog_on_one_domain_refuses_and_the_first_keeps_the_domain() {
    let f = Fixture::new("second");
    let mut first = f.watchdog(false);
    assert_eq!(first.epoch(), 1);
    let mut second = f.watchdog(false);
    assert!(
        second.report.starts_with("error "),
        "a second watchdog must refuse: {}",
        second.report
    );
    assert!(second.report.contains("already holds"), "{}", second.report);
    assert_eq!(second.wait(), 3, "the refused watchdog exits non-zero");

    // The first one is still the domain's watchdog, so a timed job is admitted
    // and acknowledged at its epoch.
    let mut d = f.daemon(&[]);
    let (_session, inc, pid) = run_timed_job(&d, &f, "second");
    assert_eq!(
        f.deadlines().observation(&inc),
        WatchdogObservation::Acknowledged { epoch: 1 }
    );
    d.kill();
    first.kill();
    reap(pid);
}

// ---- the defeat run ---------------------------------------------------------

/// Remove independent deadline enrollment, so the deadline is held by a thread
/// of the request-serving daemon, and kill that daemon: the timed job outlives
/// its deadline, and this test detects it. The same sequence with the
/// enrollment in place ends the job at its deadline.
#[test]
fn defeat_run_without_independent_deadline_enrollment_the_job_survives_its_deadline() {
    // Defeated: nothing is enrolled, and the deadline dies with the daemon.
    let f = Fixture::new("defeat");
    let mut dog = f.watchdog(false);
    let mut d = f.daemon(&[("FASTENV_WD_DEFEAT", "no-independent-deadline")]);
    let (_session, inc, pid) = run_timed_job(&d, &f, "defeat");
    assert_eq!(
        f.deadlines().observation(&inc),
        WatchdogObservation::NotEnrolled,
        "the defeated daemon enrolls no deadline with the watchdog"
    );
    assert!(
        f.deadlines().enrolled().deadlines.is_empty(),
        "the defeated daemon leaves the watchdog nothing to hold"
    );
    d.kill();
    std::thread::sleep(Duration::from_millis(DEADLINE_SECS * 1000 + 2_000));
    assert!(
        alive(pid),
        "the defeat failed to reproduce: something ended the job"
    );
    assert!(
        f.deadlines().outcome(&inc).unwrap().is_none(),
        "the watchdog was never told about this deadline"
    );
    dog.kill();
    reap(pid);

    // Undefeated, over the same fixture shape: the deadline is enrolled and the
    // job is ended at it, with the daemon just as dead.
    let f = Fixture::new("defeat-off");
    let mut dog = f.watchdog(false);
    let mut d = f.daemon(&[]);
    let (_session, inc, pid) = run_timed_job(&d, &f, "defeat-off");
    assert!(f.deadlines().enrollment(&inc).unwrap().is_some());
    d.kill();
    assert!(
        wait_gone(pid, ENFORCE_BOUND),
        "with independent enrollment the deadline is enforced without the daemon"
    );
    assert!(matches!(
        wait_verdict(&f, &inc, ENFORCE_BOUND),
        watchdog::Verdict::Enforced { pinned: true, .. }
    ));
    dog.kill();
}
