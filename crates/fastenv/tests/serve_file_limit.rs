// serve_file_limit.rs — the open-file limit of `fastenv serve` (feature
// `fastenv-serve-raises-its-file-limit`).
//
// Canonical docs:
//   - crates/fastenv/docs/redesign-architecture.md, "The open-file limit of fastenv serve"
//   - crates/fastenv/docs/service-seam.md, "The version 1 lifecycle server, as implemented"
//
// What is real here: a child process started with only its soft RLIMIT_NOFILE lowered (no
// privilege is needed to lower a soft limit), the kernel's own `/proc/<pid>/limits` and
// `/proc/<pid>/fd`, and the version 1 lifecycle server as a separate process over a real unix
// socket with the PlainHold launcher, as in wire_lifecycle.rs.
//
// What is a fixture: cgroup v2 delegation (`wire_server::fixture`), as in wire_lifecycle.rs, and
// the dummy descriptors the daemon opens on `/dev/null` to stand near its limit. This is advisory
// developer-host evidence.
//
// Defeat run, at the end of this file:
//   - `defeat_run_without_the_raise_and_the_headroom_check_prepare_runs_out_of_files` turns off
//     the start-up raise (`FASTENV_DEFEAT_NO_FD_LIMIT_RAISE=1`) and the headroom check
//     (`wire_server::Defeat::NoFdHeadroom`). The soft limit then stays lowered, and a prepare
//     near the limit fails with "Too many open files" instead of the named refusal.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastenv::backend::{
    Backend, BackendError, Credentials, DeploymentId, Envelope, Generation, ImageRef, Limits,
    Mutation, NetworkSpec, Operation, OperationState, RequestId, Scope, ServiceId, ServiceSpec,
    SessionId, Snapshot, UnixTransport, WireBackend,
};
use fastenv::fd_headroom::{self, FdUse, FD_HEADROOM};
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::{host_boot_id, Held, HoldLauncher};
use fastenv::socket_grant::{Enrollment, Grant, Peer};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};
use std::os::fd::OwnedFd;

const PRINCIPAL: &str = "caller";
const JOB: &str = "job-serve-file-limit";
const DEPLOYMENT: &str = "shop";
const SERVICE: &str = "render";
const ENDPOINT: &str = "queue-api";
/// The soft limit every child of this file starts under.
const LOWERED: u64 = 256;
/// The relay slots of the one endpoint the daemon declares.
const SLOTS: u64 = 8;
/// How far below its soft limit a filled daemon stands. Room for the client's connection and
/// the journal's own transient files, and far less than one job with `SLOTS` relay slots needs.
const FILL_GAP: u64 = 10;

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
        endpoints: set(&[ENDPOINT]),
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

/// A service that sleeps, granted the one relay endpoint.
fn spec() -> ServiceSpec {
    ServiceSpec {
        image: ImageRef {
            repository: "acme/render".into(),
            digest: digest(),
        },
        command: vec!["/bin/sh".into(), "-c".into(), "exec sleep 300".into()],
        env: BTreeMap::new(),
        network: NetworkSpec {
            egress: vec![ENDPOINT.into()],
            ..NetworkSpec::default()
        },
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
        image_user: None,
    }
}

/// The operator's relay table: one egress endpoint with `SLOTS` slots.
fn table() -> String {
    let port = || {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    };
    json!([{
        "name": ENDPOINT,
        "class": "queue",
        "protocol": "tcp",
        "listen_port": 7000,
        "to": {"kind": "addr", "addr": "127.0.0.1", "port": port()},
        "slots": SLOTS,
        "max_buffer_bytes": 65536,
    }])
    .to_string()
}

fn envelope(
    session: &SessionId,
    request: u64,
    generation: Option<u64>,
    body: Mutation,
) -> Envelope {
    Envelope {
        protocol: 1,
        session: session.clone(),
        request: RequestId::parse(&uuid(request)).unwrap(),
        scope: scope(),
        expected_generation: generation.and_then(Generation::new),
        incarnation: None,
        body,
    }
}

