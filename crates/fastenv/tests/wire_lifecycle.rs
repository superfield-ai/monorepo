// wire_lifecycle.rs — the version 1 lifecycle server driven end to end over a
// real unix socket by the real client (feature `fastenv-wire-lifecycle-server`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "The version 1 lifecycle server, as
//     implemented"
//   - docs/technical/runtime-architecture/04-fastenv-service.md
//
// What is real here: the daemon is a separate operating-system process, the
// socket is a unix socket with SO_PASSCRED on, every request line presents a
// signed job token and is bound to the kernel's view of the process that wrote
// it, the journal is fsynced to disk, the admission ledger is on disk, the
// prepare barrier is a real pipe the daemon alone holds the write end of, and
// the service is a real `/bin/sh` that execs `sleep`. The daemon is ended with
// SIGKILL, or stops dead at a named durable boundary, and the next daemon
// reconciles from the journal and the host.
//
// What is a fixture: cgroup v2 delegation. An ordinary uid on a host with a
// read-only `/sys/fs/cgroup` cannot make a cgroup, so `wire_server::fixture`
// supplies a cgroup tree as ordinary files and reports its membership in place
// of `/proc/<pid>/cgroup`. Start times, pidfds, signals and kills stay the
// kernel's. This run therefore proves the server's wiring, its durability and
// its refusals; it proves no containment and no profile, and it is advisory
// developer-host evidence, never grant-tier proof. The same server against
// `recovery::LinuxProbe`, a delegated cgroup subtree and `fastenv-ns` is
// `grant_host_the_v1_lifecycle_server_runs_a_real_service` in grant_host.rs,
// which has not run.
//
// Defeat runs, both at the end of this file:
//   - `defeat_run_without_durable_request_verification_one_request_launches_twice`
//     turns off durable request verification. A caller that lost its reply and
//     retried gets a second launch for one request ID. The same sequence with
//     the verification on launches once.
//   - `defeat_run_without_incarnation_verification_a_stale_stop_kills_the_replacement`
//     turns off incarnation verification. A stop that names an incarnation that
//     has already exited ends the replacement instead. With it on the stale stop
//     is refused by name and the replacement keeps running.
//   - `defeat_run_keeping_job_descriptors_until_remove_the_daemon_leaks_one_pipe_per_job`
//     keeps an ended job's descriptors until `remove`, as the daemon did before
//     `fastenv-serve-releases-job-pipes`. Jobs that end with no `remove` then
//     grow the daemon's pipe count by one each, so
//     `a_long_running_server_frees_every_ended_jobs_descriptors` would fail.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastenv::backend::{
    Backend, BackendError, Credentials, DeploymentId, Envelope, ExitView, Generation, ImageRef,
    IncarnationId, Lifecycle, Limits, Mutation, NetworkSpec, Next, Operation, OperationState,
    RequestId, Scope, ServiceId, ServiceSpec, ServiceView, SessionId, StreamItem, StreamRequest,
    UnixStreamDialer, UnixTransport, WireBackend,
};
use fastenv::journal::{Fault, FaultHook, IncarnationView, Journal, Options, Point};
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::socket_grant::{Enrollment, Grant, Peer};
use fastenv::wire_server::{self, fixture, CrashPoint};
use serde_json::{json, Value};

const PRINCIPAL: &str = "caller";
const JOB: &str = "job-wire-lifecycle";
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

/// The grant the operator issues to the one enrolled caller. Every operation,
/// scope, image, tier, profile and per-request ceiling is named: a resource the
/// grant has no ceiling for is refused. `pull` is not in it and is not in the gate's verb table.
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
            "events",
        ]),
        deployments: set(&[DEPLOYMENT]),
        services: set(&[SERVICE]),
        replica_families: Default::default(),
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
    }
}