// ---- the lowered soft limit ---------------------------------------------------

/// Lower only the soft RLIMIT_NOFILE of `cmd`'s child to `LOWERED`. A hard limit of infinity is
/// lowered to `nr_open`, the most a soft limit may be, so "soft equal to hard" is reachable.
fn lower_soft_limit(cmd: &mut Command) {
    let nr_open: u64 = std::fs::read_to_string("/proc/sys/fs/nr_open")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(1 << 20);
    // SAFETY: the closure makes only async-signal-safe system calls on stack memory.
    unsafe {
        cmd.pre_exec(move || {
            let mut r = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if r.rlim_max == libc::RLIM_INFINITY {
                r.rlim_max = nr_open as libc::rlim_t;
            }
            r.rlim_cur = (LOWERED as libc::rlim_t).min(r.rlim_max);
            if libc::setrlimit(libc::RLIMIT_NOFILE, &r) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// The soft and hard "Max open files" of `pid`, as the kernel reports them.
fn open_file_limits(pid: u32) -> (u64, u64) {
    let text = std::fs::read_to_string(format!("/proc/{pid}/limits")).expect("read the limits");
    let line = text
        .lines()
        .find(|l| l.starts_with("Max open files"))
        .expect("a Max open files line");
    let nums: Vec<u64> = line
        .split_whitespace()
        .filter_map(|w| w.parse().ok())
        .collect();
    (nums[0], nums[1])
}

/// Every entry of `/proc/<pid>/fd`.
/// The entries of `/proc/<pid>/fd` by kind: `socket`, `pipe`, `anon_inode`, or `file`.
fn fd_kinds(pid: u32) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for e in std::fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("read the daemon's fds")
        .filter_map(Result::ok)
    {
        let t = std::fs::read_link(e.path())
            .map(|t| t.to_string_lossy().into_owned())
            .unwrap_or_default();
        let kind = t
            .split(':')
            .next()
            .filter(|k| !k.starts_with('/'))
            .unwrap_or("file");
        *out.entry(kind.to_owned()).or_insert(0) += 1;
    }
    out
}

// ---- the start-up raise -------------------------------------------------------

/// The child: not a test. It calls the start-up function `fastenv serve` calls, logs its line
/// as `fastenv serve` does, says so on stdout, and waits for its stdin to close.
#[test]
fn serve_file_limit_raise_helper() {
    if std::env::var("FASTENV_FL_RAISE").as_deref() != Ok("1") {
        return;
    }
    match fd_headroom::raise_open_file_limit() {
        Ok(raised) => eprintln!("{}", raised.log_line()),
        Err(e) => eprintln!("fastenv serve: open-file limit: the raise failed: {e}"),
    }
    println!("raised");
    std::io::stdout().flush().unwrap();
    let mut sink = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut sink);
}

/// What the raise child reported: its soft and hard limits, and its stderr.
struct RaiseRun {
    soft: u64,
    hard: u64,
    stderr: String,
}

fn run_raise_child(defeat: bool) -> RaiseRun {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "serve_file_limit_raise_helper",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("FASTENV_FL_RAISE", "1")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    if defeat {
        cmd.env("FASTENV_DEFEAT_NO_FD_LIMIT_RAISE", "1");
    } else {
        cmd.env_remove("FASTENV_DEFEAT_NO_FD_LIMIT_RAISE");
    }
    lower_soft_limit(&mut cmd);
    let mut child = cmd.spawn().expect("spawn the raise child");
    let pid = child.id();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        let n = out.read_line(&mut line).expect("read the child's stdout");
        assert!(n > 0, "the raise child ended before it said raised");
        // libtest prints the test's name on the same line first.
        if line.trim_end().ends_with("raised") {
            break;
        }
    }
    let (soft, hard) = open_file_limits(pid);
    drop(child.stdin.take());
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let _ = child.wait();
    RaiseRun { soft, hard, stderr }
}

#[test]
fn the_start_up_raise_lifts_the_soft_limit_to_the_hard_limit_and_logs_both() {
    let run = run_raise_child(false);
    assert!(
        run.hard > LOWERED,
        "the hard limit {} must be above {LOWERED} for this test to mean anything",
        run.hard
    );
    assert_eq!(
        run.soft, run.hard,
        "the child reads its soft limit equal to its hard limit"
    );
    let lines: Vec<&str> = run
        .stderr
        .lines()
        .filter(|l| l.contains("open-file limit"))
        .collect();
    assert_eq!(lines.len(), 1, "one line names the limits: {}", run.stderr);
    assert!(
        lines[0].contains(&LOWERED.to_string()) && lines[0].contains(&run.hard.to_string()),
        "the line names the old soft limit {LOWERED} and the hard limit {}: {}",
        run.hard,
        lines[0]
    );
}

// ---- the fixture daemon -------------------------------------------------------

struct Fixture {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    job: PathBuf,
    sock: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix(&format!("fe-fl-{tag}-"))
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

    /// Start a daemon under the lowered soft limit. `fill` stands it `FILL_GAP` below that limit
    /// before it issues the token; `defeat` turns its headroom check off.
    fn daemon(&self, fill: bool, defeat: bool) -> Daemon {
        let token_path = self.dir.join("token");
        let _ = std::fs::remove_file(&token_path);
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "serve_file_limit_daemon_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FASTENV_FL_DAEMON", "1")
        .env("FASTENV_FL_DIR", &self.dir)
        .env("FASTENV_FL_JOB", &self.job)
        .env("FASTENV_FL_SOCKET", &self.sock)
        .env("FASTENV_FL_TOKEN", &token_path)
        .env("FASTENV_FL_TABLE", table())
        .env("FASTENV_FL_CLIENT_PID", std::process::id().to_string())
        .stdin(Stdio::null());
        if fill {
            cmd.env("FASTENV_FL_FILL", "1");
        }
        if defeat {
            cmd.env("FASTENV_FL_DEFEAT", "1");
        }
        lower_soft_limit(&mut cmd);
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
}

struct Daemon {
    child: Child,
    token: String,
    sock: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn client(&self) -> WireBackend<UnixTransport> {
        let t = UnixTransport::connect(&self.sock).expect("connect to the daemon");
        WireBackend::connect_with_token(t, &[1], &self.token).expect("negotiate version 1")
    }

    /// One query line and its JSON reply.
    fn query(&self, mut v: Value) -> Value {
        v["token"] = Value::String(self.token.clone());
        let s = UnixStream::connect(&self.sock).expect("connect to the daemon");
        let mut w = s.try_clone().unwrap();
        let mut r = BufReader::new(s);
        let mut line = v.to_string();
        line.push('\n');
        w.write_all(line.as_bytes()).unwrap();
        let mut reply = String::new();
        r.read_line(&mut reply).expect("read a reply");
        serde_json::from_str(&reply).expect("a JSON reply")
    }
}

/// `PlainHold` that accepts a relayed launch and drops the job's relay ends, as `NoAgentHold` in
/// native_seam_services.rs does. No relay agent runs: the daemon still makes and keeps every pair,
/// which is what this file counts.
struct RelayedPlainHold(PlainHold);

impl HoldLauncher for RelayedPlainHold {
    fn name(&self) -> String {
        "relayed-plain-hold".into()
    }
    fn sentinel(&self, tag: &str) -> (String, PathBuf) {
        self.0.sentinel(tag)
    }
    fn delivers_release_env(&self) -> bool {
        self.0.delivers_release_env()
    }
    fn prepare(&self, argv: &[String], barrier: OwnedFd) -> std::io::Result<Held> {
        self.0.prepare(argv, barrier)
    }
    fn prepare_relayed(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        _agent: &fastenv::relay::AgentSpec,
    ) -> std::io::Result<Held> {
        drop(job_ends);
        self.0.prepare(argv, barrier)
    }
}

/// The daemon: not a test. It runs only when this binary is started again with
/// FASTENV_FL_DAEMON=1, and it never returns.
#[test]
fn serve_file_limit_daemon_helper() {
    if std::env::var("FASTENV_FL_DAEMON").as_deref() != Ok("1") {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("FASTENV_FL_DIR").unwrap());
    let job = PathBuf::from(std::env::var_os("FASTENV_FL_JOB").unwrap());
    let sock = PathBuf::from(std::env::var_os("FASTENV_FL_SOCKET").unwrap());
    let token_path = PathBuf::from(std::env::var_os("FASTENV_FL_TOKEN").unwrap());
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
    let text = std::env::var("FASTENV_FL_TABLE").expect("FASTENV_FL_TABLE");
    cfg.relay = Some(Arc::new(
        fastenv::relay::Declarations::from_json(&text).expect("the relay table"),
    ));
    #[cfg(debug_assertions)]
    if std::env::var("FASTENV_FL_DEFEAT").as_deref() == Ok("1") {
        cfg.defeat = wire_server::Defeat::NoFdHeadroom;
    }
    let launcher = Arc::new(RelayedPlainHold(PlainHold {
        dir: job.clone(),
        defeat: None,
    }));
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe()))
        .expect("open the version 1 server");

    let pid: u32 = std::env::var("FASTENV_FL_CLIENT_PID")
        .unwrap()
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

    // Stand near the limit: dummy descriptors up to FILL_GAP below the soft limit.
    let mut held = Vec::new();
    if std::env::var("FASTENV_FL_FILL").as_deref() == Ok("1") {
        let u = fd_headroom::observe().expect("observe");
        let target = u.soft_limit - FILL_GAP;
        let mut open = u.open;
        while open < target {
            held.push(std::fs::File::open("/dev/null").expect("a dummy descriptor"));
            open += 1;
        }
        eprintln!(
            "daemon: holding {} dummy descriptors, {:?}",
            held.len(),
            fd_headroom::observe()
        );
    }

    let tmp = token_path.with_extension("tmp");
    std::fs::write(&tmp, issued.token.expose()).unwrap();
    std::fs::rename(&tmp, &token_path).unwrap();
    server.serve(listener).expect("serve");
    drop(held);
}

/// Create the service, then prepare it on the same connection. Returns the daemon's fds by kind
/// just before the prepare, and the prepare's result.
fn create_then_prepare(
    d: &Daemon,
) -> (
    BTreeMap<String, u64>,
    Result<Operation, BackendError>,
    WireBackend<UnixTransport>,
) {
    let c = d.client();
    let session = SessionId::parse(&uuid(1)).unwrap();
    let created = c
        .submit(&envelope(
            &session,
            10,
            None,
            Mutation::Create { spec: spec() },
        ))
        .expect("create");
    assert!(
        matches!(created.state, OperationState::Succeeded { .. }),
        "{created:?}"
    );
    std::thread::sleep(Duration::from_millis(200));
    let before = fd_kinds(d.pid());
    let prepared = c.submit(&envelope(&session, 11, Some(1), Mutation::Prepare));
    (before, prepared, c)
}

fn text_of(r: &Result<Operation, BackendError>) -> String {
    match r {
        Ok(op) => format!("{op:?}"),
        Err(BackendError::Refused(r)) => format!("{r}"),
        Err(e) => format!("{e:?}"),
    }
}

// ---- the headroom refusal -------------------------------------------------------

#[test]
fn a_prepare_near_the_limit_is_refused_by_name_before_any_descriptor_is_made() {
    let f = Fixture::new("refuse");
    let d = f.daemon(true, false);
    let (_, prepared, _c) = create_then_prepare(&d);
    let refusal = match &prepared {
        Err(BackendError::Refused(r)) => r.clone(),
        other => panic!("expected an fd-headroom refusal, got {}", text_of(other)),
    };
    assert!(
        refusal.reason.starts_with(FD_HEADROOM),
        "the refusal's kind is {FD_HEADROOM}: {refusal}"
    );
    let need = fd_headroom::need(SLOTS);
    for named in [LOWERED.to_string(), need.to_string()] {
        assert!(
            refusal.reason.contains(&named),
            "the refusal names {named}: {refusal}"
        );
    }
    assert!(
        refusal.reason.contains("open files"),
        "the refusal names the open count: {refusal}"
    );
    let all = text_of(&prepared);
    assert!(
        !all.contains("Too many open files"),
        "no 'Too many open files' text reaches the caller: {all}"
    );
}