/// One compatible service: a shell that records that it ran, then execs a long
/// sleep, so the held pid is the pid that runs the entrypoint.
fn spec(job_dir: &Path, mode: &str, credentials: &str, tier: &str) -> ServiceSpec {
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
            // Zero is a service, not an unbounded credential lease.
            wall_clock_secs: Some(0),
        },
        tier: tier.into(),
        profile: "native-worker".into(),
        credentials: Credentials {
            mode: credentials.into(),
        },
        volumes: vec![],
        files: vec![],
        readiness: None,
        incarnation_env: None,
        image_user: None,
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
            .prefix(&format!("fe-wire-{tag}-"))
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

    /// Start a daemon over this fixture's state and wait until it has bound the
    /// socket and issued the caller's token.
    fn daemon(&self, extra: &[(&str, &str)]) -> Daemon {
        self.daemon_token("token", extra)
    }

    /// As `daemon`, writing the token to `<dir>/<name>`. Each daemon has its own
    /// token authority, so each generation gets its own file and no caller can
    /// pick up a token the previous daemon issued.
    fn daemon_token(&self, name: &str, extra: &[(&str, &str)]) -> Daemon {
        let token_path = self.dir.join(name);
        let _ = std::fs::remove_file(&token_path);
        let exe = std::env::current_exe().unwrap();
        let mut cmd = Command::new(exe);
        cmd.args([
            "--exact",
            "wire_lifecycle_daemon_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FASTENV_WIRE_DAEMON", "1")
        .env("FASTENV_WIRE_DIR", &self.dir)
        .env("FASTENV_WIRE_JOB", &self.job)
        .env("FASTENV_WIRE_SOCKET", &self.sock)
        .env("FASTENV_WIRE_TOKEN", &token_path)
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

    /// Every incarnation the journal holds. Only call it with no daemon
    /// running: the journal refuses a second holder of its lock.
    fn incarnations(&self) -> Vec<IncarnationView> {
        let (j, _) = Journal::open(
            &self.dir.join("state").join("journal"),
            Options::new(&host_boot_id().unwrap(), "/fastenv-fixture"),
        )
        .expect("open the journal for reading");
        j.all_incarnations()
    }

    /// The `inc-*` directories the fixture cgroup tree holds right now.
    fn reserved_cgroups(&self) -> Vec<String> {
        let root = self.dir.join("host").join("cgroup");
        let mut out: Vec<String> = std::fs::read_dir(root)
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

    /// A line client, for a request the typed client would refuse before it
    /// reached the wire, and for a caller that writes and then dies.
    fn raw(&self) -> Raw {
        let s = UnixStream::connect(&self.sock).expect("connect to the daemon");
        Raw {
            w: s.try_clone().unwrap(),
            r: BufReader::new(s),
            token: self.token.clone(),
        }
    }

    /// End the daemon the way a machine does: SIGKILL, no shutdown.
    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Wait for a daemon that was configured to stop at a durable boundary.
    fn wait_for_crash(mut self) -> i32 {
        let status = self.child.wait().expect("wait for the daemon");
        status.code().unwrap_or(-1)
    }
}

struct Raw {
    w: UnixStream,
    r: BufReader<UnixStream>,
    token: String,
}

impl Raw {
    fn write(&mut self, mut v: Value) {
        v["token"] = Value::String(self.token.clone());
        let mut line = v.to_string();
        line.push('\n');
        self.w.write_all(line.as_bytes()).expect("write a request");
        self.w.flush().unwrap();
    }

    fn call(&mut self, v: Value) -> Value {
        self.write(v);
        let mut line = String::new();
        self.r.read_line(&mut line).expect("read a reply");
        serde_json::from_str(&line).expect("a JSON reply")
    }

    fn refusal(&mut self, v: Value) -> String {
        let r = self.call(v);
        assert_eq!(r["ok"], json!(false), "{r}");
        r["error"]["refusal"]["reason"]
            .as_str()
            .or_else(|| r["error"]["message"].as_str())
            .unwrap_or("")
            .to_owned()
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

/// Drive one service from `create` to `remove` against `d`, returning the
/// session, the incarnation and its host pid.
fn run_service(
    d: &Daemon,
    f: &Fixture,
    mode: &str,
    first_request: u64,
) -> (SessionId, IncarnationId, u32) {
    let c = d.client();
    let session = SessionId::parse(&uuid(1)).unwrap();
    std::fs::create_dir_all(f.job.join(mode)).unwrap();
    let created = c
        .submit(&envelope(
            &session,
            first_request,
            None,
            None,
            Mutation::Create {
                spec: spec(&f.job, mode, "none", "grant"),
            },
        ))
        .expect("create");
    assert_eq!(succeeded(&created)["generation"], json!(1));
    let prepared = c
        .submit(&envelope(
            &session,
            first_request + 1,
            Some(1),
            None,
            Mutation::Prepare,
        ))
        .expect("prepare");
    let inc = IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    let activated = c
        .submit(&envelope(
            &session,
            first_request + 2,
            Some(1),
            Some(&inc),
            Mutation::Activate,
        ))
        .expect("activate");
    let pid = succeeded(&activated)["pid"].as_u64().unwrap() as u32;
    (session, inc, pid)
}

// ---- the daemon and the dying caller, re-executed from this binary ----------

/// The daemon. It is not a test: it runs only when the harness above starts
/// this binary again with FASTENV_WIRE_DAEMON=1, and it never returns.
#[test]
fn wire_lifecycle_daemon_helper() {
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
        Ok("after-launch") => Some(CrashPoint::AfterLaunch),
        Ok("before-result") => Some(CrashPoint::BeforeResult),
        _ => None,
    };
    cfg.crash_op = std::env::var("FASTENV_WIRE_CRASH_OP").ok();
    #[cfg(debug_assertions)]
    {
        cfg.defeat = match std::env::var("FASTENV_WIRE_DEFEAT").as_deref() {
            Ok("no-durable-request") => wire_server::Defeat::NoDurableRequest,
            Ok("no-incarnation-verification") => wire_server::Defeat::NoIncarnationVerification,
            Ok("no-recheck-after-restart") => wire_server::Defeat::NoRecheckAfterRestart,
            Ok("no-stop-hold") => wire_server::Defeat::NoStopHold,
            Ok("no-stream-open-check") => wire_server::Defeat::NoStreamOpenCheck,
            Ok("no-unrecorded-hold") => wire_server::Defeat::NoUnrecordedHold,
            Ok("no-refused-write-hold") => wire_server::Defeat::NoRefusedWriteHold,
            Ok("release-outside-gate") => wire_server::Defeat::ReleaseOutsideGate,
            Ok("keep-job-descriptors-until-remove") => {
                wire_server::Defeat::KeepJobDescriptorsUntilRemove
            }
            _ => wire_server::Defeat::None,
        };
        cfg.stop_pause = std::env::var_os("FASTENV_WIRE_STOP_PAUSE").map(PathBuf::from);
        cfg.release_pause = std::env::var_os("FASTENV_WIRE_RELEASE_PAUSE").map(PathBuf::from);
        cfg.recheck_interval = std::env::var("FASTENV_WIRE_RECHECK_SECS")
            .ok()
            .map(|s| Duration::from_secs(s.parse().expect("FASTENV_WIRE_RECHECK_SECS")));
    }
    // How old the domain watchdog's heartbeat may be, and how long `prepare` waits for it to
    // acknowledge a deadline, for the tests that start one.
    if let Ok(ms) = std::env::var("FASTENV_WIRE_WATCHDOG_STALE_MS") {
        cfg.watchdog_stale_after_ms = ms.parse().expect("FASTENV_WIRE_WATCHDOG_STALE_MS");
    }
    if let Ok(ms) = std::env::var("FASTENV_WIRE_DEADLINE_ACK_MS") {
        cfg.deadline_ack_wait_ms = ms.parse().expect("FASTENV_WIRE_DEADLINE_ACK_MS");
    }
    // A run longer than the default token lifetime asks for a longer one.
    let token_ttl_ms = std::env::var("FASTENV_WIRE_TOKEN_TTL_MS")
        .ok()
        .map(|ms| ms.parse().expect("FASTENV_WIRE_TOKEN_TTL_MS"));
    // While the named file exists, the journal refuses every lifecycle record.
    if let Some(refuse) = std::env::var_os("FASTENV_WIRE_REFUSE_LIFECYCLE").map(PathBuf::from) {
        let hook: FaultHook = Arc::new(move |kind, point, _| {
            if kind == "lifecycle" && point == Point::BeforeWrite && refuse.exists() {
                Fault::Refuse
            } else {
                Fault::None
            }
        });
        cfg.journal_fault = Some(hook);
    }
    let launcher = Arc::new(PlainHold {
        dir: job.clone(),
        defeat: None,
    });
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe()))
        .expect("open the version 1 server");
    eprintln!("daemon: recovery {:?}", server.recovery());

    // The operator enrolls one pinned host controller and issues it one
    // job-scoped token. Authority never comes from a request field.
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
        .issue_root(PRINCIPAL, JOB, grant(), token_ttl_ms, None)
        .expect("issue the caller's token");

    let listener = fastenv::service::bind(&sock).expect("bind the socket");
    let tmp = token_path.with_extension("tmp");
    std::fs::write(&tmp, issued.token.expose()).unwrap();
    std::fs::rename(&tmp, &token_path).unwrap();
    server.serve(listener).expect("serve");
}

/// A caller that publishes its own pid for the operator to enrol, waits for its
/// token, writes one request line, and then blocks on the reply until the test
/// kills it. The gate pins the process that wrote the line, so a caller that is
/// already gone when the gate reads its line is refused as `peer-unverifiable`;
/// this one is alive when its request is admitted and dead before it reads the
/// answer, which is the lost reply the contract is about.
#[test]
fn wire_lifecycle_dying_caller_helper() {
    if std::env::var("FASTENV_WIRE_DYING_CALLER").as_deref() != Ok("1") {
        return;
    }
    let sock = PathBuf::from(std::env::var_os("FASTENV_WIRE_SOCKET").unwrap());
    let token_path = PathBuf::from(std::env::var_os("FASTENV_WIRE_TOKEN").unwrap());
    let pid_path = PathBuf::from(std::env::var_os("FASTENV_WIRE_CALLER_PID_FILE").unwrap());
    let line = std::env::var("FASTENV_WIRE_LINE").unwrap();
    let tmp = pid_path.with_extension("tmp");
    std::fs::write(&tmp, std::process::id().to_string()).unwrap();
    std::fs::rename(&tmp, &pid_path).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let token = loop {
        if let Ok(t) = std::fs::read_to_string(&token_path) {
            if !t.trim().is_empty() {
                break t.trim().to_owned();
            }
        }
        assert!(Instant::now() < deadline, "no token for the dying caller");
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut v: Value = serde_json::from_str(&line).unwrap();
    v["token"] = Value::String(token);
    let s = UnixStream::connect(&sock).unwrap();
    let mut w = s.try_clone().unwrap();
    let mut r = BufReader::new(s);
    let mut out = v.to_string();
    out.push('\n');
    w.write_all(out.as_bytes()).unwrap();
    w.flush().unwrap();
    // Block on the reply. The test kills this process before it acts on one.
    let mut reply = String::new();
    let _ = r.read_line(&mut reply);
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Start the dying caller and wait until it has published its pid, so the
/// operator can enrol the exact process that is about to die.
fn start_dying_caller(f: &Fixture, token_name: &str, env: &Envelope) -> (Child, u32) {
    let pid_file = f.dir.join("caller.pid");
    let _ = std::fs::remove_file(&pid_file);
    let line = serde_json::to_string(env).unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "wire_lifecycle_dying_caller_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FASTENV_WIRE_DYING_CALLER", "1")
        .env("FASTENV_WIRE_SOCKET", &f.sock)
        .env("FASTENV_WIRE_TOKEN", f.dir.join(token_name))
        .env("FASTENV_WIRE_CALLER_PID_FILE", &pid_file)
        .env("FASTENV_WIRE_LINE", line)
        .stdin(Stdio::null())
        .spawn()
        .expect("spawn the dying caller");
    let deadline = Instant::now() + Duration::from_secs(30);
    let pid = loop {
        if let Ok(p) = std::fs::read_to_string(&pid_file) {
            if let Ok(n) = p.trim().parse::<u32>() {
                break n;
            }
        }
        assert!(Instant::now() < deadline, "the dying caller never started");
        std::thread::sleep(Duration::from_millis(20));
    };
    (child, pid)
}

/// The caller the daemon enrolls is this test process, unless a test says
/// otherwise.
fn caller_pid() -> String {
    std::process::id().to_string()
}

// ---- the advertised contract ------------------------------------------------

/// The server advertises the seven mutations it implements, the one tier and the
/// one credential mode, and nothing else. An unimplemented operation is refused
/// by name with the capability it lacks.
#[test]
fn the_server_advertises_only_what_it_implements() {
    let f = Fixture::new("caps");
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let c = d.client();
    let caps = c.capabilities().unwrap();
    assert_eq!(caps.provider, "fastenv-native");
    assert_eq!(caps.protocol_versions, vec![1]);
    assert_eq!(caps.tiers, vec!["grant"]);
    assert_eq!(caps.credential_modes, vec!["none"]);
    assert_eq!(
        caps.operations,
        vec!["create", "prepare", "activate", "replace", "stop", "exec", "remove"]
    );
    assert!(caps.durable_operations, "the journal is durable");
    assert!(caps.generations, "generations are allocated and compared");
    assert!(
        caps.events,
        "the event stream is served from the durable journal (fastenv-wire-event-log-streams)"
    );
    assert!(
        !caps.logs,
        "this daemon configures no capture spool, so it advertises no log stream"
    );
    assert!(
        caps.egress_endpoints.is_empty(),
        "egress is never automatic"
    );
    assert_eq!(caps.bounds.max_frame_bytes, 1 << 20);

    // The shared adapter vectors every provider must pass, against the real
    // server over the real socket.
    let outcomes = fastenv::backend::run_adapter_contract(&c);
    for (id, r) in &outcomes {
        eprintln!("  {id:<40} {r:?}");
    }
    let failed: Vec<&str> = outcomes
        .iter()
        .filter(|(_, r)| r.is_err())
        .map(|(id, _)| *id)
        .collect();
    assert!(failed.is_empty(), "{outcomes:?}");

    // An unadvertised operation, on the wire, is refused before any effect.
    let mut raw = d.raw();
    // `pull` is not in the gate's verb table, so the gate refuses it by name before the server sees it.
    let reason = raw.refusal(json!({
        "protocol": 1,
        "session": uuid(1),
        "request": uuid(900),
        "scope": {"deployment_id": DEPLOYMENT, "service_id": SERVICE},
        "body": {"op": "pull", "image": {"repository": "acme/render", "digest": digest()}},
    }));
    assert!(
        reason.contains("operation-not-granted"),
        "an unserved verb must be refused by the gate: {reason}"
    );
    d.kill();
}

/// `credentials.mode` is `none` only, so nothing here waits on CCSD. `file` and
/// `ccsd-proxy` are refused by field with the capability they need, and the
/// `trusted` tier is refused whatever a grant says.
#[test]
fn only_credentials_mode_none_is_served_and_the_trusted_tier_is_refused() {
    let f = Fixture::new("creds");
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let mut raw = d.raw();
    for (mode, want) in [
        ("file", "credentials:file"),
        ("ccsd-proxy", "credentials:ccsd-proxy"),
    ] {
        let line = json!({
            "protocol": 1,
            "session": uuid(1),
            "request": uuid(910),
            "scope": {"deployment_id": DEPLOYMENT, "service_id": SERVICE},
            "body": {"op": "create", "spec": spec(&f.job, "creds", mode, "grant")},
        });
        let r = raw.call(line);
        assert_eq!(r["ok"], json!(false), "{r}");
        assert_eq!(r["error"]["refusal"]["field"], json!("credentials.mode"));
        assert_eq!(
            r["error"]["refusal"]["missing_capability"],
            json!(want),
            "{r}"
        );
    }
    // The trusted tier is rejected, and the grant that names `grant` cannot
    // widen it. The gate refuses it first, by its own name.
    let mut raw = d.raw();
    let reason = raw.refusal(json!({
        "protocol": 1,
        "session": uuid(1),
        "request": uuid(911),
        "scope": {"deployment_id": DEPLOYMENT, "service_id": SERVICE},
        "body": {"op": "create", "spec": spec(&f.job, "creds", "none", "trusted")},
    }));
    assert_eq!(reason, "unsupported-tier", "{reason}");
    // Nothing was created: a refusal has no side effect.
    let c = d.client();
    let snap = c.snapshot(&scope()).unwrap();
    assert!(snap.services.is_empty(), "{snap:?}");
    d.kill();
}

/// The gate refuses, on a version 1 line, every form that would reach a host
/// path, a host account, a reserved attribute or an undeclared endpoint. None
/// of them is a request field the server can be talked into honouring.
#[test]
fn the_gate_refuses_host_paths_host_accounts_and_reserved_attributes() {
    let f = Fixture::new("gate");
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let base = |extra: Value| -> Value {
        let mut spec = serde_json::to_value(spec(&f.job, "gate", "none", "grant")).unwrap();
        if let Some(o) = extra.as_object() {
            for (k, v) in o {
                spec[k] = v.clone();
            }
        }
        json!({
            "protocol": 1,
            "session": uuid(1),
            "request": uuid(920),
            "scope": {"deployment_id": DEPLOYMENT, "service_id": SERVICE},
            "body": {"op": "create", "spec": spec},
        })
    };
    // A host path anywhere in the request.
    let mut raw = d.raw();
    assert_eq!(
        raw.refusal(base(json!({"host_path": "/etc"}))),
        "host-path-refused"
    );
    // A host account.
    let mut raw = d.raw();
    assert_eq!(
        raw.refusal(base(json!({"run_as": "root"}))),
        "host-account-unauthorized"
    );
    // An attribute that derives from enrollment.
    let mut raw = d.raw();
    assert_eq!(
        raw.refusal(base(json!({"tenant": "someone-else"}))),
        "reserved-attribute"
    );
    // A reserved attribute hidden inside the spec's own env map.
    let mut raw = d.raw();
    assert_eq!(
        raw.refusal(base(json!({"env": {"principal_id": "someone-else"}}))),
        "reserved-attribute"
    );
    // An endpoint the operator never declared. The collector is never added.
    let mut raw = d.raw();
    assert_eq!(
        raw.refusal(base(
            json!({"network": {"egress": ["collector"], "ingress": []}})
        )),
        "not-granted"
    );
    // A scope the grant does not hold.
    let mut raw = d.raw();
    let mut other = base(json!({}));
    other["scope"]["service_id"] = json!("not-granted");
    assert_eq!(raw.refusal(other), "scope-denied");
    // No token at all.
    let s = UnixStream::connect(&f.sock).unwrap();
    let mut w = s.try_clone().unwrap();
    let mut r = BufReader::new(s);
    w.write_all(b"{\"op\":\"capabilities\"}\n").unwrap();
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    assert!(line.contains("token-missing"), "{line}");
    d.kill();
}

// ---- one real service, end to end -------------------------------------------

/// One compatible service through the whole lifecycle on the real socket:
/// `capabilities`, `create`, `prepare`, `activate`, `status`, `operation`,
/// `stop`, `remove`. The entrypoint runs only after `activate`, the journal
/// holds the exact incarnation and its durable identity, the admission ledger
/// holds the charge while the service is up and frees it on stop, and the
/// incarnation's cgroup is made and removed with it.
#[test]
fn one_real_service_runs_through_the_whole_version_one_lifecycle() {
    let f = Fixture::new("happy");
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let c = d.client();
    let session = SessionId::parse(&uuid(1)).unwrap();
    std::fs::create_dir_all(f.job.join("happy")).unwrap();

    // create: an immutable generation, compare-and-swap from nothing.
    let created = c
        .submit(&envelope(
            &session,
            10,
            None,
            None,
            Mutation::Create {
                spec: spec(&f.job, "happy", "none", "grant"),
            },
        ))
        .expect("create");
    assert_eq!(succeeded(&created)["generation"], json!(1));
    // prepare: a fresh incarnation, held at the barrier with no image code run.
    let prepared = c
        .submit(&envelope(&session, 12, Some(1), None, Mutation::Prepare))
        .expect("prepare");
    let inc = IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    assert_eq!(f.reserved_cgroups(), vec![format!("inc-{inc}")]);
    // A second create over a service with a live incarnation is refused: it already exists.
    let again = c.submit(&envelope(
        &session,
        99,
        None,
        None,
        Mutation::Create {
            spec: spec(&f.job, "happy", "none", "grant"),
        },
    ));
    assert!(
        matches!(&again, Err(BackendError::Refused(r)) if r.reason == "already-exists"),
        "{again:?}"
    );

    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        f.ran_lines("happy"),
        0,
        "the entrypoint ran before activate; the barrier did not hold"
    );
    let snap = c.snapshot(&scope()).unwrap();
    assert_eq!(snap.services.len(), 1);
    assert_eq!(snap.services[0].lifecycle, Lifecycle::Prepared);
    assert_eq!(snap.services[0].incarnation.as_ref(), Some(&inc));

    // A second prepare of the same generation is refused while one is live.
    let live = c.submit(&envelope(&session, 13, Some(1), None, Mutation::Prepare));
    assert!(
        matches!(&live, Err(BackendError::Refused(r)) if r.reason == "incarnation-live"),
        "{live:?}"
    );

    // activate: the barrier is released only for the journalled identity.
    let activated = c
        .submit(&envelope(
            &session,
            14,
            Some(1),
            Some(&inc),
            Mutation::Activate,
        ))
        .expect("activate");
    let pid = succeeded(&activated)["pid"].as_u64().unwrap() as u32;
    let deadline = Instant::now() + Duration::from_secs(10);
    while f.ran_lines("happy") == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(f.ran_lines("happy"), 1, "the entrypoint ran exactly once");
    assert!(alive(pid), "the service process is not running");
    let snap = c.snapshot(&scope()).unwrap();
    assert_eq!(snap.services[0].lifecycle, Lifecycle::Running);

    // operation: the stored result of a request, by request ID.
    let op = c
        .operation(&session, &RequestId::parse(&uuid(14)).unwrap())
        .expect("operation");
    assert!(op.is_succeeded(), "{op:?}");
    assert_eq!(op.digest, activated.digest);
    // A request this principal never made is not success.
    let unseen = c.operation(&session, &RequestId::parse(&uuid(777)).unwrap());
    assert!(!matches!(&unseen, Ok(o) if o.is_succeeded()), "{unseen:?}");

    // stop: a graceful signal aimed through the pidfd of the journalled
    // identity, then the cgroup takes whatever is left.
    let stopped = c
        .submit(&envelope(
            &session,
            15,
            Some(1),
            Some(&inc),
            Mutation::Stop { grace_secs: 5 },
        ))
        .expect("stop");
    assert!(succeeded(&stopped)["exit"].is_object(), "{stopped:?}");
    assert!(wait_gone(pid, Duration::from_secs(10)), "the service lives");
    let snap = c.snapshot(&scope()).unwrap();
    assert_eq!(snap.services[0].lifecycle, Lifecycle::Exited);
    assert!(
        f.reserved_cgroups().is_empty(),
        "the incarnation's cgroup outlived it: {:?}",
        f.reserved_cgroups()
    );

    // remove: the terminal move. A running incarnation could not reach it.
    let removed = c
        .submit(&envelope(
            &session,
            16,
            Some(1),
            Some(&inc),
            Mutation::Remove,
        ))
        .expect("remove");
    assert!(removed.is_succeeded(), "{removed:?}");
    let snap = c.snapshot(&scope()).unwrap();
    assert_eq!(snap.services[0].lifecycle, Lifecycle::Removed);
    d.kill();

    // The journal holds one incarnation for the whole run: one request, one
    // launch, one identity.
    let incs = f.incarnations();
    assert_eq!(incs.len(), 1, "{incs:?}");
    assert_eq!(incs[0].id, inc);
    let id = incs[0].identity.as_ref().expect("a durable identity");
    assert_eq!(id.pid, pid);
    assert!(
        id.cgroup.ends_with(&format!("inc-{inc}")),
        "the identity's cgroup is not the reserved one: {}",
        id.cgroup
    );
}

// ---- death at a durable boundary --------------------------------------------

/// Create the service, then run `prepare` (or `activate`) under a daemon that
/// stops dead at `point`. Returns the fixture, the session and what the client
/// saw for the request that died.
fn created(f: &Fixture, mode: &str, request: u64) -> (SessionId, Daemon) {
    std::fs::create_dir_all(f.job.join(mode)).unwrap();
    let session = SessionId::parse(&uuid(1)).unwrap();
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let c = d.client();
    c.submit(&envelope(
        &session,
        request,
        None,
        None,
        Mutation::Create {
            spec: spec(&f.job, mode, "none", "grant"),
        },
    ))
    .expect("create");
    drop(c);
    (session, d)
}

/// The daemon stops dead after intent is durable and before anything is done.
/// The next daemon turns the operation into `unknown`, it is never driven again
/// under its request ID, and nothing was launched.
#[test]
fn a_daemon_that_dies_at_the_intent_boundary_leaves_unknown_and_launches_nothing() {
    let f = Fixture::new("intent");
    std::fs::create_dir_all(f.job.join("intent")).unwrap();
    let session = SessionId::parse(&uuid(1)).unwrap();
    // One daemon: it serves `create`, then stops the moment `prepare`'s intent
    // is durable.
    let d = f.daemon(&[
        ("FASTENV_WIRE_CLIENT_PID", &caller_pid()),
        ("FASTENV_WIRE_CRASH_AT", "after-intent"),
        ("FASTENV_WIRE_CRASH_OP", "prepare"),
    ]);
    let c = d.client();
    c.submit(&envelope(
        &session,
        20,
        None,
        None,
        Mutation::Create {
            spec: spec(&f.job, "intent", "none", "grant"),
        },
    ))
    .expect("create");
    let prepare = envelope(&session, 21, Some(1), None, Mutation::Prepare);
    let lost = c.submit(&prepare);
    // The request was written and no reply came: the client reports `unknown`
    // and never resends. Only a request that was never written is a safe retry.
    match &lost {
        Ok(op) => assert!(op.is_unknown(), "{op:?}"),
        Err(BackendError::NotSent(_)) => panic!("the request reached the daemon, so it was sent"),
        Err(e) => panic!("{e:?}"),
    }
    drop(c);
    assert_eq!(d.wait_for_crash(), wire_server::CRASH_EXIT);
    assert!(
        f.reserved_cgroups().is_empty(),
        "a daemon that died at the intent boundary left a cgroup: {:?}",
        f.reserved_cgroups()
    );
    assert_eq!(f.ran_lines("intent"), 0, "something was launched");
    assert!(f.incarnations().is_empty(), "an incarnation was allocated");

    // The next daemon makes it `unknown`, and the same request ID returns that
    // forever: an unknown operation is never driven again.
    let d = f.daemon_token("token2", &[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let c = d.client();
    let op = c
        .operation(&session, &RequestId::parse(&uuid(21)).unwrap())
        .expect("operation");
    assert!(op.is_unknown(), "{op:?}");
    let retried = c.submit(&prepare).expect("the retry is answered");
    assert!(retried.is_unknown(), "{retried:?}");
    assert_eq!(f.ran_lines("intent"), 0, "the retry launched something");
    assert!(
        f.reserved_cgroups().is_empty(),
        "the retry launched: {:?}",
        f.reserved_cgroups()
    );
    // A new request ID is the only way forward, and it works.
    let fresh = c
        .submit(&envelope(&session, 22, Some(1), None, Mutation::Prepare))
        .expect("a new request may act");
    assert!(fresh.is_succeeded(), "{fresh:?}");
    drop(c);
    d.kill();
    let incs = f.incarnations();
    assert_eq!(
        incs.len(),
        1,
        "the unknown request allocated an incarnation too: {incs:?}"
    );
}

/// The daemon stops dead after the job is held and before its identity is
/// durable. The job's barrier dies with the daemon, so it runs no image code,
/// and the next daemon fails the incarnation and sweeps its cgroup.
#[test]
fn a_daemon_that_dies_at_the_launch_boundary_runs_no_code_and_reconciles() {
    let f = Fixture::new("launch");
    std::fs::create_dir_all(f.job.join("launch")).unwrap();
    let session = SessionId::parse(&uuid(1)).unwrap();
    let d = f.daemon(&[
        ("FASTENV_WIRE_CLIENT_PID", &caller_pid()),
        ("FASTENV_WIRE_CRASH_AT", "after-launch"),
        ("FASTENV_WIRE_CRASH_OP", "prepare"),
    ]);
    let c = d.client();
    c.submit(&envelope(
        &session,
        30,
        None,
        None,
        Mutation::Create {
            spec: spec(&f.job, "launch", "none", "grant"),
        },
    ))
    .expect("create");
    let prepare = envelope(&session, 31, Some(1), None, Mutation::Prepare);
    let lost = c.submit(&prepare).expect("the reply is lost, not refused");
    assert!(lost.is_unknown(), "{lost:?}");
    drop(c);
    assert_eq!(d.wait_for_crash(), wire_server::CRASH_EXIT);

    // The daemon held the only write end of the barrier. It is gone, so the job
    // read EOF and exited without running the entrypoint.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        f.ran_lines("launch"),
        0,
        "a job whose daemon died ran image code"
    );
    // One incarnation was allocated and never got a durable identity.
    let incs = f.incarnations();
    assert_eq!(incs.len(), 1, "{incs:?}");
    assert!(incs[0].identity.is_none(), "{incs:?}");
    assert_eq!(f.reserved_cgroups().len(), 1, "the cgroup was made");

    // The next daemon reconciles: no durable identity means the process is
    // unmatched, so the incarnation fails and its cgroup is swept.
    let d = f.daemon_token("token2", &[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let c = d.client();
    let snap = c.snapshot(&scope()).unwrap();
    assert_eq!(snap.services[0].lifecycle, Lifecycle::Failed, "{snap:?}");
    assert!(
        f.reserved_cgroups().is_empty(),
        "the swept cgroup is still there: {:?}",
        f.reserved_cgroups()
    );
    let op = c
        .operation(&session, &RequestId::parse(&uuid(31)).unwrap())
        .unwrap();
    assert!(op.is_unknown(), "{op:?}");
    // The same request ID is still never driven again.
    let retried = c.submit(&prepare).expect("answered from the record");
    assert!(retried.is_unknown(), "{retried:?}");
    assert!(
        f.reserved_cgroups().is_empty(),
        "the retry launched a second job: {:?}",
        f.reserved_cgroups()
    );
    drop(c);
    d.kill();
    assert_eq!(
        f.incarnations().len(),
        1,
        "one request ID allocated more than one incarnation"
    );
}

/// The daemon stops dead after the barrier is released and before the result is
/// durable. The service is running and nothing knows whether it is: the
/// operation is `unknown`, the incarnation is `Uncertain`, it is pinned and left
/// running, and the next daemon adopts it rather than signalling a process it
/// cannot prove it is finished with.
#[test]
fn a_daemon_that_dies_at_the_result_boundary_leaves_a_running_service_uncertain() {
    let f = Fixture::new("result");
    std::fs::create_dir_all(f.job.join("result")).unwrap();
    let session = SessionId::parse(&uuid(1)).unwrap();
    let d = f.daemon(&[
        ("FASTENV_WIRE_CLIENT_PID", &caller_pid()),
        ("FASTENV_WIRE_CRASH_AT", "before-result"),
        ("FASTENV_WIRE_CRASH_OP", "activate"),
    ]);
    let c = d.client();
    c.submit(&envelope(
        &session,
        40,
        None,
        None,
        Mutation::Create {
            spec: spec(&f.job, "result", "none", "grant"),
        },
    ))
    .expect("create");
    let prepared = c
        .submit(&envelope(&session, 41, Some(1), None, Mutation::Prepare))
        .expect("prepare");
    let inc = IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    let pid = succeeded(&prepared)["pid"].as_u64().expect("the held pid") as u32;
    assert!(alive(pid), "the held job is gone");

    let activate = envelope(&session, 42, Some(1), Some(&inc), Mutation::Activate);
    let lost = c.submit(&activate).expect("the reply is lost, not refused");
    assert!(lost.is_unknown(), "{lost:?}");
    drop(c);
    assert_eq!(d.wait_for_crash(), wire_server::CRASH_EXIT);

    // The release did happen, so the entrypoint ran, and it is still running.
    let deadline = Instant::now() + Duration::from_secs(10);
    while f.ran_lines("result") == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(f.ran_lines("result"), 1, "the released job never ran");
    assert!(alive(pid), "the released service is gone");

    let d = f.daemon_token("token2", &[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    assert!(alive(pid), "restart signalled a process it cannot prove");
    let c = d.client();
    let snap = c.snapshot(&scope()).unwrap();
    assert_eq!(snap.services[0].lifecycle, Lifecycle::Uncertain, "{snap:?}");
    let op = c
        .operation(&session, &RequestId::parse(&uuid(42)).unwrap())
        .unwrap();
    assert!(op.is_unknown(), "{op:?}");
    // The retry is answered from the record, so nothing is activated twice.
    assert!(c.submit(&activate).expect("answered").is_unknown());
    assert_eq!(f.ran_lines("result"), 1, "the retry released a second time");

    // A stop of an uncertain incarnation is allowed, and it ends the process the
    // journal named and no other.
    let stopped = c
        .submit(&envelope(
            &session,
            43,
            Some(1),
            Some(&inc),
            Mutation::Stop { grace_secs: 2 },
        ))
        .expect("stop an uncertain incarnation");
    assert!(stopped.is_succeeded(), "{stopped:?}");
    assert!(wait_gone(pid, Duration::from_secs(10)), "it still runs");
    drop(c);
    d.kill();
}

/// A caller that writes a request and is killed before it reads the reply. The
/// effect happened once. A caller the operator re-enrols after that death
/// retries the same request ID in the same durable session, and is answered
/// from the record: nothing is launched a second time.
#[test]
fn a_caller_that_dies_before_its_reply_does_not_duplicate_the_launch() {
    let f = Fixture::new("caller");
    std::fs::create_dir_all(f.job.join("caller")).unwrap();
    let session = SessionId::parse(&uuid(1)).unwrap();
    let (_, d) = created(&f, "caller", 50);
    d.kill();

    // The caller that is about to die publishes its pid first, so the operator
    // enrols the exact process that holds the token.
    let prepare = envelope(&session, 51, Some(1), None, Mutation::Prepare);
    let (mut child, caller) = start_dying_caller(&f, "token2", &prepare);
    let d = f.daemon_token(
        "token2",
        &[("FASTENV_WIRE_CLIENT_PID", &caller.to_string())],
    );
    // Wait until the daemon has launched the job for that request, so the
    // caller was alive when its request was admitted, then kill the caller
    // before it acts on any reply.
    let deadline = Instant::now() + Duration::from_secs(30);
    while f.reserved_cgroups().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        f.reserved_cgroups().len(),
        1,
        "the daemon did not serve the caller's request"
    );
    let _ = child.kill();
    let _ = child.wait();
    assert!(!alive(caller), "the caller is still running");
    d.kill();

    // The operator enrols the caller's replacement for the same principal. It
    // reconnects to the durable session and retries the same request ID.
    let d = f.daemon_token("token3", &[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let c = d.client();
    let retried = c.submit(&prepare).expect("answered from the record");
    assert!(
        retried.is_succeeded() || retried.is_unknown(),
        "a request the daemon already served must be answered from the record, \
         never run again: {retried:?}"
    );
    assert!(
        f.reserved_cgroups().is_empty(),
        "the retry launched a second job: {:?}",
        f.reserved_cgroups()
    );
    drop(c);
    d.kill();
    let incs = f.incarnations();
    assert_eq!(
        incs.len(),
        1,
        "one request ID launched more than once: {incs:?}"
    );
    assert_eq!(f.ran_lines("caller"), 0, "an unactivated job ran code");
}

// ---- a cleanup that is not confirmed keeps the charge -----------------------
//
// Feature `fastenv-every-release-confirms-cleanup`. The fixture host can make a cgroup kill fail,
// or keep every placed PID listed as a member (`fixture::CleanupFault`). Under either fault, stop,
// a job's own exit and remove each leave the incarnation's ledger charge in place and its state
// unresolved. With the fault cleared, the same step completes and frees the charge.

/// Whether the admission ledger, read from the file the daemon writes, still charges `inc`.
fn charged(f: &Fixture, inc: &IncarnationId) -> bool {
    let text =
        std::fs::read_to_string(f.dir.join("state").join("admission").join("admission.json"))
            .unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    v.get("reservations")
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key(inc.as_str()))
}

/// The one incarnation the ledger charges, when the client never learnt its ID.
fn charged_incarnation(f: &Fixture) -> Option<IncarnationId> {
    let text =
        std::fs::read_to_string(f.dir.join("state").join("admission").join("admission.json"))
            .unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    v.get("reservations")
        .and_then(Value::as_object)?
        .keys()
        .find_map(|k| IncarnationId::parse(k).ok())
}

fn set_fault(f: &Fixture, fault: Option<fixture::CleanupFault>) {
    fixture::set_cleanup_fault(&f.dir.join("host"), fault).expect("set the fixture fault");
}

fn lifecycle_of(d: &Daemon, inc: &IncarnationId) -> Option<Lifecycle> {
    let snap = d.client().snapshot(&scope()).ok()?;
    snap.services
        .into_iter()
        .find(|s| s.incarnation.as_ref() == Some(inc))
        .map(|s| s.lifecycle)
}

fn wait_lifecycle(d: &Daemon, inc: &IncarnationId, want: Lifecycle, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if lifecycle_of(d, inc) == Some(want) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    lifecycle_of(d, inc) == Some(want)
}

fn did_not_succeed(r: &Result<Operation, BackendError>) -> bool {
    !matches!(r, Ok(o) if o.is_succeeded())
}

fn stop_keeps_the_charge(tag: &str, fault: fixture::CleanupFault) {
    let f = Fixture::new(tag);
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let (session, inc, pid) = run_service(&d, &f, tag, 10);
    assert!(charged(&f, &inc), "a running service is not charged");
    let c = d.client();

    set_fault(&f, Some(fault));
    let stop = |n| {
        c.submit(&envelope(
            &session,
            n,
            Some(1),
            Some(&inc),
            Mutation::Stop { grace_secs: 1 },
        ))
    };
    let first = stop(20);
    assert!(
        did_not_succeed(&first),
        "a stop with no confirmed cleanup succeeded: {first:?}"
    );
    assert!(
        wait_gone(pid, Duration::from_secs(10)),
        "the service process lives"
    );
    assert_eq!(lifecycle_of(&d, &inc), Some(Lifecycle::Uncertain));
    assert!(
        charged(&f, &inc),
        "the charge was given back with members unproven ({fault:?})"
    );

    // With the fault cleared a second stop confirms the cleanup and frees the charge.
    set_fault(&f, None);
    let second = stop(21).expect("the second stop");
    assert!(second.is_succeeded(), "{second:?}");
    assert_eq!(lifecycle_of(&d, &inc), Some(Lifecycle::Exited));
    assert!(!charged(&f, &inc), "a confirmed stop kept the charge");
    d.kill();
}

#[test]
fn a_stop_whose_kill_fails_keeps_the_charge_and_is_unresolved() {
    stop_keeps_the_charge("cl-stop-kill", fixture::CleanupFault::FailKill);
}

#[test]
fn a_stop_whose_members_survive_keeps_the_charge_and_is_unresolved() {
    stop_keeps_the_charge("cl-stop-keep", fixture::CleanupFault::KeepMembers);
}

fn own_exit_keeps_the_charge(tag: &str, fault: fixture::CleanupFault) {
    let f = Fixture::new(tag);
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let (session, inc, pid) = run_service(&d, &f, tag, 10);
    assert!(charged(&f, &inc), "a running service is not charged");

    // The job ends on its own: nothing the daemon asked for.
    set_fault(&f, Some(fault));
    // SAFETY: the service process this test started through the daemon.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    assert!(
        wait_gone(pid, Duration::from_secs(10)),
        "the service process lives"
    );
    assert!(
        wait_lifecycle(&d, &inc, Lifecycle::Uncertain, Duration::from_secs(15)),
        "the own exit with members unproven is not unresolved: {:?}",
        lifecycle_of(&d, &inc)
    );
    assert!(
        charged(&f, &inc),
        "the charge was given back with members unproven ({fault:?})"
    );

    // With the fault cleared a stop resolves it and frees the charge.
    set_fault(&f, None);
    let stopped = d
        .client()
        .submit(&envelope(
            &session,
            20,
            Some(1),
            Some(&inc),
            Mutation::Stop { grace_secs: 1 },
        ))
        .expect("the stop");
    assert!(stopped.is_succeeded(), "{stopped:?}");
    assert_eq!(lifecycle_of(&d, &inc), Some(Lifecycle::Exited));
    assert!(!charged(&f, &inc), "a confirmed stop kept the charge");
    d.kill();
}

#[test]
fn an_own_exit_whose_kill_fails_keeps_the_charge_and_is_unresolved() {
    own_exit_keeps_the_charge("cl-exit-kill", fixture::CleanupFault::FailKill);
}

#[test]
fn an_own_exit_whose_members_survive_keeps_the_charge_and_is_unresolved() {
    own_exit_keeps_the_charge("cl-exit-keep", fixture::CleanupFault::KeepMembers);
}

/// A remove needs a finished incarnation that still holds a charge. A launch that fails while the
/// kill fails is one: it is `failed`, and its charge stays because its cgroup was not proven empty.
fn remove_keeps_the_charge(tag: &str, fault: fixture::CleanupFault) {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new(tag);
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let c = d.client();
    let session = SessionId::parse(&uuid(1)).unwrap();
    std::fs::create_dir_all(f.job.join(tag)).unwrap();
    let created = c
        .submit(&envelope(
            &session,
            10,
            None,
            None,
            Mutation::Create {
                spec: spec(&f.job, tag, "none", "grant"),
            },
        ))
        .expect("create");
    assert!(created.is_succeeded(), "{created:?}");

    // The run cgroup cannot be made, so the launch fails after admission charged it.
    let root = f.dir.join("host").join("cgroup");
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
    set_fault(&f, Some(fixture::CleanupFault::FailKill));
    let prepared = c.submit(&envelope(&session, 11, Some(1), None, Mutation::Prepare));
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        did_not_succeed(&prepared),
        "the launch did not fail: {prepared:?}"
    );
    let inc = charged_incarnation(&f).expect("a failed launch with an unproven cleanup is charged");
    assert_eq!(lifecycle_of(&d, &inc), Some(Lifecycle::Failed));

    // A member in the incarnation's cgroup, which the fault keeps listed.
    set_fault(&f, Some(fault));
    let mut member = Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn a member");
    let dir = root.join(format!("inc-{inc}"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cgroup.procs"), format!("{}\n", member.id())).unwrap();

    let remove = |n| {
        c.submit(&envelope(
            &session,
            n,
            Some(1),
            Some(&inc),
            Mutation::Remove,
        ))
    };
    let first = remove(12);
    assert!(
        did_not_succeed(&first),
        "a remove with no confirmed cleanup succeeded: {first:?}"
    );
    assert_eq!(lifecycle_of(&d, &inc), Some(Lifecycle::Failed));
    assert!(
        charged(&f, &inc),
        "remove gave the charge back with members unproven ({fault:?})"
    );

    // With the fault cleared the member is killed by cgroup, and remove completes.
    set_fault(&f, None);
    let second = remove(13).expect("the second remove");
    assert!(second.is_succeeded(), "{second:?}");
    assert_eq!(lifecycle_of(&d, &inc), Some(Lifecycle::Removed));
    assert!(!charged(&f, &inc), "a confirmed remove kept the charge");
    let _ = member.kill();
    let _ = member.wait();
    d.kill();
}

#[test]
fn a_remove_whose_kill_fails_keeps_the_charge_and_is_unresolved() {
    remove_keeps_the_charge("cl-rm-kill", fixture::CleanupFault::FailKill);
}

#[test]
fn a_remove_whose_members_survive_keeps_the_charge_and_is_unresolved() {
    remove_keeps_the_charge("cl-rm-keep", fixture::CleanupFault::KeepMembers);
}

// ---- stale requests and wrong PIDs ------------------------------------------

#[test]
fn a_stale_stop_is_refused_and_the_replacement_keeps_running() {
    let f = Fixture::new("stale");
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let (session, first, first_pid) = run_service(&d, &f, "stale", 60);
    let c = d.client();
    c.submit(&envelope(
        &session,
        63,
        Some(1),
        Some(&first),
        Mutation::Stop { grace_secs: 2 },
    ))
    .expect("stop the first incarnation");
    assert!(wait_gone(first_pid, Duration::from_secs(10)));

    // The replacement: a fresh incarnation of the same generation, with a fresh
    // activation. Its identity is its own.
    let prepared = c
        .submit(&envelope(&session, 64, Some(1), None, Mutation::Prepare))
        .expect("prepare the replacement");
    let second =
        IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    assert_ne!(second, first, "an incarnation ID was reused");
    let activated = c
        .submit(&envelope(
            &session,
            65,
            Some(1),
            Some(&second),
            Mutation::Activate,
        ))
        .expect("activate the replacement");
    let second_pid = succeeded(&activated)["pid"].as_u64().unwrap() as u32;

    // The stale stop: a new request ID, naming the incarnation that is gone.
    let stale = c.submit(&envelope(
        &session,
        66,
        Some(1),
        Some(&first),
        Mutation::Stop { grace_secs: 2 },
    ));
    match &stale {
        Err(BackendError::Refused(r)) => {
            assert_eq!(r.field, "incarnation");
            assert_eq!(r.reason, "incarnation-state", "{r}");
        }
        other => panic!("a stale stop was not refused: {other:?}"),
    }
    assert!(
        alive(second_pid),
        "a stale stop reached the replacement's process"
    );
    // `status` names the incarnation the service is running, which is the
    // replacement, not the exited one it shares a generation with.
    let snap = c.snapshot(&scope()).unwrap();
    assert_eq!(snap.services[0].incarnation.as_ref(), Some(&second));
    assert_eq!(snap.services[0].lifecycle, Lifecycle::Running);
    // Clean up through the server, so the test leaves no process behind.
    c.submit(&envelope(
        &session,
        67,
        Some(1),
        Some(&second),
        Mutation::Stop { grace_secs: 2 },
    ))
    .expect("stop the replacement");
    assert!(wait_gone(second_pid, Duration::from_secs(10)));
    drop(c);
    d.kill();
}

/// The journalled PID now names another process. Nothing is signalled: the stop
/// is refused as `identity-mismatch`, and the process that holds the PID is
/// still running.
#[test]
fn a_journalled_pid_that_now_names_another_process_is_never_signalled() {
    let f = Fixture::new("reused");
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let (session, inc, pid) = run_service(&d, &f, "reused", 70);

    // The host now reports that PID as another process: a different start time,
    // and no membership of any incarnation's cgroup. That is what a PID reused
    // after its process exited looks like to the daemon. The real process is
    // untouched.
    fixture::report_as_reused(&f.dir.join("host"), pid).unwrap();
    let c = d.client();
    let stop = c.submit(&envelope(
        &session,
        74,
        Some(1),
        Some(&inc),
        Mutation::Stop { grace_secs: 2 },
    ));
    match &stop {
        Err(BackendError::Refused(r)) => assert_eq!(r.reason, "identity-mismatch", "{r}"),
        other => panic!("a foreign PID was not refused: {other:?}"),
    }
    assert!(
        alive(pid),
        "the daemon signalled a PID it could not prove was its own"
    );
    let _ = inc;
    drop(c);
    d.kill();
    // The daemon refused to end it, correctly, so the test does: it started it.
    // SAFETY: a signal to a PID this test's own fixture launched.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    assert!(wait_gone(pid, Duration::from_secs(10)));
}

// ---- a job whose server died ------------------------------------------------
//
// Feature `fastenv-job-state-after-server-death`. A restart decides about each job once, and then the
// daemon decides again about every job the restart left live: before a request is answered for one
// whose adopted process has exited, and on a timer for an `uncertain` one. The fixture launcher's
// jobs outlive their daemon, so these are the jobs a daemon adopts.

/// Longer than two passes of the daemon's recheck timer.
const PAST_THE_TIMER: Duration = Duration::from_millis(2_500);

/// The one service of the scope, read once.
fn service_now(d: &Daemon) -> ServiceView {
    let mut snap = d.client().snapshot(&scope()).expect("a snapshot");
    assert_eq!(snap.services.len(), 1, "{snap:?}");
    snap.services.remove(0)
}

fn assert_ended_with_a_reason(v: &ServiceView, inc: &IncarnationId) {
    assert_eq!(v.incarnation.as_ref(), Some(inc), "{v:?}");
    assert_eq!(v.lifecycle, Lifecycle::Exited, "{v:?}");
    assert_eq!(v.exit, Some(ExitView::Unobserved), "{v:?}");
    assert_eq!(v.note.as_deref(), Some("the process is gone"), "{v:?}");
}

fn kill_payload(pid: u32) {
    // SAFETY: the service process this test started through the daemon.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    assert!(
        wait_gone(pid, Duration::from_secs(10)),
        "the service process lives"
    );
}

/// The payload died while no server ran. The next server's first answer already says it ended.
#[test]
fn a_job_whose_payload_died_with_its_server_reads_ended_with_a_reason() {
    let f = Fixture::new("died");
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let (_, inc, pid) = run_service(&d, &f, "died", 10);
    d.kill();
    kill_payload(pid);

    let d = f.daemon_token("token2", &[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    assert_ended_with_a_reason(&service_now(&d), &inc);
    assert!(!charged(&f, &inc), "an ended job kept its charge");
    d.kill();
}

/// A job alive across the restart is adopted and reads `Running`, for as long as it runs. When its
/// payload then dies, the very next read says it ended, whatever the timer has done.
#[test]
fn a_job_alive_across_a_restart_is_adopted_and_reads_running_until_its_payload_dies() {
    let f = Fixture::new("adopt");
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let (_, inc, pid) = run_service(&d, &f, "adopt", 10);
    d.kill();

    let d = f.daemon_token("token2", &[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let v = service_now(&d);
    assert_eq!(v.incarnation.as_ref(), Some(&inc), "{v:?}");
    assert_eq!(v.lifecycle, Lifecycle::Running, "{v:?}");
    std::thread::sleep(PAST_THE_TIMER);
    assert_eq!(service_now(&d).lifecycle, Lifecycle::Running);
    assert!(alive(pid), "the daemon ended a job it adopted");
    assert!(charged(&f, &inc), "a running job is not charged");
    // The client connects first, so no time passes between the death and the read.
    let c = d.client();

    kill_payload(pid);
    let snap = c.snapshot(&scope()).expect("a snapshot");
    assert_ended_with_a_reason(&snap.services[0], &inc);
    assert!(!charged(&f, &inc), "an ended job kept its charge");
    drop(c);
    d.kill();
}

/// Activation was in flight when the server died, so the job is `uncertain` and left running. Once
/// its payload dies there is nothing left to resolve, and the timer records the end.
#[test]
fn an_uncertain_recovered_job_whose_payload_dies_is_ended_without_another_restart() {
    let f = Fixture::new("late");
    let d = f.daemon(&[
        ("FASTENV_WIRE_CLIENT_PID", &caller_pid()),
        ("FASTENV_WIRE_CRASH_AT", "before-result"),
        ("FASTENV_WIRE_CRASH_OP", "activate"),
    ]);
    // The reply to `activate` is lost with the daemon.
    std::fs::create_dir_all(f.job.join("late")).unwrap();
    let session = SessionId::parse(&uuid(1)).unwrap();
    let c = d.client();
    let create = Mutation::Create {
        spec: spec(&f.job, "late", "none", "grant"),
    };
    c.submit(&envelope(&session, 10, None, None, create))
        .expect("create");
    let prepared = c
        .submit(&envelope(&session, 11, Some(1), None, Mutation::Prepare))
        .expect("prepare");
    let inc = IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    let pid = succeeded(&prepared)["pid"].as_u64().expect("the held pid") as u32;
    let activate = envelope(&session, 12, Some(1), Some(&inc), Mutation::Activate);
    assert!(c.submit(&activate).expect("a lost reply").is_unknown());
    drop(c);
    assert_eq!(d.wait_for_crash(), wire_server::CRASH_EXIT);

    let d = f.daemon_token("token2", &[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    std::thread::sleep(PAST_THE_TIMER);
    assert_eq!(service_now(&d).lifecycle, Lifecycle::Uncertain);
    assert!(alive(pid), "the daemon ended a job it cannot decide about");

    kill_payload(pid);
    assert!(
        wait_lifecycle(&d, &inc, Lifecycle::Exited, Duration::from_secs(15)),
        "{:?}",
        service_now(&d)
    );
    assert!(!charged(&f, &inc), "an ended job kept its charge");
    d.kill();
}

/// A restart that cannot prove the dead job's cgroup empty holds it `uncertain` and charged. The
/// timer finishes it once the cgroup reads empty, with no further restart.
#[test]
fn a_recovered_job_whose_cgroup_empties_late_is_ended_by_the_timer() {
    let f = Fixture::new("slow");
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let (_, inc, pid) = run_service(&d, &f, "slow", 10);
    d.kill();
    set_fault(&f, Some(fixture::CleanupFault::KeepMembers));
    kill_payload(pid);

    let d = f.daemon_token("token2", &[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let v = service_now(&d);
    assert_eq!(v.lifecycle, Lifecycle::Uncertain, "{v:?}");
    std::thread::sleep(PAST_THE_TIMER);
    assert_eq!(service_now(&d).lifecycle, Lifecycle::Uncertain);
    assert!(
        charged(&f, &inc),
        "an unproven cleanup gave the charge back"
    );

    set_fault(&f, None);
    assert!(
        wait_lifecycle(&d, &inc, Lifecycle::Exited, Duration::from_secs(15)),
        "{:?}",
        service_now(&d)
    );
    assert!(!charged(&f, &inc), "an ended job kept its charge");
    d.kill();
}

/// A `stop` of an adopted job records the job's end itself. Reads and the timer that run while it
/// waits out its cleanup leave the incarnation to it, so its result is the one stored.
#[test]
fn a_stop_of_an_adopted_job_is_not_overtaken_by_a_read_or_the_timer() {
    let f = Fixture::new("claim");
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let (session, inc, pid) = run_service(&d, &f, "claim", 10);
    d.kill();

    let d = f.daemon_token("token2", &[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    set_fault(&f, Some(fixture::CleanupFault::KeepMembers));
    let c = d.client();
    let reader = d.client();
    let stop = envelope(
        &session,
        20,
        Some(1),
        Some(&inc),
        Mutation::Stop { grace_secs: 2 },
    );
    let stopped = std::thread::scope(|s| {
        let stopping = s.spawn(|| c.submit(&stop));
        while !stopping.is_finished() {
            let snap = reader.snapshot(&scope()).expect("a snapshot");
            assert_ne!(snap.services[0].lifecycle, Lifecycle::Exited, "{snap:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
        stopping.join().expect("the stop thread")
    })
    .expect("the stop is answered");
    match &stopped.state {
        OperationState::Failed { reason } => {
            assert!(reason.contains("cleanup-pending"), "{reason}")
        }
        other => panic!("a stop with members unproven: {other:?}"),
    }
    assert!(!alive(pid), "the stop left the process running");

    set_fault(&f, None);
    assert!(
        wait_lifecycle(&d, &inc, Lifecycle::Exited, Duration::from_secs(15)),
        "{:?}",
        service_now(&d)
    );
    assert!(!charged(&f, &inc), "an ended job kept its charge");
    drop((c, reader));
    d.kill();
}

// ---- the edges of a job's end -----------------------------------------------
//
// Feature `fastenv-job-state-edge-cases`.

const GONE_AT_STOP: &str = "the process was already gone when the stop reached it";

/// What was seen when a payload was killed while its `stop` was paused before its `Stopping` record.
struct KilledUnderStop {
    /// A read made after the kill was answered while the stop was still paused.
    answered_while_paused: bool,
    read: ServiceView,
    stopped: Result<Operation, BackendError>,
    last: ServiceView,
    charged: bool,
}

/// Stop a job, kill its payload while the stop is paused as it begins, read it, and let the stop go
/// on. With `adopted`, the job's server was replaced first, so no thread records its own exit.
fn kill_payload_as_its_stop_begins(
    tag: &str,
    adopted: bool,
    defeat: Option<&str>,
) -> KilledUnderStop {
    let f = Fixture::new(tag);
    let pid_of_caller = caller_pid();
    let pause = f.dir.display().to_string();
    let mut env = vec![
        ("FASTENV_WIRE_CLIENT_PID", pid_of_caller.as_str()),
        ("FASTENV_WIRE_STOP_PAUSE", pause.as_str()),
    ];
    if let Some(defeat) = defeat {
        env.push(("FASTENV_WIRE_DEFEAT", defeat));
    }
    let d = f.daemon(&env);
    let (session, inc, pid) = run_service(&d, &f, tag, 10);
    let d = if adopted {
        d.kill();
        f.daemon_token("token2", &env)
    } else {
        d
    };
    let c = d.client();
    let reader = d.client();
    assert_eq!(service_now(&d).lifecycle, Lifecycle::Running);
    let stop = envelope(
        &session,
        20,
        Some(1),
        Some(&inc),
        Mutation::Stop { grace_secs: 2 },
    );
    let (answered_while_paused, read, stopped) = std::thread::scope(|s| {
        let stopping = s.spawn(|| c.submit(&stop));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !f.dir.join("paused").exists() {
            assert!(
                Instant::now() < deadline,
                "the stop never reached its pause"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        kill_payload(pid);
        let reading = s.spawn(|| reader.snapshot(&scope()).expect("a snapshot"));
        std::thread::sleep(Duration::from_millis(1_500));
        let answered_while_paused = reading.is_finished();
        std::fs::write(f.dir.join("resume"), b"1").unwrap();
        let read = reading.join().expect("the read thread").services.remove(0);
        let stopped = stopping.join().expect("the stop thread");
        (answered_while_paused, read, stopped)
    });
    let last = service_now(&d);
    let charged = charged(&f, &inc);
    drop((c, reader));
    d.kill();
    KilledUnderStop {
        answered_while_paused,
        read,
        stopped,
        last,
        charged,
    }
}

fn assert_stop_ended_it(seen: KilledUnderStop) {
    assert_ne!(seen.read.lifecycle, Lifecycle::Running, "{:?}", seen.read);
    assert!(
        !seen.answered_while_paused,
        "a read was answered before the stop recorded anything: {:?}",
        seen.read
    );
    let stopped = seen.stopped.expect("the stop is answered");
    assert!(stopped.is_succeeded(), "{stopped:?}");
    assert_eq!(seen.last.lifecycle, Lifecycle::Exited, "{:?}", seen.last);
    assert_eq!(
        seen.last.exit,
        Some(ExitView::Unobserved),
        "{:?}",
        seen.last
    );
    assert_eq!(
        seen.last.note.as_deref(),
        Some(GONE_AT_STOP),
        "{:?}",
        seen.last
    );
    assert!(!seen.charged, "an ended job kept its charge");
}

/// The daemon launched the job, so a thread of it also watches the job's own exit. The stop that has
/// begun records the end, with the reason, and no read says `running` meanwhile.
#[test]
#[cfg(debug_assertions)]
fn a_payload_killed_as_its_stop_begins_ends_with_a_reason() {
    assert_stop_ended_it(kill_payload_as_its_stop_begins("begin", false, None));
}

/// The same for an adopted job, which the recheck after a restart would otherwise leave to the stop.
#[test]
#[cfg(debug_assertions)]
fn an_adopted_payload_killed_as_its_stop_begins_ends_with_a_reason() {
    assert_stop_ended_it(kill_payload_as_its_stop_begins("beginad", true, None));
}

/// Defeat run. When the stop holds nobody off while it begins, the dead job reads `running`.
#[test]
#[cfg(debug_assertions)]
fn defeat_run_without_the_stop_hold_a_dead_job_reads_running_as_its_stop_begins() {
    let seen = kill_payload_as_its_stop_begins("nohold", true, Some("no-stop-hold"));
    assert!(seen.answered_while_paused);
    assert_eq!(seen.read.lifecycle, Lifecycle::Running, "{:?}", seen.read);
}

/// An adopted job dies while the journal refuses every lifecycle record. `defeat` turns the hold off.
/// Returns the first read after the death, and checks the retry when the hold is on.
fn die_while_the_journal_refuses(tag: &str, defeat: Option<&str>) {
    let f = Fixture::new(tag);
    let pid_of_caller = caller_pid();
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &pid_of_caller)]);
    let (_, inc, pid) = run_service(&d, &f, tag, 10);
    d.kill();
    let refuse = f.dir.join("refuse");
    let refuse_env = refuse.display().to_string();
    let mut env = vec![
        ("FASTENV_WIRE_CLIENT_PID", pid_of_caller.as_str()),
        ("FASTENV_WIRE_REFUSE_LIFECYCLE", refuse_env.as_str()),
    ];
    if let Some(defeat) = defeat {
        env.push(("FASTENV_WIRE_DEFEAT", defeat));
    }
    let d = f.daemon_token("token2", &env);
    assert_eq!(service_now(&d).lifecycle, Lifecycle::Running);
    std::fs::write(&refuse, b"1").unwrap();
    let c = d.client();
    kill_payload(pid);
    let first = c.snapshot(&scope()).expect("a snapshot").services.remove(0);
    if defeat.is_some() {
        assert_eq!(first.lifecycle, Lifecycle::Running, "{first:?}");
        drop(c);
        d.kill();
        return;
    }
    let held = |v: &ServiceView| {
        assert_eq!(v.incarnation.as_ref(), Some(&inc), "{v:?}");
        assert_eq!(v.lifecycle, Lifecycle::Uncertain, "{v:?}");
        assert_eq!(v.exit, None, "{v:?}");
        let note = v.note.as_deref().unwrap_or_default();
        assert!(note.contains("the journal refused the record"), "{v:?}");
        assert!(note.contains("retried"), "{v:?}");
    };
    held(&first);
    std::thread::sleep(PAST_THE_TIMER);
    held(&service_now(&d));
    assert!(charged(&f, &inc), "an unrecorded end gave the charge back");

    // The journal takes records again. The same daemon's retry records the end.
    std::fs::remove_file(&refuse).unwrap();
    assert!(
        wait_lifecycle(&d, &inc, Lifecycle::Exited, Duration::from_secs(15)),
        "{:?}",
        service_now(&d)
    );
    assert_ended_with_a_reason(&service_now(&d), &inc);
    assert!(!charged(&f, &inc), "an ended job kept its charge");
    drop(c);
    d.kill();
    // The end is on disk, not only in the daemon that retried.
    let recorded = f.incarnations();
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].lifecycle, Lifecycle::Exited, "{recorded:?}");
}

#[test]
fn a_refused_recovery_write_leaves_the_job_uncertain_and_is_retried() {
    die_while_the_journal_refuses("refuse", None);
}

/// Defeat run. Without the hold a dead job whose end cannot be recorded reads `running`.
#[test]
#[cfg(debug_assertions)]
fn defeat_run_without_the_unrecorded_hold_a_refused_recovery_write_reads_running() {
    die_while_the_journal_refuses("nounrec", Some("no-unrecorded-hold"));
}

/// Open an event stream just after an adopted job's payload died, with no other request in between
/// and the recheck timer an hour away. Returns whether the stream carries the job's end.
#[cfg(debug_assertions)]
fn stream_opened_after_a_death_carries_the_end(tag: &str, defeat: Option<&str>) -> bool {
    let f = Fixture::new(tag);
    let pid_of_caller = caller_pid();
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &pid_of_caller)]);
    let (_, inc, pid) = run_service(&d, &f, tag, 10);
    d.kill();
    let mut env = vec![
        ("FASTENV_WIRE_CLIENT_PID", pid_of_caller.as_str()),
        ("FASTENV_WIRE_RECHECK_SECS", "3600"),
    ];
    if let Some(defeat) = defeat {
        env.push(("FASTENV_WIRE_DEFEAT", defeat));
    }
    let d = f.daemon_token("token2", &env);
    let c = d
        .client()
        .with_stream_dialer(Arc::new(UnixStreamDialer::new(&d.sock)));
    let before = c.snapshot(&scope()).expect("a snapshot");
    assert_eq!(before.services[0].lifecycle, Lifecycle::Running);

    kill_payload(pid);
    let (events, _) = c
        .event_stream(
            &scope(),
            before.cursor,
            StreamRequest {
                buffer: 16,
                deadline: Duration::from_secs(10),
            },
        )
        .expect("open the event stream");
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut ended = false;
    while !ended && Instant::now() < deadline {
        match events.next(Duration::from_millis(100)) {
            Next::Item(StreamItem::Item(e)) => {
                ended = e.incarnation.as_ref() == Some(&inc)
                    && e.kind == "lifecycle"
                    && e.data["to"] == json!("exited")
                    && e.data["note"] == json!("the process is gone");
            }
            Next::Item(other) => panic!("a gap: {other:?}"),
            Next::Idle => {}
            Next::End(end) => panic!("the stream ended: {end:?}"),
        }
    }
    drop((events, c));
    d.kill();
    ended
}

#[test]
#[cfg(debug_assertions)]
fn opening_an_event_stream_records_the_end_of_a_dead_adopted_job() {
    assert!(stream_opened_after_a_death_carries_the_end("stream", None));
}

/// Defeat run. Without the check at the open, the stream does not carry the end.
#[test]
#[cfg(debug_assertions)]
fn defeat_run_without_the_stream_open_check_the_stream_misses_the_end() {
    assert!(!stream_opened_after_a_death_carries_the_end(
        "nostream",
        Some("no-stream-open-check")
    ));
}

// ---- every refused write of a job's move, and two paused edges --------------
//
// Feature `fastenv-refused-journal-write-marks-job-uncertain`.

/// A running job, with the journal set to refuse every lifecycle record once `refuse` exists.
/// `adopted` replaces the daemon first, so the job is taken over after a restart.
struct Refusing {
    f: Fixture,
    d: Daemon,
    session: SessionId,
    inc: IncarnationId,
    pid: u32,
    refuse: PathBuf,
}

fn refusing_job(tag: &str, adopted: bool, defeat: Option<&str>) -> Refusing {
    let f = Fixture::new(tag);
    let pid_of_caller = caller_pid();
    let refuse = f.dir.join("refuse");
    let refuse_env = refuse.display().to_string();
    let mut env = vec![
        ("FASTENV_WIRE_CLIENT_PID", pid_of_caller.as_str()),
        ("FASTENV_WIRE_REFUSE_LIFECYCLE", refuse_env.as_str()),
    ];
    if let Some(defeat) = defeat {
        env.push(("FASTENV_WIRE_DEFEAT", defeat));
    }
    let mut d = f.daemon(&env);
    let (session, inc, pid) = run_service(&d, &f, tag, 10);
    if adopted {
        d.kill();
        d = f.daemon_token("token2", &env);
    }
    assert_eq!(service_now(&d).lifecycle, Lifecycle::Running);
    Refusing {
        f,
        d,
        session,
        inc,
        pid,
        refuse,
    }
}

fn assert_held_uncertain(v: &ServiceView, inc: &IncarnationId) {
    assert_eq!(v.incarnation.as_ref(), Some(inc), "{v:?}");
    assert_eq!(v.lifecycle, Lifecycle::Uncertain, "{v:?}");
    let note = v.note.as_deref().unwrap_or_default();
    assert!(note.contains("the journal refused the record"), "{v:?}");
    assert!(note.contains("retried"), "{v:?}");
}

/// A launched job's payload dies while the journal refuses every lifecycle record. The thread that
/// watches the job cannot record its exit, so the job reads `Uncertain` and keeps its charge. It
/// reads `Uncertain` for as long as the refusal lasts, and the timer records the end once it lifts.
#[test]
#[cfg(debug_assertions)]
fn a_refused_write_of_a_jobs_own_exit_leaves_it_uncertain_and_is_retried() {
    let r = refusing_job("ownexit", false, None);
    std::fs::write(&r.refuse, b"1").unwrap();
    kill_payload(r.pid);
    // The exit is seen by the daemon's own thread. Until then the job reads running.
    let deadline = Instant::now() + Duration::from_secs(15);
    while lifecycle_of(&r.d, &r.inc) == Some(Lifecycle::Running) {
        assert!(Instant::now() < deadline, "the exit was never seen");
        std::thread::sleep(Duration::from_millis(20));
    }
    let until = Instant::now() + PAST_THE_TIMER;
    while Instant::now() < until {
        assert_held_uncertain(&service_now(&r.d), &r.inc);
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        charged(&r.f, &r.inc),
        "an unrecorded end gave the charge back"
    );

    std::fs::remove_file(&r.refuse).unwrap();
    assert!(
        wait_lifecycle(&r.d, &r.inc, Lifecycle::Exited, Duration::from_secs(15)),
        "{:?}",
        service_now(&r.d)
    );
    assert!(!charged(&r.f, &r.inc), "an ended job kept its charge");
    r.d.kill();
    let recorded = r.f.incarnations();
    assert_eq!(recorded[0].lifecycle, Lifecycle::Exited, "{recorded:?}");
}

/// Defeat run. Without the hold in the journal a launched job whose exit could not be saved reads
/// `running` for good.
#[test]
#[cfg(debug_assertions)]
fn defeat_run_without_the_journal_hold_a_refused_own_exit_reads_running() {
    let r = refusing_job("ownnohold", false, Some("no-refused-write-hold"));
    std::fs::write(&r.refuse, b"1").unwrap();
    kill_payload(r.pid);
    std::thread::sleep(PAST_THE_TIMER);
    let v = service_now(&r.d);
    assert_eq!(v.lifecycle, Lifecycle::Running, "{v:?}");
    r.d.kill();
}

/// A `stop` of a job taken over after a restart, while the journal refuses every lifecycle record.
/// The stop fails. The job reads `Uncertain`, never `running`, until a stop is recorded.
#[test]
#[cfg(debug_assertions)]
fn a_refused_stop_write_after_a_takeover_leaves_the_job_uncertain() {
    let r = refusing_job("stopref", true, None);
    std::fs::write(&r.refuse, b"1").unwrap();
    let c = r.d.client();
    let stop = |n: u64| {
        envelope(
            &r.session,
            n,
            Some(1),
            Some(&r.inc),
            Mutation::Stop { grace_secs: 2 },
        )
    };
    let refused = c.submit(&stop(20));
    assert!(did_not_succeed(&refused), "{refused:?}");
    assert_held_uncertain(&service_now(&r.d), &r.inc);
    // The timer finds the process alive and leaves the hold alone.
    std::thread::sleep(PAST_THE_TIMER);
    assert_held_uncertain(&service_now(&r.d), &r.inc);
    assert!(alive(r.pid), "a refused stop signalled the job");
    assert!(charged(&r.f, &r.inc));

    std::fs::remove_file(&r.refuse).unwrap();
    let stopped = c.submit(&stop(21)).expect("the stop is answered");
    assert!(stopped.is_succeeded(), "{stopped:?}");
    assert_eq!(service_now(&r.d).lifecycle, Lifecycle::Exited);
    assert!(!charged(&r.f, &r.inc), "an ended job kept its charge");
    drop(c);
    r.d.kill();
}

/// Defeat run. Without the hold in the journal the job whose stop could not be saved reads `running`.
#[test]
#[cfg(debug_assertions)]
fn defeat_run_without_the_journal_hold_a_refused_stop_reads_running() {
    let r = refusing_job("stopnohold", true, Some("no-refused-write-hold"));
    std::fs::write(&r.refuse, b"1").unwrap();
    let c = r.d.client();
    let refused = c.submit(&envelope(
        &r.session,
        20,
        Some(1),
        Some(&r.inc),
        Mutation::Stop { grace_secs: 2 },
    ));
    assert!(did_not_succeed(&refused), "{refused:?}");
    let v = service_now(&r.d);
    assert_eq!(v.lifecycle, Lifecycle::Running, "{v:?}");
    drop(c);
    r.d.kill();
}

/// Open an event stream while an adopted job's stop is paused before it records `Stopping` and its
/// payload is dead. Returns whether the open was answered during the pause, and the events the
/// stream carried for the job once the stop went on.
#[cfg(debug_assertions)]
fn stream_opened_during_a_paused_stop(
    tag: &str,
    defeat: Option<&str>,
) -> (bool, Vec<(String, Value)>) {
    let f = Fixture::new(tag);
    let pid_of_caller = caller_pid();
    let pause = f.dir.display().to_string();
    let mut env = vec![
        ("FASTENV_WIRE_CLIENT_PID", pid_of_caller.as_str()),
        ("FASTENV_WIRE_STOP_PAUSE", pause.as_str()),
        ("FASTENV_WIRE_RECHECK_SECS", "3600"),
    ];
    if let Some(defeat) = defeat {
        env.push(("FASTENV_WIRE_DEFEAT", defeat));
    }
    let d = f.daemon(&env);
    let (session, inc, pid) = run_service(&d, &f, tag, 10);
    d.kill();
    let d = f.daemon_token("token2", &env);
    let c = d.client();
    let opener = d
        .client()
        .with_stream_dialer(Arc::new(UnixStreamDialer::new(&d.sock)));
    let before = c.snapshot(&scope()).expect("a snapshot");
    assert_eq!(before.services[0].lifecycle, Lifecycle::Running);
    let stop = envelope(
        &session,
        20,
        Some(1),
        Some(&inc),
        Mutation::Stop { grace_secs: 2 },
    );
    let (answered_while_paused, seen) = std::thread::scope(|s| {
        let stopping = s.spawn(|| c.submit(&stop));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !f.dir.join("paused").exists() {
            assert!(
                Instant::now() < deadline,
                "the stop never reached its pause"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        kill_payload(pid);
        let opening = s.spawn(|| {
            opener
                .event_stream(
                    &scope(),
                    before.cursor,
                    StreamRequest {
                        buffer: 16,
                        deadline: Duration::from_secs(10),
                    },
                )
                .expect("open the event stream")
        });
        std::thread::sleep(Duration::from_millis(1_500));
        let answered_while_paused = opening.is_finished();
        std::fs::write(f.dir.join("resume"), b"1").unwrap();
        let (events, _) = opening.join().expect("the open thread");
        let mut seen = Vec::new();
        let until = Instant::now() + Duration::from_secs(8);
        while Instant::now() < until && !seen.iter().any(|(to, _): &(String, Value)| to == "exited")
        {
            match events.next(Duration::from_millis(100)) {
                Next::Item(StreamItem::Item(e)) => {
                    if e.incarnation.as_ref() == Some(&inc) && e.kind == "lifecycle" {
                        let to = e.data["to"].as_str().unwrap_or_default().to_owned();
                        seen.push((to, e.data.clone()));
                    }
                }
                Next::Item(other) => panic!("a gap: {other:?}"),
                Next::Idle => {}
                Next::End(end) => panic!("the stream ended: {end:?}"),
            }
        }
        stopping
            .join()
            .expect("the stop thread")
            .expect("the stop is answered");
        (answered_while_paused, seen)
    });
    drop((c, opener));
    d.kill();
    (answered_while_paused, seen)
}

/// The open waits for the stop that is beginning, so it never answers while the dead job could
/// read `running`, and the stream carries the end the stop records, with its reason.
#[test]
#[cfg(debug_assertions)]
fn an_event_stream_opened_during_a_paused_stop_reports_the_true_state() {
    let (answered_while_paused, seen) = stream_opened_during_a_paused_stop("streampause", None);
    assert!(!answered_while_paused, "the open answered during the pause");
    assert!(
        seen.iter().all(|(to, _)| to != "running"),
        "the stream said running: {seen:?}"
    );
    let ended = seen.iter().find(|(to, _)| to == "exited").expect("the end");
    assert_eq!(ended.1["note"], json!(GONE_AT_STOP), "{ended:?}");
}

/// Defeat run. When the stop holds nobody off, the open is answered during the pause.
#[test]
#[cfg(debug_assertions)]
fn defeat_run_without_the_stop_hold_a_stream_opens_during_a_paused_stop() {
    let (answered_while_paused, _) =
        stream_opened_during_a_paused_stop("streamnohold", Some("no-stop-hold"));
    assert!(answered_while_paused);
}

/// An adopted job's payload died. One read records its end and is paused before it gives back what
/// the job held. A second read waits behind it, so it never answers `exited` while the charge is
/// still held. Returns whether the second read answered during the pause, and whether the charge
/// was still held when it did.
#[cfg(debug_assertions)]
fn read_during_the_release(tag: &str, defeat: Option<&str>) -> (bool, bool) {
    let f = Fixture::new(tag);
    let pid_of_caller = caller_pid();
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &pid_of_caller)]);
    let (_, inc, pid) = run_service(&d, &f, tag, 10);
    d.kill();
    let pause = f.dir.join("release");
    std::fs::create_dir_all(&pause).unwrap();
    let pause_env = pause.display().to_string();
    let mut env = vec![
        ("FASTENV_WIRE_CLIENT_PID", pid_of_caller.as_str()),
        ("FASTENV_WIRE_RELEASE_PAUSE", pause_env.as_str()),
        ("FASTENV_WIRE_RECHECK_SECS", "3600"),
    ];
    if let Some(defeat) = defeat {
        env.push(("FASTENV_WIRE_DEFEAT", defeat));
    }
    let d = f.daemon_token("token2", &env);
    assert_eq!(service_now(&d).lifecycle, Lifecycle::Running);
    kill_payload(pid);
    let (first, second) = (d.client(), d.client());
    let out = std::thread::scope(|s| {
        let recording = s.spawn(|| first.snapshot(&scope()).expect("a snapshot"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !pause.join("paused").exists() {
            assert!(Instant::now() < deadline, "the end was never recorded");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(charged(&f, &inc), "the charge went back before the pause");
        let reading = s.spawn(|| second.snapshot(&scope()).expect("a snapshot"));
        std::thread::sleep(Duration::from_millis(1_500));
        let answered = reading.is_finished();
        let held = charged(&f, &inc);
        std::fs::write(pause.join("resume"), b"1").unwrap();
        let read = reading.join().expect("the second read").services.remove(0);
        assert_eq!(read.lifecycle, Lifecycle::Exited, "{read:?}");
        recording.join().expect("the first read");
        (answered, held)
    });
    assert!(!charged(&f, &inc), "an ended job kept its charge");
    drop((first, second));
    d.kill();
    out
}

#[test]
#[cfg(debug_assertions)]
fn a_read_of_an_end_waits_for_the_release_that_follows_it() {
    let (answered_while_paused, _) = read_during_the_release("relwait", None);
    assert!(
        !answered_while_paused,
        "a read answered between the end and the release"
    );
}

/// Defeat run. When the release happens outside the job's gate the second read is answered
/// `exited` while the charge is still held.
#[test]
#[cfg(debug_assertions)]
fn defeat_run_with_the_release_outside_the_gate_a_read_sees_the_end_before_the_release() {
    let (answered_while_paused, charge_held) =
        read_during_the_release("reloutside", Some("release-outside-gate"));
    assert!(answered_while_paused);
    assert!(charge_held, "the charge was already back");
}

// ---- defeat runs ------------------------------------------------------------

/// Defeat run. With the later decision removed, a job adopted at restart whose payload then dies
/// still reads `Running`, so the check is load-bearing.
#[test]
#[cfg(debug_assertions)]
fn defeat_run_without_the_recheck_an_adopted_job_reads_running_after_its_payload_died() {
    let f = Fixture::new("norecheck");
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let (_, _, pid) = run_service(&d, &f, "norecheck", 10);
    d.kill();
    let d = f.daemon_token(
        "token2",
        &[
            ("FASTENV_WIRE_CLIENT_PID", &caller_pid()),
            ("FASTENV_WIRE_DEFEAT", "no-recheck-after-restart"),
        ],
    );
    assert_eq!(service_now(&d).lifecycle, Lifecycle::Running);
    kill_payload(pid);
    std::thread::sleep(PAST_THE_TIMER);
    assert_eq!(
        service_now(&d).lifecycle,
        Lifecycle::Running,
        "the defeat run: without the recheck nothing records the end"
    );
    d.kill();
}

/// How many times one request ID launched a job, with durable request
/// verification on and off. The sequence is the one the contract is about: a
/// daemon dies at the launch boundary, so nothing is live, and the caller
/// retries the same request ID.
fn launches_for_one_retried_request(tag: &str, defeat: Option<&str>) -> usize {
    let f = Fixture::new(tag);
    std::fs::create_dir_all(f.job.join(tag)).unwrap();
    let session = SessionId::parse(&uuid(1)).unwrap();
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let c = d.client();
    c.submit(&envelope(
        &session,
        80,
        None,
        None,
        Mutation::Create {
            spec: spec(&f.job, tag, "none", "grant"),
        },
    ))
    .expect("create");
    drop(c);
    d.kill();

    let prepare = envelope(&session, 81, Some(1), None, Mutation::Prepare);
    let d = f.daemon_token(
        "token2",
        &[
            ("FASTENV_WIRE_CLIENT_PID", &caller_pid()),
            ("FASTENV_WIRE_CRASH_AT", "after-launch"),
            ("FASTENV_WIRE_CRASH_OP", "prepare"),
        ],
    );
    let c = d.client();
    let lost = c.submit(&prepare).expect("the reply is lost");
    assert!(lost.is_unknown(), "{lost:?}");
    drop(c);
    assert_eq!(d.wait_for_crash(), wire_server::CRASH_EXIT);

    let mut extra = vec![("FASTENV_WIRE_CLIENT_PID", caller_pid())];
    if let Some(def) = defeat {
        extra.push(("FASTENV_WIRE_DEFEAT", def.to_owned()));
    }
    let extra: Vec<(&str, &str)> = extra.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let d = f.daemon_token("token3", &extra);
    let c = d.client();
    let _ = c.submit(&prepare);
    drop(c);
    d.kill();
    // Every incarnation the journal holds for this one request ID. The first
    // attempt's is one; a second is a duplicate launch.
    f.incarnations().len()
}

/// Defeat run. With durable request verification removed, the server does not
/// consult the stored record for a request ID it has already seen, so the
/// caller's retry after a lost reply launches a second job for one request.
/// With it on, the retry is answered from the record and launches nothing.
#[test]
#[cfg(debug_assertions)]
fn defeat_run_without_durable_request_verification_one_request_launches_twice() {
    assert_eq!(
        launches_for_one_retried_request("ddr-on", None),
        1,
        "with durable request verification on, one request ID launches once"
    );
    assert_eq!(
        launches_for_one_retried_request("ddr-off", Some("no-durable-request")),
        2,
        "the defeat run: with it off the retry duplicates the launch, so the \
         check is load-bearing"
    );
}

/// Whether a stale stop ended the replacement, with incarnation verification on
/// and off.
fn stale_stop_hits_the_replacement(tag: &str, defeat: Option<&str>) -> bool {
    let f = Fixture::new(tag);
    let mut extra = vec![("FASTENV_WIRE_CLIENT_PID", caller_pid())];
    if let Some(def) = defeat {
        extra.push(("FASTENV_WIRE_DEFEAT", def.to_owned()));
    }
    let extra: Vec<(&str, &str)> = extra.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let d = f.daemon(&extra);
    let (session, first, first_pid) = run_service(&d, &f, tag, 90);
    let c = d.client();
    c.submit(&envelope(
        &session,
        93,
        Some(1),
        Some(&first),
        Mutation::Stop { grace_secs: 2 },
    ))
    .expect("stop the first incarnation");
    assert!(wait_gone(first_pid, Duration::from_secs(10)));
    let prepared = c
        .submit(&envelope(&session, 94, Some(1), None, Mutation::Prepare))
        .expect("prepare the replacement");
    let second =
        IncarnationId::parse(succeeded(&prepared)["incarnation"].as_str().unwrap()).unwrap();
    let activated = c
        .submit(&envelope(
            &session,
            95,
            Some(1),
            Some(&second),
            Mutation::Activate,
        ))
        .expect("activate the replacement");
    let second_pid = succeeded(&activated)["pid"].as_u64().unwrap() as u32;
    // The stale stop names the incarnation that is already gone.
    let _ = c.submit(&envelope(
        &session,
        96,
        Some(1),
        Some(&first),
        Mutation::Stop { grace_secs: 2 },
    ));
    let hit = wait_gone(second_pid, Duration::from_secs(5));
    drop(c);
    d.kill();
    // SAFETY: the test owns this process; it is the service it started.
    unsafe { libc::kill(second_pid as i32, libc::SIGKILL) };
    hit
}

/// Defeat run. With incarnation verification removed, a stop that names an
/// incarnation that has already exited resolves to whatever the service runs
/// now, and ends the replacement. With it on, the stale stop is refused and the
/// replacement keeps running.
#[test]
#[cfg(debug_assertions)]
fn defeat_run_without_incarnation_verification_a_stale_stop_kills_the_replacement() {
    assert!(
        !stale_stop_hits_the_replacement("inc-on", None),
        "with incarnation verification on, a stale stop must not reach the replacement"
    );
    assert!(
        stale_stop_hits_the_replacement("inc-off", Some("no-incarnation-verification")),
        "the defeat run: with it off the stale stop ends the replacement, so the \
         check is load-bearing"
    );
}

// ---- an ended job holds no descriptor in the daemon ---------------------------
//
// Feature `fastenv-serve-releases-job-pipes`. On a long-running server a job
// that exited or was stopped kept its launcher status pipe until a `remove`
// that the scheduler never sent, so the daemon ran out of descriptors. These
// tests count the pipe and socket entries of the daemon process itself.

/// How far the daemon's count may sit above its baseline and still be "back".
const DESCRIPTOR_SLACK: usize = 2;
/// How many jobs each half of the long-running test runs.
const LONG_RUN_JOBS: usize = 200;

/// The pipe and socket entries of `/proc/<pid>/fd`.
fn pipes_and_sockets(pid: u32) -> (usize, usize) {
    let mut pipes = 0;
    let mut sockets = 0;
    let dir = std::fs::read_dir(format!("/proc/{pid}/fd")).expect("read the daemon's fds");
    for e in dir.filter_map(Result::ok) {
        let Ok(target) = std::fs::read_link(e.path()) else {
            continue;
        };
        let t = target.to_string_lossy();
        if t.starts_with("pipe:") {
            pipes += 1;
        } else if t.starts_with("socket:") {
            sockets += 1;
        }
    }
    (pipes, sockets)
}

fn within_slack(now: (usize, usize), base: (usize, usize)) -> bool {
    now.0 <= base.0 + DESCRIPTOR_SLACK && now.1 <= base.1 + DESCRIPTOR_SLACK
}

/// Wait, bounded, for the daemon's count to come back to `base`, and return the
/// count it reads then. A connection the daemon has not yet seen close may hold
/// a socket for a moment, so the read is retried rather than taken once.
fn settled_count(pid: u32, base: (usize, usize)) -> (usize, usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let now = pipes_and_sockets(pid);
        if within_slack(now, base) || Instant::now() >= deadline {
            return now;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The daemon's count before the first job, once the connection that created
/// the service has closed.
fn baseline(pid: u32) -> (usize, usize) {
    std::thread::sleep(Duration::from_millis(300));
    pipes_and_sockets(pid)
}

/// The one service of these tests: a shell that exits 0 at once, or, while
/// `<job>/<mode>/linger` exists, execs a long sleep. `wall_clock_secs` zero is
/// an untimed service.
fn switch_spec(job_dir: &Path, mode: &str, wall_clock_secs: u64) -> ServiceSpec {
    let dir = job_dir.join(mode);
    let mut s = spec(job_dir, mode, "none", "grant");
    s.command = vec![
        "/bin/sh".into(),
        "-c".into(),
        format!(
            "echo ran >> {d}/ran; if [ -e {d}/linger ]; then exec sleep 300; fi; exit 0",
            d = dir.display()
        ),
    ];
    s.limits.wall_clock_secs = Some(wall_clock_secs);
    s
}

/// A request ID no other request of this test process has used.
fn fresh_request() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(1 << 32);
    N.fetch_add(1, Ordering::SeqCst)
}

fn create_switch(d: &Daemon, f: &Fixture, mode: &str, wall_clock_secs: u64) -> SessionId {
    std::fs::create_dir_all(f.job.join(mode)).unwrap();
    let session = SessionId::parse(&uuid(1)).unwrap();
    let created = d
        .client()
        .submit(&envelope(
            &session,
            fresh_request(),
            None,
            None,
            Mutation::Create {
                spec: switch_spec(&f.job, mode, wall_clock_secs),
            },
        ))
        .expect("create");
    assert_eq!(succeeded(&created)["generation"], json!(1));
    session
}

/// Prepare the next incarnation of generation 1: its id and held pid, or the answer.
fn prepare_next(d: &Daemon, session: &SessionId) -> Result<(IncarnationId, u32), BackendError> {
    let op = d.client().submit(&envelope(
        session,
        fresh_request(),
        Some(1),
        None,
        Mutation::Prepare,
    ))?;
    match &op.state {
        OperationState::Succeeded { result } => Ok((
            IncarnationId::parse(result["incarnation"].as_str().unwrap()).unwrap(),
            result["pid"].as_u64().unwrap() as u32,
        )),
        other => panic!("prepare neither succeeded nor was refused: {other:?}"),
    }
}

fn activate_inc(
    d: &Daemon,
    session: &SessionId,
    inc: &IncarnationId,
) -> Result<Operation, BackendError> {
    d.client().submit(&envelope(
        session,
        fresh_request(),
        Some(1),
        Some(inc),
        Mutation::Activate,
    ))
}

fn stop_inc(d: &Daemon, session: &SessionId, inc: &IncarnationId) {
    let stopped = d
        .client()
        .submit(&envelope(
            session,
            fresh_request(),
            Some(1),
            Some(inc),
            Mutation::Stop { grace_secs: 0 },
        ))
        .expect("stop");
    assert!(stopped.is_succeeded(), "{stopped:?}");
}

/// What one long run read from the daemon: before the first job, after the jobs
/// that ended on their own, and after the jobs that were stopped.
struct LongRun {
    base: (usize, usize),
    after_exits: (usize, usize),
    after_stops: (usize, usize),
}

/// Run `jobs` jobs to their own exit, then `jobs` jobs ended by `stop`, all on
/// one daemon process and with no `remove`, and read its descriptors.
fn long_run(tag: &str, defeat: Option<&str>, jobs: usize) -> LongRun {
    let f = Fixture::new(tag);
    let client_pid = caller_pid();
    // Hundreds of jobs on a loaded host can outlast the default 15 minute token.
    let ttl = fastenv::socket_grant::MAX_TTL_MS.to_string();
    let mut env = vec![
        ("FASTENV_WIRE_CLIENT_PID", client_pid.as_str()),
        ("FASTENV_WIRE_TOKEN_TTL_MS", ttl.as_str()),
    ];
    if let Some(name) = defeat {
        env.push(("FASTENV_WIRE_DEFEAT", name));
    }
    let d = f.daemon(&env);
    let pid = d.child.id();
    let session = create_switch(&d, &f, tag, 0);
    let base = baseline(pid);

    for _ in 0..jobs {
        let (inc, _) = prepare_next(&d, &session).expect("prepare");
        let activated = activate_inc(&d, &session, &inc).expect("activate");
        assert!(activated.is_succeeded(), "{activated:?}");
        assert!(
            wait_lifecycle(&d, &inc, Lifecycle::Exited, Duration::from_secs(15)),
            "the job's own exit was not recorded: {:?}",
            lifecycle_of(&d, &inc)
        );
    }
    let after_exits = settled_count(pid, base);

    std::fs::write(f.job.join(tag).join("linger"), b"1").unwrap();
    for _ in 0..jobs {
        let (inc, _) = prepare_next(&d, &session).expect("prepare");
        let activated = activate_inc(&d, &session, &inc).expect("activate");
        let job_pid = succeeded(&activated)["pid"].as_u64().unwrap() as u32;
        stop_inc(&d, &session, &inc);
        assert!(wait_gone(job_pid, Duration::from_secs(10)), "the job lives");
        assert_eq!(lifecycle_of(&d, &inc), Some(Lifecycle::Exited));
    }
    let after_stops = settled_count(pid, base);
    d.kill();
    LongRun {
        base,
        after_exits,
        after_stops,
    }
}

/// A daemon that runs many short jobs, none of them removed, holds no more pipes
/// or sockets at the end than before the first one: every job's own exit and
/// every `stop` gives back what the daemon opened for it.
#[test]
fn a_long_running_server_frees_every_ended_jobs_descriptors() {
    let r = long_run("fds", None, LONG_RUN_JOBS);
    assert!(
        within_slack(r.after_exits, r.base),
        "after {LONG_RUN_JOBS} own exits with no remove the daemon holds (pipes, sockets) {:?}, \
         against {:?} before the first job",
        r.after_exits,
        r.base
    );
    assert!(
        within_slack(r.after_stops, r.base),
        "after {LONG_RUN_JOBS} stops with no remove the daemon holds (pipes, sockets) {:?}, \
         against {:?} before the first job",
        r.after_stops,
        r.base
    );
}

/// Defeat run. With an ended job's descriptors kept until `remove`, the same run
/// leaves the daemon one pipe per job it ever ran, so the test above fails.
#[test]
#[cfg(debug_assertions)]
fn defeat_run_keeping_job_descriptors_until_remove_the_daemon_leaks_one_pipe_per_job() {
    const JOBS: usize = 20;
    let r = long_run("fds-off", Some("keep-job-descriptors-until-remove"), JOBS);
    assert!(
        r.after_exits.0 >= r.base.0 + JOBS,
        "the defeat run: {JOBS} own exits should leave at least {JOBS} pipes behind, \
         read {:?} against {:?}",
        r.after_exits,
        r.base
    );
    assert!(
        r.after_stops.0 >= r.after_exits.0 + JOBS,
        "the defeat run: {JOBS} stops should leave at least {JOBS} more pipes behind, \
         read {:?} against {:?}",
        r.after_stops,
        r.after_exits
    );
    assert!(
        !within_slack(r.after_exits, r.base) && !within_slack(r.after_stops, r.base),
        "the defeat run must fail the long-running test's assertions"
    );
}

/// The domain watchdog, for the failed `prepare` and `activate` cases. Not a
/// test: it runs only when a test starts this binary again with
/// FASTENV_WIRE_WATCHDOG=1, and it never returns.
#[test]
fn wire_lifecycle_watchdog_helper() {
    if std::env::var("FASTENV_WIRE_WATCHDOG").as_deref() != Ok("1") {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("FASTENV_WIRE_DIR").unwrap());
    let report_path = PathBuf::from(std::env::var_os("FASTENV_WIRE_REPORT").unwrap());
    // SAFETY: getuid cannot fail.
    assert_ne!(unsafe { libc::getuid() }, 0, "the watchdog is rootless");
    let host = fixture::Host::new(&dir.join("host")).expect("the fixture host");
    let boot = host_boot_id().expect("boot id");
    let settings = fastenv::watchdog::Settings {
        pause_acknowledgment: std::env::var("FASTENV_WIRE_PAUSE_ACK").as_deref() == Ok("1"),
        ..fastenv::watchdog::Settings::default()
    };
    let report = |line: String| {
        let tmp = report_path.with_extension("tmp");
        std::fs::write(&tmp, &line).unwrap();
        std::fs::rename(&tmp, &report_path).unwrap();
    };
    let dog = match fastenv::watchdog::Supervisor::open(
        &dir.join("state").join(fastenv::watchdog::DIR),
        &boot,
        Box::new(host.probe()),
        Arc::new(fastenv::journal::SystemClock),
        settings,
    ) {
        Ok(d) => d,
        Err(e) => {
            report(format!("error {e}"));
            std::process::exit(3);
        }
    };
    report(format!("epoch {}", dog.epoch()));
    dog.run();
}

/// A domain watchdog this test started; killed when dropped.
struct Dog(Child);

impl Drop for Dog {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start the domain watchdog over `f`'s state and wait until it holds the domain.
fn start_watchdog(f: &Fixture, name: &str, pause_ack: bool) -> Dog {
    let report = f.dir.join(format!("wd-{name}"));
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "wire_lifecycle_watchdog_helper",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("FASTENV_WIRE_WATCHDOG", "1")
    .env("FASTENV_WIRE_DIR", &f.dir)
    .env("FASTENV_WIRE_REPORT", &report)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    if pause_ack {
        cmd.env("FASTENV_WIRE_PAUSE_ACK", "1");
    }
    let dog = Dog(cmd.spawn().expect("spawn the watchdog"));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(t) = std::fs::read_to_string(&report) {
            assert!(
                t.starts_with("epoch "),
                "the watchdog did not take the domain: {t}"
            );
            return dog;
        }
        assert!(Instant::now() < deadline, "the watchdog never reported");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// How old the watchdog's heartbeat may be before the daemon reads it as gone.
/// Generous, so a loaded host does not read a live watchdog as gone.
const WIRE_WATCHDOG_STALE_MS: u64 = 5_000;

/// What the failed-step test read: the baseline, then the count after each case.
struct FailedSteps {
    base: (usize, usize),
    after_unacknowledged_prepare: (usize, usize),
    after_gone_activate: (usize, usize),
    after_refused_activate_and_stop: (usize, usize),
}

fn failed_steps(tag: &str) -> FailedSteps {
    let f = Fixture::new(tag);
    // The first watchdog holds the domain and acknowledges nothing.
    let silent = start_watchdog(&f, "silent", true);
    let client_pid = caller_pid();
    let stale = WIRE_WATCHDOG_STALE_MS.to_string();
    let d = f.daemon(&[
        ("FASTENV_WIRE_CLIENT_PID", client_pid.as_str()),
        ("FASTENV_WIRE_WATCHDOG_STALE_MS", stale.as_str()),
        ("FASTENV_WIRE_DEADLINE_ACK_MS", "1000"),
    ]);
    let pid = d.child.id();
    // A timed service, so `prepare` and `activate` each need the watchdog.
    let session = create_switch(&d, &f, tag, 3_600);
    let base = baseline(pid);

    // A prepare refused after the launcher held the job: the deadline is never
    // acknowledged, so the held job is abandoned.
    match prepare_next(&d, &session) {
        Err(BackendError::Refused(r)) => assert!(
            r.reason.starts_with("deadline-not-acknowledged"),
            "the prepare was refused for another reason: {r:?}"
        ),
        other => panic!("an unacknowledged deadline must refuse the prepare: {other:?}"),
    }
    assert!(
        f.reserved_cgroups().is_empty(),
        "the abandoned job left a cgroup: {:?}",
        f.reserved_cgroups()
    );
    let after_unacknowledged_prepare = settled_count(pid, base);
    drop(silent);

    // A watchdog that acknowledges takes the domain.
    let dog = start_watchdog(&f, "acking", false);

    // An activate that fails because the held job is gone: it was killed at its barrier.
    let (inc, held_pid) = prepare_next(&d, &session).expect("prepare under a live watchdog");
    // SAFETY: the held job this test prepared through the daemon.
    unsafe { libc::kill(held_pid as i32, libc::SIGKILL) };
    assert!(
        wait_gone(held_pid, Duration::from_secs(10)),
        "the held job lives"
    );
    let failed = activate_inc(&d, &session, &inc);
    assert!(did_not_succeed(&failed), "{failed:?}");
    assert_eq!(lifecycle_of(&d, &inc), Some(Lifecycle::Exited));
    let after_gone_activate = settled_count(pid, base);

    // An activate refused because the deadline's acknowledgment is no longer live:
    // the watchdog that gave it is gone. The job stays held, as the contract says,
    // and a stop with no remove gives back its descriptors.
    let (inc, held_pid) = prepare_next(&d, &session).expect("prepare under a live watchdog");
    drop(dog);
    std::thread::sleep(Duration::from_millis(WIRE_WATCHDOG_STALE_MS + 1_500));
    match activate_inc(&d, &session, &inc) {
        Err(BackendError::Refused(r)) => assert_eq!(
            r.missing_capability.as_deref(),
            Some("deadline"),
            "the activate was refused for another reason: {r:?}"
        ),
        other => panic!("an activate with no live acknowledgment must be refused: {other:?}"),
    }
    assert!(alive(held_pid), "a refused activate leaves the job held");
    assert_eq!(f.ran_lines(tag), 0, "a refused activate ran image code");
    stop_inc(&d, &session, &inc);
    assert!(
        wait_gone(held_pid, Duration::from_secs(10)),
        "the held job lives"
    );
    let after_refused_activate_and_stop = settled_count(pid, base);
    d.kill();
    FailedSteps {
        base,
        after_unacknowledged_prepare,
        after_gone_activate,
        after_refused_activate_and_stop,
    }
}

/// A prepare refused after the launcher held the job, an activate that fails
/// because the held job is gone, and an activate refused for its deadline then
/// stopped, each leave the daemon's pipes and sockets at their baseline, with
/// no `remove`.
#[test]
fn a_failed_prepare_or_activate_frees_its_descriptors() {
    let r = failed_steps("fds-fail");
    for (what, now) in [
        (
            "a prepare refused after hold",
            r.after_unacknowledged_prepare,
        ),
        ("an activate whose held job is gone", r.after_gone_activate),
        (
            "an activate refused for its deadline, then stopped",
            r.after_refused_activate_and_stop,
        ),
    ] {
        assert!(
            within_slack(now, r.base),
            "after {what} the daemon holds (pipes, sockets) {now:?}, against {:?} before it",
            r.base
        );
    }
}

/// `remove` of a job whose descriptors were already given back at its end
/// succeeds, and the incarnation reads removed.
#[test]
fn remove_after_the_descriptors_were_released_succeeds() {
    let f = Fixture::new("fds-rm");
    let d = f.daemon(&[("FASTENV_WIRE_CLIENT_PID", &caller_pid())]);
    let session = create_switch(&d, &f, "fds-rm", 0);
    let (inc, _) = prepare_next(&d, &session).expect("prepare");
    activate_inc(&d, &session, &inc).expect("activate");
    assert!(wait_lifecycle(
        &d,
        &inc,
        Lifecycle::Exited,
        Duration::from_secs(15)
    ));
    let removed = d.client().submit(&envelope(
        &session,
        fresh_request(),
        Some(1),
        Some(&inc),
        Mutation::Remove,
    ));
    let ok = matches!(&removed, Ok(o) if o.is_succeeded());
    let after = lifecycle_of(&d, &inc);
    d.kill();
    assert!(ok, "{removed:?}");
    assert_eq!(after, Some(Lifecycle::Removed));
}