// ---- the measured need of one job -----------------------------------------------

#[test]
fn one_job_gains_no_more_descriptors_than_the_constants() {
    let f = Fixture::new("measure");
    let d = f.daemon(false, false);
    // The connection that prepared the job stays open, so it is in both counts.
    let (before, prepared, _c) = create_then_prepare(&d);
    assert!(
        matches!(
            &prepared,
            Ok(Operation {
                state: OperationState::Succeeded { .. },
                ..
            })
        ),
        "prepare: {}",
        text_of(&prepared)
    );
    std::thread::sleep(Duration::from_millis(200));
    let after_kinds = fd_kinds(d.pid());
    let total = |m: &BTreeMap<String, u64>| m.values().sum::<u64>();
    let (before_n, after_n) = (total(&before), total(&after_kinds));
    let gained = after_n.saturating_sub(before_n);
    eprintln!("one job with {SLOTS} relay slots: {before:?} -> {after_kinds:?}, gained {gained}");
    let sockets = |m: &BTreeMap<String, u64>| m.get("socket").copied().unwrap_or(0);
    assert!(
        sockets(&after_kinds) >= sockets(&before) + SLOTS,
        "the daemon keeps one end of each of the {SLOTS} relay pairs: {before:?} -> {after_kinds:?}"
    );
    assert!(
        gained <= fd_headroom::need(SLOTS),
        "one job gained {gained} descriptors, past the per-job {} plus per-slot {} x {SLOTS}",
        fd_headroom::FD_NEED_PER_JOB,
        fd_headroom::FD_NEED_PER_RELAY_SLOT
    );
}

// ---- the snapshot reports the limit ---------------------------------------------

#[test]
fn the_snapshot_reports_the_soft_limit_the_open_count_and_the_headroom() {
    let f = Fixture::new("snap");
    let d = f.daemon(false, false);
    let reply = d.query(json!({"protocol": 1, "query": "snapshot", "scope": scope()}));
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let result = reply["result"].clone();
    let fd: FdUse = serde_json::from_value(result["fd"].clone()).expect("an fd field");
    assert_eq!(fd.soft_limit, LOWERED, "{fd:?}");
    assert!(fd.open > 0 && fd.open < fd.soft_limit, "{fd:?}");
    assert_eq!(fd.headroom, fd.soft_limit - fd.open, "{fd:?}");
    let with: Snapshot = serde_json::from_value(result.clone()).expect("parses with fd");
    let mut without = result;
    without.as_object_mut().unwrap().remove("fd");
    let older: Snapshot = serde_json::from_value(without).expect("parses with no fd field");
    assert_eq!(with, older);
    // The typed client reads the same reply.
    let typed = d.client().snapshot(&scope()).expect("the typed snapshot");
    assert_eq!(typed.revision, with.revision);
}

// ---- the defeat run ---------------------------------------------------------------

#[cfg(debug_assertions)]
#[test]
fn defeat_run_without_the_raise_and_the_headroom_check_prepare_runs_out_of_files() {
    let run = run_raise_child(true);
    assert_eq!(
        run.soft, LOWERED,
        "with the raise off the soft limit stays lowered, so the raise test would fail"
    );
    assert_ne!(run.soft, run.hard);

    let f = Fixture::new("defeat");
    let d = f.daemon(true, true);
    let (_, prepared, _c) = create_then_prepare(&d);
    let all = text_of(&prepared);
    assert!(
        !all.contains(FD_HEADROOM),
        "with the check off no fd-headroom refusal is made: {all}"
    );
    assert!(
        all.contains("Too many open files"),
        "with the check off the prepare near the limit fails with 'Too many open files', so \
         the check is load-bearing: {all}"
    );
}
